//! Bounded per-session FIFO for input headed to one pty incarnation.
//!
//! A [`InputQueue`] owns exactly one pty writer. Admission only reserves
//! bytes and enqueues a frame; a single demand-driven worker per active
//! queue performs the (potentially blocking) `write` calls outside every
//! shared lock. A child that stops reading therefore stalls only its own
//! worker thread — never the connection reader that admitted the input,
//! never a peer pane, and never the session transition that freeze /
//! rename / kill serialize on.
//!
//! Safety invariants:
//! - The queue is bound to one writer (one pty pair, one incarnation).
//!   Queued bytes can never be forwarded to a replacement child, a shell
//!   fallback in a different pty, or a new supervisor generation, because
//!   there is no path from this queue to any other writer.
//! - Reservations (per-pane bytes/frames and the process-wide byte
//!   budget) are taken before the caller's bytes are copied and include
//!   the in-flight frame. They are released exactly once: on completion,
//!   on failure, or on cancellation.
//! - A frame is either rejected whole before acceptance (overflow /
//!   closed queue — an explicit error, never a partial acceptance) or
//!   written in order exactly once. A failed write is reported as
//!   `Failed` / `Partial` and is never retried; everything still pending
//!   behind it is `Cancelled`, never silently dropped or resent.
//! - Closing the queue (kill, exit, write failure) cancels pending work
//!   and releases its reservations; a writer blocked on a dead child
//!   unblocks with an error from the pty itself and reports the partial
//!   count instead of hanging a caller forever.
//! - At most one worker thread exists per queue, and only while the
//!   queue is active: an idle queue holds no thread at all once the
//!   idle grace elapses.
//! - A terminal [`TicketOutcome`] is never lost just because the
//!   admitting caller dropped its [`Ticket`]: watchers registered via
//!   [`Ticket::watch_terminal`] fire exactly once. Watchers run outside
//!   every queue/ticket lock and must be bounded and non-blocking
//!   (the daemon registers a `try_send` into one bounded channel per
//!   connection, reported by a single watcher thread).
//! - [`InputQueue::cancel_pending`] cancels the queued suffix at a
//!   phase transition (freeze, shell fallback, replacement child)
//!   WITHOUT closing the queue: the in-flight frame stops between
//!   write chunks and reports its honest partial, pending frames are
//!   `Cancelled`, and future input on the continuing pty is admitted
//!   normally again. Bytes the kernel already accepted in the one
//!   blocked `write` call cannot be retracted — the same typed-ahead
//!   residue a physical terminal would keep — but the daemon never
//!   initiates another write of the suffix after the transition.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum queued + in-flight input bytes held for one pane.
pub const PER_PANE_MAX_BYTES: usize = 512 * 1024;
/// Maximum queued + in-flight input frames held for one pane.
pub const PER_PANE_MAX_FRAMES: usize = 128;
/// Maximum queued + in-flight input bytes across the whole process.
pub const PROCESS_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Largest slice handed to one `write` call by the worker.
pub const WRITE_CHUNK_BYTES: usize = 16 * 1024;
/// How long an idle worker waits for more work before exiting, so a
/// burst of keystrokes reuses one thread instead of spawning per key:
/// the grace spans normal typing cadence (and 16 KiB client fragment
/// trains), while idle teardown stays bounded — a queue gone quiet
/// releases its thread within this window.
const WORKER_IDLE_GRACE: Duration = Duration::from_secs(1);

static NEXT_QUEUE_ID: AtomicU64 = AtomicU64::new(1);

/// Terminal state of one admitted input frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TicketOutcome {
    /// Admitted but not yet fully written.
    Pending,
    /// Every byte of the frame was written to the pty.
    Written,
    /// No byte of the frame could be written.
    Failed(String),
    /// A prefix (possibly the whole frame, if only the flush failed) was
    /// written before an error. The written prefix is never resent.
    Partial { written: usize, error: String },
    /// Cancelled before (or instead of) delivery because the incarnation
    /// ended or an earlier frame failed.
    Cancelled,
}

/// One-shot terminal-outcome callback. See [`Ticket::watch_terminal`].
type TicketWatcher = Box<dyn FnOnce(TicketOutcome) + Send>;

