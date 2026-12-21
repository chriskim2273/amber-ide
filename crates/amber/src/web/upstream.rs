//! The single ordered writer for the hub's shared daemon (control) link.
//!
//! Every byte this process sends to the daemon on that link — watch
//! subscriptions, lifecycle controls, input, polls, Pi commands — goes
//! through one FIFO queue drained by one dedicated thread per connection.
//! Callers (always holding the hub lock) only *reserve and enqueue*: a
//! bounded, non-blocking `try_send`. No socket write ever happens under
//! `HubInner`, so a daemon that stops reading can wedge its writer thread
//! without stalling browser control, geometry polls, or any other client
//! (W3). The writer thread is never joined — least of all under the hub
//! lock; a replacement connection installs a fresh handle/generation
//! while the old thread finishes its current bounded write, shuts its
//! socket down (which wakes the reader half), and exits.
//!
//! Bounds (all charged before a frame is queued, in-flight included):
//! message count, encoded bytes, and the age of the oldest queued frame.
//! Overload is explicit, never a silent drop: the queue is closed, every
//! queued-but-unsent frame is discarded, the hub invalidates upstream
//! freshness at once, and the socket is shut down so the reader wakes and
//! the link reconnects. Nothing queued on a failed link is ever resent or
//! replayed on its replacement — a discarded input/control frame is gone,
//! which is exactly why freshness is withdrawn instead of letting the
//! client believe otherwise.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use amber_core::proto::{self, Frame};

use crate::transport::LocalWriter;

/// Queued upstream frames per connection, in-flight included. Typing and
/// the 1 s poll produce small frames; 512 of headroom absorbs a burst
/// without letting a wedged daemon accumulate an unbounded backlog.
pub(crate) const MAX_QUEUED_MSGS: usize = 512;
/// Queued upstream bytes per connection, in-flight included. Sized for a
/// large paste in flight plus the small control frames behind it; a
/// single frame larger than this is still admitted onto an empty queue
/// (the only way it can ever make progress), and anything behind it
/// overloads the link instead of piling up.
pub(crate) const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
/// Oldest a queued frame may wait before the link is declared wedged.
/// Far above the per-frame write timeout: this bounds slow-drain
/// accumulation (many frames each just under the write deadline), not a
/// single blocked write, which its own deadline already bounds.
pub(crate) const MAX_QUEUED_AGE: Duration = Duration::from_secs(5);
/// Per-frame accounting overhead charged on top of the encoded length.
const FRAME_OVERHEAD: usize = 64;

/// A sink the upstream writer thread owns for one connection's lifetime.
pub(crate) trait Sink: Write + Send + 'static {
    /// Close both directions so a reader blocked on this connection wakes
    /// immediately. Called exactly once, by the writer thread, on every
    /// exit path — never under the hub lock, never joined.
    fn shutdown(&mut self) -> io::Result<()>;
}

impl Sink for LocalWriter {
    fn shutdown(&mut self) -> io::Result<()> {
        LocalWriter::shutdown(self)
    }
}

/// Queue bounds for one upstream writer. Production uses
/// [`Limits::production`]; tests shrink them to make overload and expiry
/// deterministic without megabytes of filler.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_msgs: usize,
    pub max_bytes: usize,
    pub max_age: Duration,
    /// Wall-clock bound for writing one frame (the pre-existing daemon
    /// write timeout, now enforced on the writer thread instead of under
    /// the hub lock).
    pub write_timeout: Duration,
}

impl Limits {
    pub(crate) fn production(write_timeout: Duration) -> Self {
        Limits {
            max_msgs: MAX_QUEUED_MSGS,
            max_bytes: MAX_QUEUED_BYTES,
            max_age: MAX_QUEUED_AGE,
            write_timeout,
        }
    }
}

/// Why a frame was not queued. Both are terminal for the connection: the
/// hub reacts by invalidating the link generation they belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendError {
    /// A bound was exceeded. The queue has been closed and its unsent
    /// frames discarded; the rejected frame is not queued either.
    Overloaded,
    /// The writer already failed or was disconnected. Nothing is queued
    /// and nothing will be resent on a replacement connection.
    Closed,
}

/// Instantaneous queue occupancy, in-flight frame included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stats {
    pub msgs: usize,
    pub bytes: usize,
    /// Age of the oldest reserved frame; `None` when the queue is drained.
    pub oldest_age: Option<Duration>,
}

/// Called by the writer thread (holding no locks) after it has shut its
/// socket down: the hub invalidates that connection's generation.
pub(crate) type FailureHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug)]
struct Queued {
    bytes: Vec<u8>,
    charge: usize,
    enqueued_at: Instant,
}

#[derive(Debug, Default)]
struct Inner {
    queue: VecDeque<Queued>,
    /// Charge/enqueue time of the frame the writer is currently writing.
    inflight_charge: usize,
    inflight_at: Option<Instant>,
    /// Reserved totals: queued frames plus the in-flight frame.
    queued_bytes: usize,
    queued_msgs: usize,
    closed: bool,
}

struct Shared {
    inner: Mutex<Inner>,
    ready: Condvar,
    limits: Limits,
    cancelled: AtomicBool,
    done: AtomicBool,
}

/// Release every queued-but-unsent frame's reservation. The in-flight
/// frame (if any) keeps its charge until the writer finishes it: it is
/// the writer thread's to account, and clearing it here would let the
/// totals underflow when the writer releases it.
fn clear_queue_locked(inner: &mut Inner) {
    while let Some(q) = inner.queue.pop_front() {
        inner.queued_bytes = inner.queued_bytes.saturating_sub(q.charge);
        inner.queued_msgs = inner.queued_msgs.saturating_sub(1);
    }
}

fn mark_closed_locked(shared: &Shared, inner: &mut Inner) {
    inner.closed = true;
    shared.cancelled.store(true, Ordering::SeqCst);
    clear_queue_locked(inner);
}

/// Handle to one connection's upstream writer. Cloneable and cheap: the
/// hub stores one in `HubInner`, callers clone it out from under the lock
/// so the (possibly disconnecting) send never borrows the hub state.
#[derive(Clone)]
pub(crate) struct Handle {
    shared: Arc<Shared>,
    generation: u64,
}

impl Handle {
    /// Spawn the writer thread for a fresh connection. The thread is
    /// detached on purpose: disconnect never joins it (a wedged write is
    /// bounded by `limits.write_timeout`, after which the thread shuts
    /// the socket down, fires `on_failure`, and exits on its own).
    pub(crate) fn spawn<W: Sink>(
        writer: W,
        generation: u64,
        limits: Limits,
        on_failure: FailureHook,
    ) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner::default()),
            ready: Condvar::new(),
            limits,
            cancelled: AtomicBool::new(false),
            done: AtomicBool::new(false),
        });
        let thread_shared = Arc::clone(&shared);
        thread::spawn(move || run_writer(writer, thread_shared, on_failure));
        Handle { shared, generation }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Reserve budget for `frame` and enqueue it, or reject it and close
    /// the queue. Never blocks on the socket: the only lock taken is the
    /// queue mutex, held by the writer solely for O(1) bookkeeping.
    pub(crate) fn try_send(&self, frame: &Frame) -> Result<(), SendError> {
        let bytes = proto::encode(frame);
        let charge = bytes.len() + FRAME_OVERHEAD;
        let limits = &self.shared.limits;
        let mut inner = self.shared.inner.lock().unwrap();
        if inner.closed {
            return Err(SendError::Closed);
        }
        let oldest = inner
            .inflight_at
            .or_else(|| inner.queue.front().map(|q| q.enqueued_at));
        let expired = oldest.is_some_and(|at| at.elapsed() > limits.max_age);
        let over = inner.queued_msgs >= limits.max_msgs
            || inner.queued_bytes.saturating_add(charge) > limits.max_bytes;
        // A single frame larger than the byte bound is admitted onto an
        // empty queue — it is the only way it can make progress — but any
        // accumulation past a bound closes the link explicitly.
        if expired || (inner.queued_msgs > 0 && over) {
            mark_closed_locked(&self.shared, &mut inner);
            drop(inner);
            self.shared.ready.notify_all();
            return Err(SendError::Overloaded);
        }
        inner.queue.push_back(Queued {
            bytes,
            charge,
            enqueued_at: Instant::now(),
        });
        inner.queued_msgs += 1;
        inner.queued_bytes += charge;
        drop(inner);
        self.shared.ready.notify_one();
        Ok(())
    }

    /// Close the queue and discard everything unsent. Idempotent, O(queue)
    /// bookkeeping only — no socket I/O and no join, so it is safe under
    /// the hub lock. The writer thread observes the closure at its next
    /// frame boundary (immediately when idle, within one bounded write
    /// when busy), shuts the socket down to wake the reader, fires the
    /// failure hook, and exits. The frame it is currently writing may
    /// complete; every frame behind it is discarded, never resent.
    pub(crate) fn disconnect(&self) {
        {
            let mut inner = self.shared.inner.lock().unwrap();
            if !inner.closed {
                mark_closed_locked(&self.shared, &mut inner);
            }
        }
        self.shared.ready.notify_all();
    }

    /// Whether this link is known-dead (failed, overloaded, or
    /// disconnected by the hub). Lock-free so freshness checks under the
    /// hub lock stay O(1).
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.cancelled.load(Ordering::SeqCst)
    }

    /// Whether the writer thread has exited. Test-only: the hub never
    /// waits on this (threads are detached, never joined).
    #[cfg(test)]
    pub(crate) fn is_done(&self) -> bool {
        self.shared.done.load(Ordering::SeqCst)
    }

    pub(crate) fn stats(&self) -> Stats {
        let inner = self.shared.inner.lock().unwrap();
        let oldest = inner
            .inflight_at
            .or_else(|| inner.queue.front().map(|q| q.enqueued_at));
        Stats {
            msgs: inner.queued_msgs,
            bytes: inner.queued_bytes,
            oldest_age: oldest.map(|at| at.elapsed()),
        }
    }
}