struct TicketInner {
    outcome: Mutex<TicketOutcome>,
    done: Condvar,
    /// Watchers to fire once at the terminal outcome. Taken (and the
    /// lock released) before any of them runs.
    watchers: Mutex<Vec<TicketWatcher>>,
}

/// Handle for one admitted frame. Synchronous callers wait on it;
/// asynchronous admission (the daemon's connection reader) drops it and
/// learns about rejection immediately from [`InputQueue::enqueue`].
#[derive(Clone)]
pub struct Ticket {
    inner: Arc<TicketInner>,
    /// Frame size in bytes (for partial-delivery accounting).
    pub bytes: usize,
    queue_id: u64,
}

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket")
            .field("bytes", &self.bytes)
            .field("queue_id", &self.queue_id)
            .field("outcome", &self.outcome())
            .finish()
    }
}

impl Ticket {
    fn new(bytes: usize, queue_id: u64) -> Self {
        Ticket {
            inner: Arc::new(TicketInner {
                outcome: Mutex::new(TicketOutcome::Pending),
                done: Condvar::new(),
                watchers: Mutex::new(Vec::new()),
            }),
            bytes,
            queue_id,
        }
    }

    fn completed(bytes: usize, queue_id: u64, outcome: TicketOutcome) -> Self {
        let ticket = Ticket::new(bytes, queue_id);
        ticket.finish(outcome);
        ticket
    }

    fn finish(&self, outcome: TicketOutcome) {
        // Watchers are taken under the outcome lock (the order
        // `watch_terminal` registers in) but invoked after every
        // ticket lock is released, so a watcher can never wedge a
        // waiter or the queue worker that finished this frame.
        let watchers: Vec<TicketWatcher> = {
            let mut guard = self.inner.outcome.lock().unwrap();
            *guard = outcome.clone();
            self.inner.done.notify_all();
            std::mem::take(&mut *self.inner.watchers.lock().unwrap())
        };
        for watcher in watchers {
            watcher(outcome.clone());
        }
    }

    /// Register a one-shot callback for this frame's terminal outcome,
    /// so a late `Failed` / `Partial` / `Cancelled` is reported even
    /// when the admitting caller drops its [`Ticket`] handle right
    /// after admission (the daemon's connection reader does exactly
    /// that per keystroke). Fires exactly once: on `finish`, outside
    /// every ticket lock — or immediately on the caller's thread when
    /// the outcome is already terminal. The callback must be bounded
    /// and non-blocking (e.g. a `try_send`); it must never perform a
    /// blocking socket write inline, because `finish` can run on the
    /// queue worker or on a thread performing a phase transition.
    pub fn watch_terminal(&self, watcher: impl FnOnce(TicketOutcome) + Send + 'static) {
        let outcome = {
            let guard = self.inner.outcome.lock().unwrap();
            if *guard == TicketOutcome::Pending {
                self.inner.watchers.lock().unwrap().push(Box::new(watcher));
                return;
            }
            guard.clone()
        };
        watcher(outcome);
    }

    /// The queue (incarnation) this frame was admitted to.
    pub fn queue_id(&self) -> u64 {
        self.queue_id
    }

    pub fn outcome(&self) -> TicketOutcome {
        self.inner.outcome.lock().unwrap().clone()
    }

    pub fn is_done(&self) -> bool {
        self.outcome() != TicketOutcome::Pending
    }

    /// Block until the frame reaches a terminal outcome.
    pub fn wait(&self) -> TicketOutcome {
        let mut guard = self.inner.outcome.lock().unwrap();
        while *guard == TicketOutcome::Pending {
            guard = self.inner.done.wait(guard).unwrap();
        }
        guard.clone()
    }
}

/// Process-wide reservation budget for queued input. One shared budget
/// caps total daemon memory held by not-yet-written input no matter how
/// many panes are wedged at once.
pub struct GlobalBudget {
    reserved: AtomicUsize,
    max: usize,
}

impl GlobalBudget {
    pub fn new(max: usize) -> Self {
        GlobalBudget { reserved: AtomicUsize::new(0), max }
    }