fn run_writer<W: Sink>(mut writer: W, shared: Arc<Shared>, on_failure: FailureHook) {
    let limits = shared.limits;
    loop {
        let queued = {
            let mut inner = shared.inner.lock().unwrap();
            loop {
                if inner.closed {
                    clear_queue_locked(&mut inner);
                    drop(inner);
                    let _ = writer.shutdown();
                    on_failure();
                    shared.done.store(true, Ordering::SeqCst);
                    return;
                }
                if let Some(q) = inner.queue.pop_front() {
                    inner.inflight_charge = q.charge;
                    inner.inflight_at = Some(q.enqueued_at);
                    break q;
                }
                inner = shared.ready.wait(inner).unwrap();
            }
        };
        // A frame that waited out its lifetime in the queue is stale
        // input/control: fail the link rather than applying it late.
        let expired = queued.enqueued_at.elapsed() > limits.max_age;
        let result = if expired {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "upstream frame expired in queue",
            ))
        } else {
            crate::daemon::write_bounded(&mut writer, &queued.bytes, limits.write_timeout)
                .and_then(|()| writer.flush())
        };
        let failed = result.is_err();
        let teardown = {
            let mut inner = shared.inner.lock().unwrap();
            inner.queued_bytes = inner.queued_bytes.saturating_sub(queued.charge);
            inner.queued_msgs = inner.queued_msgs.saturating_sub(1);
            inner.inflight_charge = 0;
            inner.inflight_at = None;
            if failed || inner.closed {
                if let Err(error) = result {
                    eprintln!("amber web: daemon upstream write failed: {error}");
                }
                mark_closed_locked(&shared, &mut inner);
                true
            } else {
                false
            }
        };
        if teardown {
            let _ = writer.shutdown();
            on_failure();
            shared.done.store(true, Ordering::SeqCst);
            return;
        }
    }
}

/// Test sink whose `write` blocks until the test releases it (or it is
/// shut down), so backpressure is deterministic: the writer thread is
/// provably in-flight on a known frame while the test enqueues more.
#[cfg(test)]
pub(crate) struct StallSink {
    shared: Arc<StallShared>,
}

#[cfg(test)]
pub(crate) struct StallShared {
    state: Mutex<StallState>,
    gate: Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct StallState {
    released: bool,
    shutdown: bool,
    entered: usize,
    written: Vec<u8>,
    shutdowns: usize,
}

#[cfg(test)]
impl StallSink {
    pub(crate) fn new() -> (Self, Arc<StallShared>) {
        let shared = Arc::new(StallShared {
            state: Mutex::new(StallState::default()),
            gate: Condvar::new(),
        });
        (
            StallSink {
                shared: Arc::clone(&shared),
            },
            shared,
        )
    }
}

#[cfg(test)]
impl StallShared {
    pub(crate) fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.gate.notify_all();
    }