    fn try_reserve(&self, n: usize) -> bool {
        let mut cur = self.reserved.load(Ordering::SeqCst);
        loop {
            if cur.saturating_add(n) > self.max {
                return false;
            }
            match self.reserved.compare_exchange(cur, cur + n, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn release(&self, n: usize) {
        let mut cur = self.reserved.load(Ordering::SeqCst);
        loop {
            let next = cur.saturating_sub(n);
            match self.reserved.compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    pub fn reserved(&self) -> usize {
        self.reserved.load(Ordering::SeqCst)
    }
}

fn global_budget() -> Arc<GlobalBudget> {
    static BUDGET: std::sync::OnceLock<Arc<GlobalBudget>> = std::sync::OnceLock::new();
    Arc::clone(BUDGET.get_or_init(|| Arc::new(GlobalBudget::new(PROCESS_MAX_BYTES))))
}

/// Bytes currently reserved by every live queue in this process.
pub fn process_reserved_bytes() -> usize {
    global_budget().reserved()
}

struct Frame {
    bytes: Vec<u8>,
    ticket: Ticket,
}

struct QueueInner {
    pending: VecDeque<Frame>,
    writer: Option<Box<dyn Write + Send>>,
    worker_active: bool,
    in_flight: bool,
    closed: bool,
    /// Set by [`InputQueue::cancel_pending`] while a frame is in
    /// flight: the worker stops between write chunks and reports the
    /// honest partial instead of carrying the suffix into the next
    /// child phase. Cleared when that frame completes.
    cancel_in_flight: bool,
    /// Reserved bytes: pending frames plus the in-flight frame.
    pane_bytes: usize,
}

/// One incarnation's bounded input FIFO. See the module docs.
pub struct InputQueue {
    id: u64,
    inner: Mutex<QueueInner>,
    work: Condvar,
    max_bytes: usize,
    max_frames: usize,
    budget: Arc<GlobalBudget>,
}

impl InputQueue {
    /// Production queue: trial limits from the P1 plan, shared
    /// process-wide budget.
    pub fn new(writer: Box<dyn Write + Send>) -> Arc<Self> {
        Self::with_limits(writer, PER_PANE_MAX_BYTES, PER_PANE_MAX_FRAMES, global_budget())
    }

    /// Queue with explicit limits (tests, diagnostics).
    pub fn with_limits(
        writer: Box<dyn Write + Send>,
        max_bytes: usize,
        max_frames: usize,
        budget: Arc<GlobalBudget>,
    ) -> Arc<Self> {
        Arc::new(InputQueue {
            id: NEXT_QUEUE_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(QueueInner {
                pending: VecDeque::new(),
                writer: Some(writer),
                worker_active: false,
                in_flight: false,
                closed: false,
                cancel_in_flight: false,
                pane_bytes: 0,
            }),
            work: Condvar::new(),
            max_bytes,
            max_frames,
            budget,
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Admit one frame. Never blocks on the child reading: the only work
    /// done here is the bounded reservation check, one copy, and (if no
    /// worker is running) spawning the single demand-driven worker.
    ///
    /// On error the frame was NOT accepted — no byte of it is queued, so
    /// the caller reports the rejection explicitly and nothing is later
    /// delivered out from under a replaced incarnation.
    pub fn enqueue(self: &Arc<Self>, bytes: &[u8]) -> Result<Ticket, String> {
        if bytes.is_empty() {
            return Ok(Ticket::completed(0, self.id, TicketOutcome::Written));
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return Err("input queue closed".to_string());
        }
        let outstanding_frames = inner.pending.len() + usize::from(inner.in_flight);
        if bytes.len() > self.max_bytes
            || inner.pane_bytes.saturating_add(bytes.len()) > self.max_bytes
            || outstanding_frames + 1 > self.max_frames
        {
            return Err(format!(
                "input queue full: pane limit is {} bytes / {} frames, \
                 {} bytes / {} frames already queued",
                self.max_bytes,
                self.max_frames,
                inner.pane_bytes,
                outstanding_frames
            ));
        }
        if !self.budget.try_reserve(bytes.len()) {
            return Err(format!(
                "input queue full: process-wide queued input limit is {} bytes",
                self.budget.max
            ));
        }
        let ticket = Ticket::new(bytes.len(), self.id);
        inner.pending.push_back(Frame { bytes: bytes.to_vec(), ticket: ticket.clone() });
        inner.pane_bytes += bytes.len();
        let spawn_worker = !inner.worker_active;
        if spawn_worker {
            inner.worker_active = true;
        }
        self.work.notify_one();
        drop(inner);
        if spawn_worker {
            let queue = Arc::clone(self);
            thread::spawn(move || queue.run_worker());
        }
        Ok(ticket)
    }

    /// Close the queue: reject future admissions and cancel everything
    /// still pending (the in-flight frame, if any, runs to its honest
    /// outcome — `Written`, `Partial` or `Failed`). Returns the number
    /// of cancelled frames and bytes so callers can report the loss
    /// instead of dropping it silently. Idempotent.
    pub fn close(&self) -> (usize, usize) {
        let cancelled: Vec<Ticket> = {
            let mut inner = self.inner.lock().unwrap();
            if inner.closed {
                return (0, 0);
            }
            inner.closed = true;
            let cancelled = self.drain_pending_locked(&mut inner);
            self.work.notify_all();
            cancelled
        };
        // Finished outside the queue lock: watchers registered by the
        // daemon only `try_send` into a bounded channel, but they must
        // never run while this thread holds queue state hostage.
        let (frames, bytes) = cancelled_counts(&cancelled);
        for ticket in cancelled {
            ticket.finish(TicketOutcome::Cancelled);
        }
        (frames, bytes)
    }

    /// Cancel everything still queued WITHOUT closing the queue.
    /// Pending frames are `Cancelled`; an in-flight frame stops
    /// between write chunks and reports `Partial` (or `Failed` when
    /// nothing landed) — its suffix is never written into whatever
    /// phase follows. The queue stays open: future input to the same
    /// continuing pty (after a resume, or to the fallback shell) is
    /// admitted normally. Used at supervisor phase transitions, where
    /// the old suffix must not cross into a replacement child but the
    /// pty itself survives. Returns cancelled (frames, bytes) for the
    /// still-pending frames; the in-flight remainder is accounted in
    /// its ticket outcome.
    pub fn cancel_pending(&self) -> (usize, usize) {
        let cancelled: Vec<Ticket> = {
            let mut inner = self.inner.lock().unwrap();
            if inner.closed {
                return (0, 0);
            }
            if inner.in_flight {
                inner.cancel_in_flight = true;
            }
            let cancelled = self.drain_pending_locked(&mut inner);
            self.work.notify_all();
            cancelled
        };
        let (frames, bytes) = cancelled_counts(&cancelled);
        for ticket in cancelled {
            ticket.finish(TicketOutcome::Cancelled);
        }
        (frames, bytes)
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap().closed
    }

    /// Bytes reserved by this queue (pending + in-flight).
    pub fn outstanding_bytes(&self) -> usize {
        self.inner.lock().unwrap().pane_bytes
    }

    pub fn worker_active(&self) -> bool {
        self.inner.lock().unwrap().worker_active
    }

    /// Wait until nothing is pending or in flight (or the queue closes).
    /// Bounded by `timeout`; returns false on timeout.
    pub fn wait_drained(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap();
        loop {
            if inner.pending.is_empty() && !inner.in_flight {
                return true;
            }
            if inner.closed && !inner.in_flight {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = self.work.wait_timeout(inner, remaining).unwrap();
            inner = guard;
        }
    }

    /// Release every pending frame's reservation and hand its ticket
    /// back. The caller finishes the tickets `Cancelled` AFTER
    /// releasing `inner`, so watchers never run under the queue lock.
    /// Caller holds `inner`.
    fn drain_pending_locked(&self, inner: &mut QueueInner) -> Vec<Ticket> {
        let mut tickets = Vec::new();
        while let Some(frame) = inner.pending.pop_front() {
            inner.pane_bytes -= frame.bytes.len();
            self.budget.release(frame.bytes.len());
            tickets.push(frame.ticket);
        }
        tickets
    }

    fn is_cancel_in_flight(&self) -> bool {
        self.inner.lock().unwrap().cancel_in_flight
    }

    fn run_worker(self: &Arc<Self>) {
        let mut writer: Option<Box<dyn Write + Send>> = None;
        'outer: loop {
            // Take the next frame. The lock is released before any
            // blocking write; `writer` travels with this thread only.
            let frame = {
                let mut inner = self.inner.lock().unwrap();
                loop {
                    if let Some(frame) = inner.pending.pop_front() {
                        inner.in_flight = true;
                        if writer.is_none() {
                            writer = inner.writer.take();
                        }
                        break frame;
                    }
                    if writer.is_none() {
                        writer = inner.writer.take();
                    }
                    if inner.closed {
                        inner.writer = writer.take();
                        inner.worker_active = false;
                        self.work.notify_all();
                        return;
                    }
                    let (guard, _) =
                        self.work.wait_timeout(inner, WORKER_IDLE_GRACE).unwrap();
                    inner = guard;
                    if inner.pending.is_empty() && !inner.closed {
                        // Idle grace elapsed: go dormant, hand the writer
                        // back, and let the next admission respawn us.
                        inner.writer = writer.take().or(inner.writer.take());
                        inner.worker_active = false;
                        self.work.notify_all();
                        return;
                    }
                }
            };

            let outcome = match writer.as_deref_mut() {
                Some(w) => {
                    let queue = Arc::clone(self);
                    write_frame(w, &frame.bytes, &|| queue.is_cancel_in_flight())
                }
                None => Err((0, "input writer unavailable".to_string())),
            };
            // A phase-transition abort stops this frame between chunks
            // but is NOT a writer failure: the queue stays open for
            // future input on the continuing pty.
            let aborted = matches!(&outcome, Err((_, error)) if error == CANCELLED_WRITE_ERROR);
            let failed = outcome.is_err() && !aborted;

            let mut cancelled: Vec<Ticket> = Vec::new();
            {
                let mut inner = self.inner.lock().unwrap();
                inner.in_flight = false;
                inner.cancel_in_flight = false;
                inner.pane_bytes -= frame.bytes.len();
                self.budget.release(frame.bytes.len());
                if failed {
                    // Stop at the failure: close the queue and cancel
                    // everything behind the failed frame. The failed
                    // frame itself is reported Partial/Failed below and
                    // never resent.
                    inner.closed = true;
                    cancelled = self.drain_pending_locked(&mut inner);
                    writer.take();
                }
            }
            frame.ticket.finish(match outcome {
                Ok(()) => TicketOutcome::Written,
                Err((0, error)) => TicketOutcome::Failed(error),
                Err((written, error)) => TicketOutcome::Partial { written, error },
            });
            for ticket in cancelled {
                ticket.finish(TicketOutcome::Cancelled);
            }
            self.work.notify_all();
            if failed {
                let mut inner = self.inner.lock().unwrap();
                inner.worker_active = false;
                self.work.notify_all();
                break 'outer;
            }
        }
    }
}

/// Error identifying a phase-transition abort (see
/// [`InputQueue::cancel_pending`]). Compared by value in the worker so
/// the abort never closes the queue the way a real write failure must.
const CANCELLED_WRITE_ERROR: &str = "input cancelled at incarnation transition";

fn cancelled_counts(tickets: &[Ticket]) -> (usize, usize) {
    (tickets.len(), tickets.iter().map(|t| t.bytes).sum())
}

/// Write one frame in bounded chunks. Returns the byte count accepted
/// before an error so the caller can report an honest partial without
/// ever resending the unwritten suffix. `is_cancelled` is consulted
/// between chunks: once set, no further chunk is initiated and the
/// frame reports the prefix already handed to the writer.
fn write_frame(
    w: &mut (dyn Write + Send),
    bytes: &[u8],
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), (usize, String)> {
    let mut written = 0usize;
    while written < bytes.len() {
        if is_cancelled() {
            return Err((written, CANCELLED_WRITE_ERROR.to_string()));
        }
        let end = (written + WRITE_CHUNK_BYTES).min(bytes.len());
        match w.write(&bytes[written..end]) {
            Ok(0) => return Err((written, "write returned 0 bytes".to_string())),
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((written, e.to_string())),
        }
    }
    loop {
        match w.flush() {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((written, e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Sink whose reads of "the child" can be paused: `write` blocks
    /// while the gate is shut. Optionally fails after accepting a fixed
    /// number of bytes (to force a mid-frame partial).
    struct GateSink {
        received: Arc<Mutex<Vec<u8>>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        fail_after: Arc<Mutex<Option<usize>>>,
        returned_error: Arc<AtomicBool>,
    }

    impl GateSink {
        fn new(gate_open: bool) -> Self {
            GateSink {
                received: Arc::new(Mutex::new(Vec::new())),
                gate: Arc::new((Mutex::new(gate_open), Condvar::new())),
                fail_after: Arc::new(Mutex::new(None)),
                returned_error: Arc::new(AtomicBool::new(false)),
            }
        }

    }

    impl Write for GateSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            {
                let (lock, cond) = &*self.gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cond.wait(open).unwrap();
                }
            }
            let mut budget = self.fail_after.lock().unwrap();
            if let Some(remaining) = *budget {
                if remaining == 0 {
                    self.returned_error.store(true, Ordering::SeqCst);
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "sink gone"));
                }
                let n = remaining.min(buf.len());
                *budget = Some(remaining - n);
                self.received.lock().unwrap().extend_from_slice(&buf[..n]);
                return Ok(n);
            }
            self.received.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn queue_with(sink: GateSink, max_bytes: usize, max_frames: usize) -> (Arc<InputQueue>, Arc<GlobalBudget>) {
        let budget = Arc::new(GlobalBudget::new(64 * 1024 * 1024));
        let queue = InputQueue::with_limits(Box::new(sink), max_bytes, max_frames, Arc::clone(&budget));
        (queue, budget)
    }

    fn wait_until<F: Fn() -> bool>(what: &str, pred: F) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if pred() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn fifo_order_and_completion() {
        let sink = GateSink::new(true);
        let received = Arc::clone(&sink.received);
        let (queue, budget) = queue_with(sink, 1024 * 1024, 128);
        let t1 = queue.enqueue(b"hello ").unwrap();
        let t2 = queue.enqueue(b"world").unwrap();
        assert_eq!(t1.wait(), TicketOutcome::Written);
        assert_eq!(t2.wait(), TicketOutcome::Written);
        assert_eq!(*received.lock().unwrap(), b"hello world");
        assert_eq!(queue.outstanding_bytes(), 0);
        assert_eq!(budget.reserved(), 0);
    }

    #[test]
    fn paused_sink_admits_without_blocking_and_overflows_explicitly() {
        let sink = GateSink::new(false);
        let received = Arc::clone(&sink.received);
        let gate = Arc::clone(&sink.gate);
        let (queue, _budget) = queue_with(sink, 256 * 1024, 128);

        // Admission must return at once even though the reader is paused.
        let start = Instant::now();
        let mut tickets = Vec::new();
        let mut expected: Vec<u8> = Vec::new();
        for fill in *b"AB" {
            let frame = vec![fill; 128 * 1024];
            expected.extend_from_slice(&frame);
            tickets.push(queue.enqueue(&frame).unwrap());
        }
        assert!(start.elapsed() < Duration::from_secs(1), "admission blocked on paused sink");
        assert!(tickets.iter().all(|t| !t.is_done()), "frames cannot complete while paused");

        // 256 KiB reserved: one more byte is an explicit whole-frame
        // rejection, never partial acceptance.
        let err = queue.enqueue(b"one byte too many").unwrap_err();
        assert!(err.contains("input queue full"), "unexpected error: {err}");
        assert_eq!(queue.outstanding_bytes(), 256 * 1024);

        // Resume the reader: exact FIFO bytes land, exactly once.
        {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        for ticket in &tickets {
            assert_eq!(ticket.wait(), TicketOutcome::Written);
        }
        assert_eq!(*received.lock().unwrap(), expected);
        assert_eq!(queue.outstanding_bytes(), 0);
    }

    #[test]
    fn frame_limit_is_explicit() {
        let sink = GateSink::new(false);
        let (queue, _budget) = queue_with(sink, 1024 * 1024, 2);
        let _t1 = queue.enqueue(b"a").unwrap();
        let _t2 = queue.enqueue(b"b").unwrap();
        let err = queue.enqueue(b"c").unwrap_err();
        assert!(err.contains("input queue full"), "unexpected error: {err}");
        queue.close();
    }

    #[test]
    fn partial_failure_never_resends_and_cancels_pending() {
        let sink = GateSink::new(true);
        *sink.fail_after.lock().unwrap() = Some(10);
        let received = Arc::clone(&sink.received);
        let (queue, budget) = queue_with(sink, 1024 * 1024, 128);

        let t1 = queue.enqueue(&[b'x'; 100]).unwrap();
        let t2 = queue.enqueue(&[b'y'; 100]).unwrap();
        match t1.wait() {
            TicketOutcome::Partial { written, .. } => assert_eq!(written, 10),
            other => panic!("expected Partial(10), got {other:?}"),
        }
        assert_eq!(t2.wait(), TicketOutcome::Cancelled);
        // Exactly the accepted prefix, once: no retry of the suffix.
        assert_eq!(*received.lock().unwrap(), vec![b'x'; 10]);
        assert!(queue.is_closed());
        assert!(queue.enqueue(b"late").unwrap_err().contains("closed"));
        assert_eq!(budget.reserved(), 0);
        assert_eq!(queue.outstanding_bytes(), 0);
    }

    #[test]
    fn close_cancels_pending_and_releases_reservations() {
        let sink = GateSink::new(false);
        let gate = Arc::clone(&sink.gate);
        let (queue, budget) = queue_with(sink, 1024 * 1024, 128);
        let _t1 = queue.enqueue(&[b'a'; 100]).unwrap();
        // Let the worker take frame 1 in flight (blocked on the gate)
        // so exactly frame 2 is still pending at close time.
        wait_until("worker active", || queue.worker_active());
        thread::sleep(Duration::from_millis(100));
        let t2 = queue.enqueue(&[b'b'; 100]).unwrap();
        let (frames, bytes) = queue.close();
        assert_eq!((frames, bytes), (1, 100), "only the still-pending frame is cancelled");
        assert_eq!(t2.wait(), TicketOutcome::Cancelled);
        assert!(queue.enqueue(b"late").unwrap_err().contains("closed"));
        // Let the blocked in-flight write drain so the worker can exit.
        {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        assert!(queue.wait_drained(Duration::from_secs(2)));
        assert_eq!(budget.reserved(), 0);
        assert_eq!(queue.outstanding_bytes(), 0);
    }

    #[test]
    fn idle_queues_hold_no_worker_and_worker_exits_after_drain() {
        let budget = Arc::new(GlobalBudget::new(64 * 1024 * 1024));
        let mut queues = Vec::new();
        for _ in 0..100 {
            queues.push(InputQueue::with_limits(
                Box::new(GateSink::new(true)),
                1024 * 1024,
                128,
                Arc::clone(&budget),
            ));
        }
        assert!(queues.iter().all(|q| !q.worker_active()), "idle queues must not hold threads");

        let ticket = queues[0].enqueue(b"ping").unwrap();
        assert_eq!(ticket.wait(), TicketOutcome::Written);
        wait_until("worker to exit", || !queues[0].worker_active());
        assert!(queues.iter().all(|q| !q.worker_active()));
    }

    #[test]
    fn global_budget_bounds_total_and_releases_on_completion() {
        let budget = Arc::new(GlobalBudget::new(100));
        let sink_a = GateSink::new(false);
        let gate_a = Arc::clone(&sink_a.gate);
        let queue_a = InputQueue::with_limits(Box::new(sink_a), 1024, 128, Arc::clone(&budget));
        let sink_b = GateSink::new(true);
        let queue_b = InputQueue::with_limits(Box::new(sink_b), 1024, 128, Arc::clone(&budget));

        let ticket = queue_a.enqueue(&[b'a'; 60]).unwrap();
        let err = queue_b.enqueue(&[b'b'; 60]).unwrap_err();
        assert!(err.contains("process-wide"), "unexpected error: {err}");

        {
            let (lock, cond) = &*gate_a;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        assert_eq!(ticket.wait(), TicketOutcome::Written);
        assert_eq!(budget.reserved(), 0);
        assert!(queue_b.enqueue(&[b'b'; 60]).is_ok());
        assert!(queue_a.wait_drained(Duration::from_secs(2)));
        assert!(queue_b.wait_drained(Duration::from_secs(2)));
    }

    #[test]
    fn watcher_receives_late_outcome_after_ticket_drop() {
        use std::sync::mpsc;
        let sink = GateSink::new(false);
        let gate = Arc::clone(&sink.gate);
        let (queue, _budget) = queue_with(sink, 1024 * 1024, 128);
        let (tx, rx) = mpsc::channel();
        let ticket = queue.enqueue(&[b'z'; 32]).unwrap();
        ticket.watch_terminal(move |outcome| {
            let _ = tx.send(outcome);
        });
        drop(ticket);
        // Closing while the frame is in flight behind the shut gate:
        // pending neighbours are cancelled, and the watcher must
        // still learn a terminal outcome instead of silence.
        wait_until("worker active", || queue.worker_active());
        thread::sleep(Duration::from_millis(100));
        let _pending = queue.enqueue(&[b'y'; 32]).unwrap();
        queue.close();
        {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        let outcome = rx.recv_timeout(Duration::from_secs(5)).expect("watcher fired");
        assert!(
            matches!(outcome, TicketOutcome::Written | TicketOutcome::Partial { .. }),
            "in-flight frame outcome: {outcome:?}"
        );
        // A watcher registered after completion fires immediately.
        let done = Ticket::completed(1, queue.id(), TicketOutcome::Cancelled);
        let (tx2, rx2) = mpsc::channel();
        done.watch_terminal(move |outcome| {
            let _ = tx2.send(outcome);
        });
        assert_eq!(rx2.recv_timeout(Duration::from_secs(5)).unwrap(), TicketOutcome::Cancelled);
    }

    #[test]
    fn cancel_pending_keeps_queue_open_and_aborts_inflight_suffix() {
        let sink = GateSink::new(false);
        let received = Arc::clone(&sink.received);
        let gate = Arc::clone(&sink.gate);
        let (queue, budget) = queue_with(sink, 1024 * 1024, 128);

        // Multi-chunk frame blocked in its first write behind the shut
        // gate; a second frame waits behind it.
        let big = vec![b'k'; 64 * 1024];
        let t1 = queue.enqueue(&big).unwrap();
        wait_until("worker active", || queue.worker_active());
        thread::sleep(Duration::from_millis(100));
        let t2 = queue.enqueue(&[b'q'; 16]).unwrap();

        let (frames, bytes) = queue.cancel_pending();
        assert_eq!((frames, bytes), (1, 16), "only the pending frame is cancelled");
        assert_eq!(t2.wait(), TicketOutcome::Cancelled);
        assert!(!queue.is_closed(), "phase cancellation must keep the queue open");

        // Release the gate: the first chunk lands, the suffix must NOT
        // be initiated after the transition.
        {
            let (lock, cond) = &*gate;
            *lock.lock().unwrap() = true;
            cond.notify_all();
        }
        match t1.wait() {
            TicketOutcome::Partial { written, .. } => {
                assert_eq!(written, WRITE_CHUNK_BYTES, "exactly one chunk was handed over");
            }
            other => panic!("expected Partial(one chunk), got {other:?}"),
        }
        assert_eq!(*received.lock().unwrap(), vec![b'k'; WRITE_CHUNK_BYTES]);

        // Future input on the continuing pty still flows.
        let t3 = queue.enqueue(b"after").unwrap();
        assert_eq!(t3.wait(), TicketOutcome::Written);
        assert_eq!(budget.reserved(), 0);
        assert_eq!(queue.outstanding_bytes(), 0);
    }
}