    pub(crate) fn wait_entered(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut st = self.state.lock().unwrap();
        while st.entered < n {
            assert!(Instant::now() < deadline, "writer never entered write #{n}");
            let (next, _) = self
                .gate
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap();
            st = next;
        }
    }

    pub(crate) fn written(&self) -> Vec<u8> {
        self.state.lock().unwrap().written.clone()
    }

    pub(crate) fn shutdowns(&self) -> usize {
        self.state.lock().unwrap().shutdowns
    }
}

#[cfg(test)]
impl Write for StallSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.shared.state.lock().unwrap();
        st.entered += 1;
        self.shared.gate.notify_all();
        while !st.released && !st.shutdown {
            st = self.shared.gate.wait(st).unwrap();
        }
        if st.shutdown && !st.released {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stall sink shut down",
            ));
        }
        st.written.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl Sink for StallSink {
    fn shutdown(&mut self) -> io::Result<()> {
        let mut st = self.shared.state.lock().unwrap();
        st.shutdown = true;
        st.shutdowns += 1;
        drop(st);
        self.shared.gate.notify_all();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amber_core::proto::ControlMsg;
    use std::sync::atomic::AtomicUsize;

    fn limits(max_msgs: usize, max_bytes: usize, max_age: Duration) -> Limits {
        Limits {
            max_msgs,
            max_bytes,
            max_age,
            write_timeout: Duration::from_millis(200),
        }
    }

    fn data(bytes: &[u8]) -> Frame {
        Frame::Data {
            session: "amber-1-1-0-a".into(),
            bytes: bytes.to_vec(),
        }
    }

    fn charge(frame: &Frame) -> usize {
        proto::encode(frame).len() + FRAME_OVERHEAD
    }

    fn hook(counter: &Arc<AtomicUsize>) -> FailureHook {
        let counter = Arc::clone(counter);
        Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
    }

    fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn ordered_frames_drain_and_accounting_returns_to_zero() {
        let (sink, control) = StallSink::new();
        let failures = Arc::new(AtomicUsize::new(0));
        let handle = Handle::spawn(
            sink,
            1,
            limits(8, 1 << 20, Duration::from_secs(30)),
            hook(&failures),
        );
        let frames = [data(b"a"), data(b"bb"), data(b"ccc")];
        for f in &frames {
            handle.try_send(f).unwrap();
        }
        control.wait_entered(1);
        // In-flight frame counts against the totals until its write ends.
        let stats = handle.stats();
        assert_eq!(stats.msgs, 3);
        assert_eq!(
            stats.bytes,
            frames.iter().map(charge).sum::<usize>(),
            "in-flight frame must stay charged: {stats:?}"
        );
        assert!(stats.oldest_age.is_some());

        control.release();
        wait_until("queue drained", || handle.stats().msgs == 0);
        assert_eq!(
            handle.stats(),
            Stats {
                msgs: 0,
                bytes: 0,
                oldest_age: None
            },
            "queued_bytes_return_to_zero"
        );
        let mut expected = Vec::new();
        for f in &frames {
            expected.extend_from_slice(&proto::encode(f));
        }
        assert_eq!(control.written(), expected, "frames must stay in order");

        handle.disconnect();
        wait_until("writer exited", || handle.is_done());
        assert_eq!(failures.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn byte_overload_closes_link_and_never_resends_queued_input() {
        let first = data(b"first");
        let second = data(b"second");
        let third = data(b"third");
        let budget = charge(&first) + charge(&second);
        let (sink, control) = StallSink::new();
        let failures = Arc::new(AtomicUsize::new(0));
        let handle = Handle::spawn(
            sink,
            1,
            limits(64, budget, Duration::from_secs(30)),
            hook(&failures),
        );
        handle.try_send(&first).unwrap();
        control.wait_entered(1);
        handle.try_send(&second).unwrap();
        assert_eq!(
            handle.try_send(&third),
            Err(SendError::Overloaded),
            "exceeding the byte bound must reject explicitly, not drop silently"
        );
        assert!(handle.is_closed());
        assert_eq!(handle.try_send(&third), Err(SendError::Closed));

        control.release();
        wait_until("writer exited", || handle.is_done());
        assert_eq!(
            control.written(),
            proto::encode(&first),
            "only the in-flight frame may complete; queued input is discarded, never resent"
        );
        assert_eq!(control.shutdowns(), 1);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert_eq!(
            handle.stats(),
            Stats {
                msgs: 0,
                bytes: 0,
                oldest_age: None
            },
            "overload must release every reservation"
        );
    }

    #[derive(Default)]
    struct FailSink {
        attempts: Arc<AtomicUsize>,
        shutdowns: Arc<AtomicUsize>,
    }

    impl Write for FailSink {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "sink always fails",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Sink for FailSink {
        fn shutdown(&mut self) -> io::Result<()> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn writer_failure_discards_queue_and_fires_hook_once() {
        let sink = FailSink::default();
        let attempts = Arc::clone(&sink.attempts);
        let shutdowns = Arc::clone(&sink.shutdowns);
        let failures = Arc::new(AtomicUsize::new(0));
        let handle = Handle::spawn(
            sink,
            1,
            limits(8, 1 << 20, Duration::from_secs(30)),
            hook(&failures),
        );
        handle
            .try_send(&Frame::Control(ControlMsg::WatchSessions))
            .unwrap();
        handle
            .try_send(&data(b"input-that-must-not-replay"))
            .unwrap();

        wait_until("writer exited", || handle.is_done());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "second frame is never attempted"
        );
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert!(handle.is_closed());
        assert_eq!(
            handle.try_send(&data(b"late")),
            Err(SendError::Closed),
            "a failed link accepts nothing for a later retry"
        );
        assert_eq!(
            handle.stats(),
            Stats {
                msgs: 0,
                bytes: 0,
                oldest_age: None
            }
        );
    }

    #[test]
    fn queued_frame_past_its_lifetime_fails_link_instead_of_sending_late() {
        let (sink, control) = StallSink::new();
        let failures = Arc::new(AtomicUsize::new(0));
        let handle = Handle::spawn(
            sink,
            1,
            limits(8, 1 << 20, Duration::from_millis(50)),
            hook(&failures),
        );
        let first = data(b"first");
        let stale = data(b"stale-input");
        handle.try_send(&first).unwrap();
        control.wait_entered(1);
        handle.try_send(&stale).unwrap();
        // The writer cannot move until released, so `stale` ages in the
        // queue deterministically; releasing afterwards must not send it.
        thread::sleep(Duration::from_millis(150));

        control.release();
        wait_until("writer exited", || handle.is_done());
        assert_eq!(
            control.written(),
            proto::encode(&first),
            "an expired queued frame fails the link instead of being applied late"
        );
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert_eq!(
            handle.stats(),
            Stats {
                msgs: 0,
                bytes: 0,
                oldest_age: None
            }
        );
    }

    #[test]
    fn idle_disconnect_wakes_writer_and_shuts_sink_down() {
        let (sink, control) = StallSink::new();
        let failures = Arc::new(AtomicUsize::new(0));
        let handle = Handle::spawn(
            sink,
            1,
            limits(8, 1 << 20, Duration::from_secs(30)),
            hook(&failures),
        );
        assert!(!handle.is_done());
        handle.disconnect();
        handle.disconnect();
        wait_until("writer exited", || handle.is_done());
        assert_eq!(control.shutdowns(), 1);
        assert_eq!(failures.load(Ordering::SeqCst), 1);
        assert_eq!(handle.try_send(&data(b"x")), Err(SendError::Closed));
    }

    #[test]
    fn single_oversize_frame_progresses_on_empty_queue_only() {
        let big = data(&vec![b'x'; 4096]);
        let (sink, control) = StallSink::new();
        let failures = Arc::new(AtomicUsize::new(0));
        let handle = Handle::spawn(
            sink,
            1,
            limits(8, 128, Duration::from_secs(30)),
            hook(&failures),
        );
        handle
            .try_send(&big)
            .expect("a lone oversize frame must be admitted onto an empty queue");
        control.wait_entered(1);
        assert_eq!(
            handle.try_send(&data(b"behind")),
            Err(SendError::Overloaded),
            "anything queued behind the oversize frame overloads instead of piling up"
        );
        control.release();
        wait_until("writer exited", || handle.is_done());
        assert_eq!(control.written(), proto::encode(&big));
        handle.disconnect();
    }
}
