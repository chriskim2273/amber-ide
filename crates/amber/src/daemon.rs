//! The local transport server: accepts connections, speaks the `amber_core::proto`
//! wire protocol, and dispatches to the [`SessionManager`].

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use amber_core::proto::{
    self, validate_pi_command, ControlMsg, Decoded, Decoder, Frame, MemoryGuardKind, PauseAction,
};
#[cfg(test)]
use amber_core::proto::PiCommand;
use amber_core::state::SessionKind;

use crate::input_queue::TicketOutcome;
use crate::manager::{ResumeCause, SessionManager};
use crate::pty::{PtySession, SuspendOrigin};
use crate::transport::{self, LocalListener, LocalReader, LocalStream, LocalWriter};

/// Upper bound on a single daemon->client write (`SO_SNDTIMEO`), set once per
/// accepted connection so it covers EVERY write on that socket: control
/// replies, the Attach backlog replay, and the per-attach Output data.
///
/// Why 8 s and not the watcher path's 1 s: this socket also carries a
/// multi-MiB backlog replay to a renderer that only drains as fast as it
/// paints, so a 1 s bound would sever healthy-but-busy clients. Nothing
/// legitimate takes 8 s, though — the client only has to accept bytes into its
/// socket buffer, not finish rendering them. A wedged client is dropped within
/// 8 s; a slow one is not.
pub const CLIENT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// At most this many scrollback searches scan at once across all
/// connections. Each scan holds one ring copy plus its sanitized text, so
/// bounding runners bounds daemon-wide search scratch.
const MAX_CONCURRENT_SEARCHES: usize = 2;

/// At most this many searches may be admitted (running plus waiting for a
/// scan slot) across all connections. Requests beyond this bound get a
/// visible busy reply instead of queueing unbounded thread/memory growth.
const MAX_PENDING_SEARCHES: usize = 16;

/// Busy reply for a search refused at the pending bound. `Error` is the
/// existing visible channel for search failures; it carries no request id,
/// exactly like the invalid-request and scan-error replies.
const SEARCH_BUSY_MSG: &str = "scrollback search busy: too many concurrent searches, try again";

struct SearchGateState {
    /// Scans currently running (have taken a scan slot).
    running: usize,
    /// Scans admitted but not yet finished (running plus waiting).
    admitted: usize,
}

/// Admission control for scrollback-search worker threads: at most
/// [`MAX_CONCURRENT_SEARCHES`] scan at once, at most [`MAX_PENDING_SEARCHES`]
/// are admitted in total, and a superseded request waiting for a slot
/// abandons it promptly instead of occupying the queue.
struct SearchGate {
    state: Mutex<SearchGateState>,
    available: Condvar,
}

/// One admitted search. Releases its pending count — and its scan slot, if
/// it took one — when dropped, including on the cancellation paths.
struct SearchPermit {
    gate: Arc<SearchGate>,
    running: bool,
}

impl SearchGate {
    fn new() -> Self {
        SearchGate {
            state: Mutex::new(SearchGateState { running: 0, admitted: 0 }),
            available: Condvar::new(),
        }
    }

    /// Admit one more pending search, or refuse it when the pending bound
    /// is reached (the caller replies busy).
    fn try_admit(self: &Arc<Self>) -> Option<SearchPermit> {
        let mut state = self.state.lock().unwrap();
        if state.admitted >= MAX_PENDING_SEARCHES {
            return None;
        }
        state.admitted += 1;
        Some(SearchPermit { gate: Arc::clone(self), running: false })
    }

    /// Block until a scan slot frees, then take it. Returns `None` — dropping
    /// the permit and freeing its pending slot — as soon as `cancelled`
    /// reports the request was superseded, so a stale waiter never blocks
    /// newer work behind it.
    fn acquire_running(
        self: &Arc<Self>,
        mut permit: SearchPermit,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<SearchPermit> {
        let mut state = self.state.lock().unwrap();
        loop {
            if cancelled() {
                drop(state);
                return None;
            }
            if state.running < MAX_CONCURRENT_SEARCHES {
                state.running += 1;
                permit.running = true;
                return Some(permit);
            }
            let (guard, _) = self
                .available
                .wait_timeout(state, std::time::Duration::from_millis(10))
                .unwrap();
            state = guard;
        }
    }
}

impl Drop for SearchPermit {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap();
        state.admitted -= 1;
        if self.running {
            state.running -= 1;
        }
        drop(state);
        self.gate.available.notify_all();
    }
}

/// Shared handle to a connection's write half — both the control-reply path
/// and a per-attach output-forwarder thread write to it, so it must be
/// mutex-guarded.
type SharedWriter = Arc<Mutex<LocalWriter>>;

/// Per-subscription cancellation token. Every Attach mints a UNIQUE token;
/// replacing the subscription (re-Attach), `Detach`, a Pi-view switch (the
/// client Detaches the terminal attach), a rename away from the subscribed
/// name, and connection teardown all cancel it.
///
/// Cancellation is what stops the superseded attach's forwarder thread from
/// writing LATE bytes — most importantly its initial replay and live chunks
/// already queued in its channel — after a replacement attach has been
/// announced on the same connection. Unsubscribing alone cannot do that: a
/// queued chunk stays deliverable until the receiver drains it, so the old
/// forwarder could interleave its replay between the new `AttachBacklog`
/// announcement and the new replay frame (the client then tags the stale
/// bytes as the replay and commits the new watermark onto the wrong bytes)
/// or append them after it (double playback).
///
/// The token is only ever CHECKED inside
/// [`write_frame_if_current`], under the writer lock, immediately before the
/// one bounded write it guards — never across a recv, a sleep, or any other
/// work — so invalidating a subscription never blocks behind a stale
/// forwarder for more than the frame it is already writing.
#[derive(Clone)]
struct SubscriptionToken(Arc<AtomicBool>);

impl SubscriptionToken {
    fn new() -> Self {
        SubscriptionToken(Arc::new(AtomicBool::new(false)))
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Subscriptions this connection holds: `(session name, session, sub id,
/// cancellation token)`.
/// Released on `Detach` and when the connection ends, so a vanished client
/// never leaves a subscriber (and its forwarder thread) behind on an idle
/// session.
type Subscriptions = Vec<(String, Arc<PtySession>, u64, SubscriptionToken)>;

/// Bound on input reports waiting to be reported on one connection.
/// Reporting is best-effort: a wedged client socket (the watcher
/// thread blocked in its bounded write) fills this channel, and
/// further reports are counted and summarized in ONE explicit
/// overflow `Error` rather than growing memory, spawning a thread
/// per keystroke, or vanishing silently.
const INPUT_OUTCOME_CHANNEL_CAPACITY: usize = 128;

type InputOutcomeSender = std::sync::mpsc::SyncSender<InputReport>;

/// One input non-delivery to surface on its originating connection:
/// either an admitted frame's late terminal outcome, or an admission
/// refusal (queue full, manually suspended, suspend transition still
/// pending, queue closed, no such session). Carries the session name
/// and the error text only — never any of the refused input's bytes.
enum InputReport {
    Outcome { session: String, outcome: TicketOutcome },
    Rejected { session: String, error: String },
}

impl InputReport {
    /// The explicit `Error` message its sender observes, or `None`
    /// for the transient/successful outcomes that report nothing —
    /// only honest non-delivery is news.
    fn message(&self) -> Option<String> {
        match self {
            InputReport::Outcome { session, outcome } => match outcome {
                TicketOutcome::Written | TicketOutcome::Pending => None,
                TicketOutcome::Failed(error) => {
                    Some(format!("input for session {session} failed: {error}"))
                }
                TicketOutcome::Partial { written, error } => Some(format!(
                    "input for session {session} partially delivered ({written} bytes): {error}"
                )),
                TicketOutcome::Cancelled => {
                    Some(format!("input for session {session} cancelled before delivery"))
                }
            },
            InputReport::Rejected { session, error } => {
                Some(format!("input for session {session} rejected: {error}"))
            }
        }
    }
}

/// Per-connection reporting for input non-delivery (P1, no silent
/// loss). `Frame::Data` admission is asynchronous: a ticket's
/// terminal outcome (`Failed` / `Partial` / `Cancelled`) lands long
/// after the connection reader has moved on, and dropping the ticket
/// would lose it silently; likewise an admission refusal has no
/// ticket at all. Instead the reader registers a `watch_terminal`
/// callback that `try_send`s the outcome here — and routes every
/// admission refusal through the same hand-off — a bounded,
/// non-blocking transfer that never runs a socket write on the queue
/// worker or under the queue/transition locks. ONE lazily spawned
/// watcher thread per connection turns reports into explicit `Error`
/// frames on the originating connection.
///
/// Boundedness and spam control, all O(1) per keystroke:
/// - admission refusals repeat the same `(session, error)` for every
///   keystroke aimed at a dead/suspended pane, so consecutive repeats
///   are coalesced at the source (reset by an accepted frame or a
///   late outcome for that session) instead of one `Error` each;
/// - back-to-back duplicate late outcomes already queued behind the
///   watcher (e.g. a kill cancelling a burst) are drained and
///   collapsed into the one just written;
/// - when the bounded channel is full, further reports are counted
///   (an atomic increment, no per-drop logging, and no per-drop
///   session name or message retained — an unbounded stream of
///   distinct refused names costs O(1) state); the watcher
///   publishes ONE explicit overflow `Error` carrying the
///   accumulated count when its backlog next drains, and again at
///   channel close if a drop raced that drain — never one notice
///   per dequeue, which would fragment a single overflow episode
///   into a stream of tiny summaries.
///
/// The watcher thread holds only a `Weak` to the connection's
/// [`SharedWriter`] and upgrades it transiently per drained batch —
/// never while waiting on the channel — so a still-pending ticket (its
/// watcher closure holds a sender clone, never the writer) cannot
/// pin the writer half open after the connection has closed. The
/// thread exists only while the connection has input outcomes to
/// report, and exits when every sender (this slot plus outstanding
/// ticket watchers) is dropped or the client is gone.
struct InputOutcomeWatch {
    tx: Mutex<Option<InputOutcomeSender>>,
    /// Reports dropped because the bounded channel was full since
    /// the watcher last summarized them.
    dropped: Arc<AtomicUsize>,
    /// Last admission refusal handed off, for duplicate coalescing.
    last_rejected: Arc<Mutex<Option<(String, String)>>>,
}

impl InputOutcomeWatch {
    fn new() -> Self {
        InputOutcomeWatch {
            tx: Mutex::new(None),
            dropped: Arc::new(AtomicUsize::new(0)),
            last_rejected: Arc::new(Mutex::new(None)),
        }
    }

    fn sender(&self, writer: &SharedWriter) -> InputOutcomeSender {
        let mut guard = self.tx.lock().unwrap();
        if let Some(tx) = &*guard {
            return tx.clone();
        }
        let (tx, rx): (
            InputOutcomeSender,
            std::sync::mpsc::Receiver<InputReport>,
        ) = std::sync::mpsc::sync_channel(INPUT_OUTCOME_CHANNEL_CAPACITY);
        // Weak, never a strong clone: the thread must not keep the
        // shared writer (and with it the socket's write half) alive
        // after `handle_connection` has dropped its handle. It is
        // upgraded only around the bounded write below, after `recv`
        // returns — never held while waiting.
        let weak_writer = Arc::downgrade(writer);
        let dropped = Arc::clone(&self.dropped);
        thread::spawn(move || {
            let mut channel_closed = false;
            'reports: loop {
                let mut current = match rx.recv() {
                    Ok(report) => report,
                    Err(_) => {
                        channel_closed = true;
                        break;
                    }
                };
                let Some(writer) = weak_writer.upgrade() else {
                    // Connection gone: stop draining instead of
                    // burning reports into a dead connection.
                    break;
                };
                // Write this report and everything already queued
                // behind it, coalescing consecutive exact repeats
                // within the batch (a kill cancelling many frames
                // for one session lands near-simultaneously).
                // Reports arriving after the batch drains are each
                // reported afresh. The overflow summary is published
                // only once the backlog has drained (below), never
                // per dequeue: swapping the dropped count out on
                // every report would fragment one overflow episode
                // into a stream of tiny summaries while the producer
                // is still dropping into the full channel.
                let mut last_written: Option<String> = None;
                loop {
                    if let Some(msg) = current.message() {
                        if last_written.as_deref() != Some(msg.as_str()) {
                            eprintln!("amber daemon: {msg}");
                            if write_frame(
                                &writer,
                                &Frame::Control(ControlMsg::Error { msg: msg.clone() }),
                            )
                            .is_err()
                            {
                                // `write_frame` already shut the socket down.
                                break 'reports;
                            }
                            last_written = Some(msg);
                        }
                    }
                    match rx.try_recv() {
                        Ok(queued) => current = queued,
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            channel_closed = true;
                            break;
                        }
                    }
                }
                // Backlog drained: the one summary for the overflow
                // episode that filled the channel. A drop counted
                // after this swap belongs to a new episode; it is
                // flushed at the next drain — or by the
                // channel-close flush below if no further report
                // ever arrives to drain against.
                if !write_overflow_notice(&writer, &dropped) {
                    break;
                }
                if channel_closed {
                    break;
                }
            }
            if channel_closed {
                // Every sender is gone, so no further drop can be
                // counted or reported by a later iteration: emit the
                // pending overflow summary once, if the connection
                // is still there to hear it. (No-op when the drain
                // flush above already published it.)
                if let Some(writer) = weak_writer.upgrade() {
                    let _ = write_overflow_notice(&writer, &dropped);
                }
            }
        });
        *guard = Some(tx.clone());
        tx
    }

    /// Hand one admitted frame's late outcome to the watcher. Runs
    /// on the queue worker or transition thread that finished the
    /// frame (or the reader, if it was already terminal): bounded
    /// `try_send` only, never a socket write. `Written`/`Pending`
    /// report nothing.
    fn enqueue_outcome(&self, tx: &InputOutcomeSender, session: String, outcome: TicketOutcome) {
        if matches!(outcome, TicketOutcome::Written | TicketOutcome::Pending) {
            return;
        }
        self.clear_rejected(&session);
        match tx.try_send(InputReport::Outcome { session, outcome }) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
            // Watcher gone == client gone; nothing can be reported.
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
        }
    }

    /// Surface one admission refusal on the originating connection
    /// through the bounded watcher — never a blocking write on the
    /// connection reader. Consecutive repeats of the same
    /// `(session, error)` (every keystroke aimed at a dead or
    /// suspended pane) are coalesced to the one already handed off;
    /// see [`InputOutcomeWatch::note_accepted`].
    fn report_rejected(&self, writer: &SharedWriter, session: &str, error: &str) {
        {
            let mut last = self.last_rejected.lock().unwrap();
            if last
                .as_ref()
                .is_some_and(|(s, e)| s == session && e == error)
            {
                return;
            }
            *last = Some((session.to_string(), error.to_string()));
        }
        let tx = self.sender(writer);
        match tx.try_send(InputReport::Rejected {
            session: session.to_string(),
            error: error.to_string(),
        }) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {}
        }
    }

    /// An accepted frame for `session` ends any coalescing of its
    /// refusals: the pane is alive again, so a later refusal is new
    /// news and must be reported afresh.
    fn note_accepted(&self, session: &str) {
        self.clear_rejected(session);
    }

    fn clear_rejected(&self, session: &str) {
        let mut last = self.last_rejected.lock().unwrap();
        if last.as_ref().is_some_and(|(s, _)| s == session) {
            *last = None;
        }
    }
}

/// Emit the one explicit overflow summary for reports counted since
/// the last summary, if any. Returns false when the write failed
/// (the socket is already shut down by [`write_frame`]) so the
/// watcher stops reporting on a dead connection.
fn write_overflow_notice(writer: &SharedWriter, dropped: &AtomicUsize) -> bool {
    let n = dropped.swap(0, Ordering::SeqCst);
    if n == 0 {
        return true;
    }
    let msg = format!(
        "input outcome reporting overflow on this connection: \
         {n} input outcome(s) could not be reported"
    );
    eprintln!("amber daemon: {msg}");
    write_frame(writer, &Frame::Control(ControlMsg::Error { msg })).is_ok()
}

/// Owns the session table and serves the unix socket. Each accepted
/// connection is handled on its own thread; a single connection erroring out
/// never stops the accept loop.
pub struct Daemon {
    manager: Arc<SessionManager>,
    watchers: Arc<crate::watchers::Watchers>,
    pi_bridges: Arc<crate::pi_bridge::PiBridges>,
    /// Agent plan-quota snapshot, filled by [`crate::usage::start`]. Defaults
    /// to an empty cache so every existing `Daemon::new` call site (and every
    /// test) compiles unchanged and answers `GetUsage` with an empty list.
    usage: Arc<crate::usage::UsageCache>,
    /// Bounded admission for scrollback-search workers, shared by every
    /// connection this daemon serves.
    search_gate: Arc<SearchGate>,
    tasks: Arc<crate::tasks::Tasks>,
}

impl Daemon {
    pub fn new(manager: Arc<SessionManager>, watchers: Arc<crate::watchers::Watchers>) -> Self {
        let tasks = crate::tasks::Tasks::new(Arc::clone(&manager), "/proc/meminfo".into());
        Daemon {
            tasks,
            manager,
            watchers,
            pi_bridges: Arc::new(crate::pi_bridge::PiBridges::new()),
            usage: crate::usage::UsageCache::new(),
            search_gate: Arc::new(SearchGate::new()),
        }
    }

    /// Attach the usage poller's cache (the daemon's only quota source).
    pub fn with_usage(mut self, cache: Arc<crate::usage::UsageCache>) -> Self {
        self.usage = cache;
        self
    }

    /// Use a collector that also records the history of each pane.
    pub fn with_tasks(mut self, tasks: Arc<crate::tasks::Tasks>) -> Self {
        self.tasks = tasks;
        self
    }

    /// Accept loop. Runs until the listener itself errors (e.g. the socket
    /// file is removed out from under it); per-connection errors are logged
    /// and otherwise ignored.
    pub fn serve(&self, listener: LocalListener) -> anyhow::Result<()> {
        loop {
            match listener.accept() {
                Ok(stream) => {
                    let manager = Arc::clone(&self.manager);
                    let watchers = Arc::clone(&self.watchers);
                    let usage = Arc::clone(&self.usage);
                    let pi_bridges = Arc::clone(&self.pi_bridges);
                    let search_gate = Arc::clone(&self.search_gate);
                    let tasks = Arc::clone(&self.tasks);
                    let started = thread::Builder::new().spawn(move || {
                        if let Err(e) = handle_connection(
                            manager, watchers, usage, pi_bridges, search_gate, tasks, stream,
                        ) {
                            eprintln!("amber daemon: connection error: {e}");
                        }
                    });
                    // Too many threads on the machine must not end every session.
                    if let Err(e) = started {
                        eprintln!("amber daemon: could not serve a connection: {e}");
                    }
                }
                Err(e) => eprintln!("amber daemon: accept error: {e}"),
            }
        }
    }

    #[cfg(test)]
    pub fn serve_one_for_test(&self, stream: LocalStream) -> anyhow::Result<()> {
        handle_connection(
            Arc::clone(&self.manager),
            Arc::clone(&self.watchers),
            Arc::clone(&self.usage),
            Arc::clone(&self.pi_bridges),
            Arc::clone(&self.search_gate),
            Arc::clone(&self.tasks),
            stream,
        )
    }
}

/// Bind the daemon's unix socket at `path`, handling leftovers safely:
/// - nothing there -> bind;
/// - a live socket (another daemon answers a connect) -> error, NEVER unlink
///   a running daemon's socket out from under it;
/// - a stale socket file (connect refused: previous daemon crashed/was
///   SIGKILLed) -> remove it and bind.
pub fn prepare_socket(path: &std::path::Path) -> anyhow::Result<LocalListener> {
    #[cfg(unix)]
    {
        if path.exists() {
            match transport::connect(path) {
                Ok(_) => anyhow::bail!(
                    "another daemon is already listening on {}",
                    path.display()
                ),
                Err(_) => std::fs::remove_file(path)?,
            }
        }
        Ok(transport::bind(path)?)
    }
    #[cfg(windows)]
    {
        Ok(transport::bind(path)?)
    }
}

/// Write every byte, giving up after `timeout` in total.
///
/// `SO_SNDTIMEO` alone is NOT enough, and `write_all` makes it worse:
/// - a unix-socket `write` that queues part of the buffer and then hits
///   `SO_SNDTIMEO` returns a **short count, not an error** — indistinguishable
///   from an ordinary short write;
/// - `write_all` therefore loops and restarts the kernel's clock, so a wedged
///   client can hold the caller for a multiple of the timeout (measured: ~2x
///   on a 180 KiB frame).
///
/// So this checks a wall-clock deadline itself: the socket timeout stops any
/// single `write` from blocking forever, and the deadline stops the retry loop
/// from stacking timeouts. The bound is one `timeout`, full stop. A partial
/// frame is fine — the caller severs the connection, so nothing ever reads the
/// desynchronised stream.
pub(crate) fn write_bounded<W: Write + ?Sized>(
    w: &mut W,
    mut buf: &[u8],
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // Windows named pipes are deliberately nonblocking. A full
                // pipe is not a dead client until the existing wall-clock
                // budget expires, so retry with a small backoff rather than
                // burning a CPU core in a yield-only spin.
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                thread::sleep(remaining.min(std::time::Duration::from_millis(1)));
            }
            Err(e) => return Err(e),
        }
        if !buf.is_empty() && std::time::Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
    }
    Ok(())
}

/// Write one frame to a client. Every daemon->client write goes through here,
/// so this is where "a client that stops reading must never wedge the daemon"
/// is enforced: the connection carries a [`CLIENT_WRITE_TIMEOUT`]
/// (`SO_SNDTIMEO`, set in [`handle_connection`]), and on timeout/error the
/// socket is **shut down both ways**.
///
/// Shutdown, not just an error return, because:
/// - a timed-out write may have emitted a PARTIAL frame — the stream is
///   no longer frame-aligned and must not carry another byte;
/// - it unblocks the connection's read thread (blocked in `read`), which then
///   sees EOF and runs `handle_connection`'s cleanup, releasing every
///   subscription this client held. That release is what lets a session whose
///   only subscriber was the wedged client resume: the pty reader's next
///   `try_send` sees the closed channel and prunes the dead subscriber instead
///   of backpressuring the child forever.
///
/// The client reconnects (the app already auto-reconnects).
fn write_frame(writer: &SharedWriter, frame: &Frame) -> anyhow::Result<()> {
    match write_frame_inner(writer, frame, None) {
        FrameWrite::Failed(e) => Err(e),
        // Unguarded writes are never skipped.
        FrameWrite::Written | FrameWrite::Skipped => Ok(()),
    }
}

/// Write one frame for a specific subscription, unless that subscription has
/// been superseded (replaced, detached, renamed away, or its connection
/// ended). The cancellation check and the write happen under the SAME hold
/// of the shared writer lock, and encoding happens BEFORE the lock is taken,
/// so the lock is held only across this one bounded frame:
///
/// - a forwarder that acquires the lock BEFORE the subscription is
///   cancelled completes its frame before any replacement announcement can
///   be written (that announcement needs the same lock) — the bytes precede
///   the new generation on the wire;
/// - a forwarder that acquires the lock AFTER cancellation observes it and
///   writes nothing, however many chunks are still queued for it.
///
/// That is what keeps a stale replay/live chunk from ever landing between a
/// replacement `AttachBacklog` announcement and its replay frame.
fn write_frame_if_current(
    writer: &SharedWriter,
    frame: &Frame,
    token: &SubscriptionToken,
) -> FrameWrite {
    write_frame_inner(writer, frame, Some(token))
}

/// Outcome of a [`write_frame_if_current`] attempt.
enum FrameWrite {
    /// The frame was written in full.
    Written,
    /// The subscription had been cancelled under the writer lock; nothing
    /// was written (not even a partial frame).
    Skipped,
    /// The write failed and the socket was shut down, exactly as
    /// [`write_frame`] handles it.
    Failed(anyhow::Error),
}

fn write_frame_inner(
    writer: &SharedWriter,
    frame: &Frame,
    token: Option<&SubscriptionToken>,
) -> FrameWrite {
    let bytes = proto::encode(frame);
    let mut w = writer.lock().unwrap();
    if token.is_some_and(|t| t.is_cancelled()) {
        return FrameWrite::Skipped;
    }
    match write_bounded(&mut *w, &bytes, CLIENT_WRITE_TIMEOUT) {
        Ok(()) => FrameWrite::Written,
        Err(e) => {
            let who = match frame {
                Frame::Data { session, .. } | Frame::Backlog { session, .. } => {
                    format!(" (session {session})")
                }
                Frame::Control(_) => String::new(),
            };
            eprintln!("amber daemon: dropping client{who}: write failed: {e}");
            let _ = w.shutdown();
            FrameWrite::Failed(e.into())
        }
    }
}

fn parse_kind(kind: &str) -> anyhow::Result<SessionKind> {
    match kind {
        "shell" => Ok(SessionKind::Shell),
        "claude" => Ok(SessionKind::Claude),
        "grok" => Ok(SessionKind::Grok),
        "codex" => Ok(SessionKind::Codex),
        "opencode" => Ok(SessionKind::OpenCode),
        "hermes" => Ok(SessionKind::Hermes),
        "pi" => Ok(SessionKind::Pi),
        "muse" => Ok(SessionKind::Muse),
        other => anyhow::bail!("unknown session kind: {other}"),
    }
}

/// Should this Attach suppress historical backlog replay? Spec §5: a plain
/// terminal (raw client) cannot safely replay an alt-screen (agent TUI)
/// session's history — it relies on the child's next repaint instead.
/// xterm.js clients (raw_client=false, a full emulator) and shell sessions
/// always get the backlog. Unknown kind (missing metadata) replays too:
/// losing scrollback is worse than a cosmetic glitch we cannot prove.
fn suppress_backlog(raw_client: bool, kind: Option<SessionKind>) -> bool {
    raw_client && kind.is_some_and(|k| k.is_agent())
}

const PI_EVENT_MAX_BYTES: usize = 4 * 1024 * 1024;

fn validate_pi_event(event: &serde_json::Value) -> anyhow::Result<()> {
    let Some(kind) = event.get("kind").and_then(serde_json::Value::as_str) else {
        anyhow::bail!("Pi event is missing a string kind");
    };
    if kind.is_empty() {
        anyhow::bail!("Pi event kind must not be empty");
    }
    if serde_json::to_vec(event)?.len() > PI_EVENT_MAX_BYTES {
        anyhow::bail!("Pi event exceeds the 4 MiB limit");
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct ConnectionDeps<'a> {
    manager: &'a Arc<SessionManager>,
    watchers: &'a Arc<crate::watchers::Watchers>,
    usage: &'a Arc<crate::usage::UsageCache>,
    pi_bridges: &'a Arc<crate::pi_bridge::PiBridges>,
    search_gate: &'a Arc<SearchGate>,
    tasks: &'a Arc<crate::tasks::Tasks>,
}

/// Per-connection loop: decode frames from the read half, dispatch each one,
/// and reply/forward via the shared write half.
fn handle_connection(
    manager: Arc<SessionManager>,
    watchers: Arc<crate::watchers::Watchers>,
    usage: Arc<crate::usage::UsageCache>,
    pi_bridges: Arc<crate::pi_bridge::PiBridges>,
    search_gate: Arc<SearchGate>,
    tasks: Arc<crate::tasks::Tasks>,
    stream: LocalStream,
) -> anyhow::Result<()> {
    let (read_half, writer) = stream.into_split()?;
    // On Unix this retains the existing SO_SNDTIMEO protection. Windows pipes
    // are nonblocking and rely on write_bounded's wall-clock deadline instead.
    writer.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
    let writer: SharedWriter = Arc::new(Mutex::new(writer));
    let mut subscriptions: Subscriptions = Vec::new();
    let mut pi_registration: Option<(String, u64)> = None;
    let search_epoch = Arc::new(AtomicU64::new(0));
    let input_outcomes = Arc::new(InputOutcomeWatch::new());
    let deps = ConnectionDeps {
        manager: &manager,
        watchers: &watchers,
        usage: &usage,
        pi_bridges: &pi_bridges,
        search_gate: &search_gate,
        tasks: &tasks,
    };
    let result = connection_loop(
        deps,
        &writer,
        read_half,
        &mut subscriptions,
        &mut pi_registration,
        &search_epoch,
        &input_outcomes,
    );
    search_epoch.fetch_add(1, Ordering::Relaxed);
    // However the connection ended, release every subscription it held.
    // Cancel BEFORE unsubscribing so a forwarder still holding queued
    // chunks observes the cancellation on its next guarded write instead
    // of draining them onto a connection that is going away.
    for (_, sess, id, token) in subscriptions {
        token.cancel();
        sess.unsubscribe(id);
    }
    if let Some((name, generation)) = pi_registration {
        if pi_bridges.unregister(&name, generation) {
            watchers.broadcast_pi(&ControlMsg::PiBridgeStatus { name, available: false });
        }
    }
    result
}

fn connection_loop(
    deps: ConnectionDeps<'_>,
    writer: &SharedWriter,
    mut read_half: LocalReader,
    subscriptions: &mut Subscriptions,
    pi_registration: &mut Option<(String, u64)>,
    search_epoch: &Arc<AtomicU64>,
    input_outcomes: &Arc<InputOutcomeWatch>,
) -> anyhow::Result<()> {
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];

    loop {
        while let Some(decoded) = decoder.next_decoded()? {
            match decoded {
                Decoded::Frame(frame) => {
                    handle_frame(
                        deps,
                        writer,
                        frame,
                        subscriptions,
                        pi_registration,
                        search_epoch,
                        input_outcomes,
                    )
                }
                // Forward-compat: a control body this build can't decode (e.g. a
                // newer client's new message). Framing is length-prefixed and the
                // frame is already consumed, so log-and-skip on the read thread
                // (cheap, no reply — that would be a read-thread write) instead of
                // dropping the whole multiplexed connection over one gesture.
                Decoded::UndecodableControl(e) => {
                    eprintln!("amber daemon: skipping undecodable control frame: {e}");
                }
            }
        }
        let n = read_half.read(&mut buf)?;
        if n == 0 {
            return Ok(()); // client disconnected
        }
        decoder.feed(&buf[..n]);
    }
}

fn handle_frame(
    deps: ConnectionDeps<'_>,
    writer: &SharedWriter,
    frame: Frame,
    subscriptions: &mut Subscriptions,
    pi_registration: &mut Option<(String, u64)>,
    search_epoch: &Arc<AtomicU64>,
    input_outcomes: &Arc<InputOutcomeWatch>,
) {
    match frame {
        Frame::Control(msg) => {
            handle_control(
                deps, writer, msg, subscriptions, pi_registration, search_epoch,
            )
        }
        Frame::Data { session, bytes } => {
            // Input from the client: admit to the session incarnation's
            // bounded FIFO and return to the reader immediately (P1). The
            // blocking pty write runs on that queue's own worker, so one
            // pane whose child stopped reading can no longer stall this
            // connection's control frames (ListSessions, Create, Kill…)
            // or any peer pane. Admission stays bound to the exact
            // incarnation that was current under the transition guard:
            // after a kill/rename the frame either landed in the dying
            // incarnation's FIFO (cancelled with it) or above in the
            // replacement's — never carried across.
            //
            // No silent loss, in either direction of the admission:
            // a refused frame (queue full, manually suspended, suspend
            // transition still pending, closed incarnation, stale
            // name) was rejected whole before acceptance, and an
            // accepted frame's terminal outcome may land long after
            // this reader moves on (child stops reading, session
            // killed, phase change cancels the suffix). Both are
            // handed to this connection's one bounded watcher thread
            // (see `InputOutcomeWatch`), which reports them as
            // explicit `Error` frames on THIS connection — never a
            // socket write on this reader, on the queue worker, or
            // under the queue/transition locks. Refusals keep the
            // historical carry-on: the connection and its other
            // control ops stay usable, and the rejection itself is
            // coalesced so a stream of keystrokes aimed at a
            // dead/suspended pane yields one visible notice, not one
            // per keystroke. No wire change: `Error` is an existing
            // variant, and no refused input bytes are ever echoed.
            match deps.manager.admit_input(&session, &bytes) {
                Ok(ticket) => {
                    input_outcomes.note_accepted(&session);
                    let tx = input_outcomes.sender(writer);
                    let watch = Arc::clone(input_outcomes);
                    ticket.watch_terminal(move |outcome| {
                        watch.enqueue_outcome(&tx, session.clone(), outcome);
                    });
                }
                Err(e) => {
                    input_outcomes.report_rejected(writer, &session, &e.to_string());
                }
            }
        }
        // Daemon -> client only. A client sending one is well-formed but
        // meaningless here; ignore rather than tear down the connection (same
        // rule as the daemon-only ControlMsg variants).
        Frame::Backlog { .. } => {}
    }
}

fn handle_control(
    deps: ConnectionDeps<'_>,
    writer: &SharedWriter,
    msg: ControlMsg,
    subscriptions: &mut Subscriptions,
    pi_registration: &mut Option<(String, u64)>,
    search_epoch: &Arc<AtomicU64>,
) {
    let ConnectionDeps {
        manager,
        watchers,
        usage,
        pi_bridges,
        search_gate,
        tasks,
    } = deps;
    match msg {
        ControlMsg::Create { name, cwd, kind, title } => {
            let result = parse_kind(&kind)
                .and_then(|k| manager.create_with_title(&name, cwd.clone(), k, title.as_deref()));
            let reply = match &result {
                Ok(_) => ControlMsg::Created { name: name.clone() },
                Err(e) => ControlMsg::Error { msg: e.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
            if result.is_ok() {
                // A title-bearing create has a two-part positive confirmation:
                // Created first, then TitleSet after the persisted metadata is
                // read back. Plain Create keeps the old one-ack wire behavior.
                let info = manager
                    .session_infos()
                    .ok()
                    .and_then(|infos| infos.into_iter().find(|i| i.name == name));
                if title.is_some() {
                    if let Some(info) = &info {
                        let _ = write_frame(
                            writer,
                            &Frame::Control(ControlMsg::TitleSet {
                                name: name.clone(),
                                title: info.title.clone(),
                            }),
                        );
                    }
                }
                // Publish daemon truth before the fsync-backed journal append.
                // Otherwise a watcher that subscribes after the Created ack can
                // receive a duplicate added-only delta after its full snapshot.
                if let Some(info) = info {
                    watchers.broadcast(&ControlMsg::SessionsChanged {
                        added: vec![info],
                        removed: vec![],
                    });
                }
                manager.record_recovery_event(
                    "info", "session.created", Some(&name),
                    format!("created {kind} session in {cwd}"), None,
                );
            }
        }
        ControlMsg::ListSessions => {
            let names = manager.names();
            let _ = write_frame(writer, &Frame::Control(ControlMsg::SessionList { names }));
        }
        ControlMsg::Attach { name, raw_client, preview: _preview, resume } => {
            let Some(sess) = manager.session(&name) else {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error {
                        msg: format!("no such session: {name}"),
                    }),
                );
                return;
            };
            // Idempotent per connection: a re-Attach (reconnect resubscribe, or a
            // pane remount on tab/workspace switch) must REPLACE this connection's
            // prior subscription for the session, not stack a second subscriber —
            // otherwise every pty byte is delivered twice and reads as duplicated
            // input. Drop any existing subscription for this name first.
            subscriptions.retain(|(sess_name, prev, id, prev_token)| {
                if *sess_name == name {
                    // Invalidate the superseded forwarder FIRST: its queued
                    // replay/live chunks must never be written again, even
                    // though unsubscribe alone leaves them drainable from
                    // its channel. Cancelling here (before the replacement
                    // announce below is written under the writer lock) is
                    // what serializes the old generation against the new.
                    prev_token.cancel();
                    prev.unsubscribe(*id);
                    false
                } else {
                    true
                }
            });
            // Delta replay: a client presenting a valid (epoch, offset)
            // watermark gets only the bytes it has not seen; everyone else —
            // raw CLI clients, amber web, first attaches — gets today's full
            // replay. `subscribe_from` makes that call against the ring.
            let sub = sess.subscribe_from(
                resume.as_ref().map_or(0, |r| r.epoch),
                resume.as_ref().map_or(0, |r| r.offset),
            );
            // Spec §5 reconnect semantics: a raw client (plain terminal)
            // attaching to an alt-screen (claude) session gets NO historical
            // backlog — replaying alt-screen/cursor sequences into a cold
            // terminal corrupts it. The child is nudged to repaint below.
            // Shell sessions, and all xterm.js attaches, replay in full.
            let skip_backlog = suppress_backlog(raw_client, manager.session_kind(&name));
            // Registered BEFORE the forwarder starts so connection teardown
            // always releases it (unsubscribe is retain-based, so the
            // forwarder's own error-path unsubscribe stays safe/idempotent).
            // The token is unique to THIS attach generation: every later
            // replace/detach/disconnect of this subscription cancels it,
            // and the forwarder checks it under the writer lock before
            // writing the replay or any live chunk.
            let token = SubscriptionToken::new();
            subscriptions.push((name.clone(), Arc::clone(&sess), sub.id, token.clone()));
            if skip_backlog {
                // Repaint nudge: resize one column away and back delivers two
                // SIGWINCHes with a real size change, which alt-screen TUIs
                // (claude/ink) answer with a full redraw — the same trick the
                // app uses after reconnect (Pane.tsx). Best-effort: a nudge
                // failure must not tear down the attach.
                if let Some((rows, cols)) = sess.size() {
                    let _ = sess.resize(rows, cols.saturating_sub(1).max(1));
                    let _ = sess.resize(rows, cols);
                }
            }
            // Announce the replay to clients that opted in via `resume`:
            // whether the next ONE Data frame is the whole scrollback (reset
            // first) or just the missing tail (append), plus their next
            // watermark. Written HERE on the read thread under the shared
            // writer mutex BEFORE the forwarder exists, so it strictly
            // precedes that frame. Never sent to legacy clients — a strict
            // decoder (`amber attach`) would reject an unknown variant and
            // drop the connection. If the announce fails the client is gone:
            // release the subscription and skip the forwarder entirely.
            if resume.is_some() && !skip_backlog {
                let announce = Frame::Control(ControlMsg::AttachBacklog {
                    name: name.clone(),
                    epoch: sess.scrollback_epoch(),
                    end_offset: sub.end_offset,
                    full: sub.full,
                });
                // Guarded by this attach's token like every frame the
                // forwarder will write: the check and the write are atomic
                // under the writer lock against a later cancellation, so
                // the announcement and its one replay frame can never be
                // split by a stale generation's bytes. (The token is fresh
                // here, so Skipped is unreachable today; Failed is the
                // historical client-gone path.)
                match write_frame_if_current(writer, &announce, &token) {
                    FrameWrite::Written => {}
                    FrameWrite::Skipped | FrameWrite::Failed(_) => {
                        token.cancel();
                        sess.unsubscribe(sub.id);
                        return;
                    }
                }
            }
            let writer = Arc::clone(writer);
            // `sess` moves into the forwarder so it can report the exit code.
            // `token` moves with it: every frame below (replay, live chunks,
            // Exit) is written via `write_frame_if_current`, so once this
            // subscription is replaced/detached/disconnected the forwarder
            // writes nothing further — including chunks already queued in
            // `rx` — instead of interleaving stale bytes into the next
            // attach generation on this connection.
            thread::spawn(move || {
                // Replay the historical backlog HERE, off the connection's read
                // thread. The scrollback is capped at MBs, and a client is only
                // as fast as it can render it — writing it on the read thread
                // froze that thread mid-write, so every control frame
                // (Create/Kill/Resize) multiplexed behind the Attach on the same
                // socket went unread until the client finished draining. That is
                // the "panes render but no button does anything" failure.
                //
                // Sent as ONE frame, matching the client's contract: the app
                // settles stale mouse modes after the FIRST post-attach message
                // (the renderer's `settleReplayedModes`), so splitting the
                // replay would fire that settlement mid-backlog and let later
                // bytes re-enable mouse tracking.
                // Ordering holds: this snapshot predates every chunk in `rx`.
                //
                // A FULL replay leads with the session's mode preamble: the
                // ring is capped and a full-screen TUI writes its mode enables
                // once, at startup, so the retained window can no longer put a
                // cold terminal into the alt screen or restore its mouse
                // protocol (see `amber_core::modes`). Prepending it here — not
                // as a separate frame — keeps the "the next Data frame IS the
                // replay" contract exact.
                //
                // The preamble is ~50 bytes and usually EMPTY (any session not
                // on the alt screen), so the common path still MOVES the
                // backlog into the frame. Only when there really is a preamble
                // is a combined buffer built — once, with the exact capacity,
                // rather than extending the preamble and reallocating a
                // multi-MiB buffer at the ring cap.
                let replay = if sub.preamble.is_empty() {
                    sub.backlog
                } else {
                    let mut combined = Vec::with_capacity(sub.preamble.len() + sub.backlog.len());
                    combined.extend_from_slice(&sub.preamble);
                    combined.extend_from_slice(&sub.backlog);
                    combined
                };
                // An opt-in client (`resume` present) is always answered with the
                // frame, even when it is empty: its router arms "the next Data
                // frame is the replay" when it sends the Attach, and an empty
                // replay that never arrives would leave that armed — the next
                // LIVE frame would then be tagged as scrollback and reset (or
                // duplicate) a pane's history. Legacy clients keep the old
                // shape exactly: no resume, and no empty frame.
                if !skip_backlog && (resume.is_some() || !replay.is_empty()) {
                    let frame = Frame::Data { session: name.clone(), bytes: replay };
                    match write_frame_if_current(&writer, &frame, &token) {
                        FrameWrite::Written => {}
                        // Superseded before the replay was written: the
                        // replacement generation owns the wire now. Write
                        // nothing, drain nothing.
                        FrameWrite::Skipped => return,
                        FrameWrite::Failed(_) => {
                            sess.unsubscribe(sub.id);
                            return;
                        }
                    }
                }
                let rx = sub.rx;
                while let Ok(chunk) = rx.recv() {
                    let frame = Frame::Data { session: name.clone(), bytes: chunk };
                    match write_frame_if_current(&writer, &frame, &token) {
                        FrameWrite::Written => {}
                        // Superseded with chunks still queued: drop them.
                        // The replacement attach replays from the ring, so
                        // nothing is lost and nothing is delivered twice.
                        FrameWrite::Skipped => return,
                        FrameWrite::Failed(_) => return,
                    }
                }
                // Channel closed: either the child exited (the pty reader
                // clears all subscribers) or this subscriber was pruned as a
                // laggard. If the child is gone, tell the client the pane
                // ended. The exit code is recorded by a separate waiter
                // thread, so give it a moment to land.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    // A superseded forwarder must not report the exit into
                    // the replacement generation either; the live attach
                    // reports it.
                    if token.is_cancelled() {
                        return;
                    }
                    if let Some(code) = sess.exit_code() {
                        let _ = write_frame_if_current(
                            &writer,
                            &Frame::Control(ControlMsg::Exit { name, code }),
                            &token,
                        );
                        return;
                    }
                    if std::time::Instant::now() > deadline {
                        return; // pruned while the child is still alive
                    }
                    thread::sleep(std::time::Duration::from_millis(20));
                }
            });
        }
        ControlMsg::PiHook {
            name,
            event,
            session_id,
            session_file,
            cwd,
            pid,
            pid_start_time,
        } => {
            // Pi hooks are deliberately not fire-and-forget: a just-spawned
            // supervisor may not yet be registered, so the hook client retries
            // only the explicit "not registered yet" error. Every other
            // process/cwd/path mismatch fails closed and is acknowledged as an
            // error without touching state.
            let result = manager.record_pi_hook(
                &name,
                &event,
                &session_id,
                session_file.as_deref(),
                Path::new(&cwd),
                (pid, pid_start_time),
            );
            match result {
                Ok(()) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::PiHookAck { name: name.clone() }),
                    );
                    // A validated Pi start/shutdown changes the restore
                    // record; capture the session now (off this read thread).
                    {
                        let manager = Arc::clone(manager);
                        let name = name.clone();
                        thread::spawn(move || {
                            if let Err(e) = manager.snapshot_session(&name) {
                                eprintln!("amber daemon: event snapshot failed for {name}: {e}");
                            }
                        });
                    }
                    if let Ok(infos) = manager.session_infos() {
                        if let Some(info) = infos.into_iter().find(|info| info.name == name) {
                            watchers.broadcast(&ControlMsg::SessionsChanged {
                                added: vec![info], removed: vec![],
                            });
                        }
                    }
                }
                Err(error) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                    );
                }
            }
        }
        ControlMsg::ReportRunState { name, state, seq } => {
            // A claude session's supervisor reporting its phase. Store it and
            // fan the updated SessionInfo out to watchers via the existing
            // non-blocking broadcast (bounded queue + forwarder). Every valid
            // sequence gets an ack, including stale/duplicate retries; an
            // invalid report gets Error instead.
            match manager.set_run_state_report(&name, &state, seq) {
                Ok(applied) => {
                    if applied {
                        if let Ok(infos) = manager.session_infos() {
                            if let Some(info) = infos.into_iter().find(|i| i.name == name) {
                                watchers.broadcast(&ControlMsg::SessionsChanged {
                                    added: vec![info],
                                    removed: vec![],
                                });
                            }
                        }
                    }
                    // Ack duplicates/stale reports too: retry is idempotent and
                    // must stop once this sequence is known not to be newer.
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::RunStateAck { name: name.clone(), seq }),
                    );
                    // An agent (re)start or a drop to shell-fallback changes
                    // what a reboot must restore. Capture this session now —
                    // off this read thread, since a persist can write a full
                    // scrollback ring and must never delay control frames.
                    if applied && (state == "shell-fallback" || state == "claude") {
                        let manager = Arc::clone(manager);
                        let name = name.clone();
                        thread::spawn(move || {
                            if let Err(e) = manager.snapshot_session(&name) {
                                eprintln!("amber daemon: event snapshot failed for {name}: {e}");
                            }
                        });
                    }
                }
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                }
            }
        }
        ControlMsg::SupervisorHello { name } => {
            // This connection is opened only by `amber run` on Windows. The
            // bounded queue and its writer-forwarder keep supervisor commands
            // off every GUI/web/attach connection.
            #[cfg(windows)]
            {
                let (tx, rx) = std::sync::mpsc::sync_channel(4);
                match manager.register_supervisor(&name, tx) {
                    Ok(()) => {
                        let writer = Arc::clone(writer);
                        thread::spawn(move || {
                            while let Ok(suspend) = rx.recv() {
                                let command = if suspend { "suspend" } else { "resume" };
                                if write_frame(
                                    &writer,
                                    &Frame::Control(ControlMsg::SupervisorCommand {
                                        name: name.clone(),
                                        command: command.to_string(),
                                    }),
                                )
                                .is_err()
                                {
                                    break;
                                }
                            }
                        });
                    }
                    Err(error) => {
                        let _ = write_frame(
                            writer,
                            &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                        );
                    }
                }
            }
            #[cfg(not(windows))]
            let _ = name;
        }
        // A supervisor may only receive commands after it registered. A
        // client-originated command is intentionally inert.
        ControlMsg::SupervisorCommand { .. } => {}
        // Slice 3: park/un-park a claude session to free its RAM. Signal the
        // supervisor (SIGUSR1/SIGUSR2); the supervisor reports the resulting phase
        // ("suspended"/"claude") back via ReportRunState, which fans the change to
        // watchers. On success, no reply (fire-and-forget, like ReportRunState);
        // only a failure gets a small Error frame.
        ControlMsg::Suspend { name } => {
            match manager.suspend(&name, SuspendOrigin::Manual) {
                Ok(()) => manager.record_recovery_event(
                    "info", "session.suspended", Some(&name),
                    "manually suspended", None,
                ),
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                }
            }
        }
        ControlMsg::Resume { name } => {
            match manager.resume(&name, ResumeCause::Manual) {
                Ok(true) => manager.record_recovery_event(
                    "info", "session.resumed", Some(&name),
                    "manually resumed", None,
                ),
                Ok(false) => {}
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                }
            }
        }
        ControlMsg::SetMemoryBudget { mb } => {
            // mb == 0 means "auto". Persist + re-derive + move the session
            // leaves + flip the guardian's live handle, all in the manager.
            let reply = match manager.set_memory_budget((mb != 0).then_some(mb)) {
                Ok(status) => ControlMsg::BudgetApplied {
                    mb: status.configured_mb.unwrap_or(0),
                    effective_budget_kb: status.effective_budget_kb.unwrap_or(0),
                    cgroup_limit_kb: status.cgroup_limit_kb.unwrap_or(0),
                    session_high_kb: status.session_high_kb,
                },
                Err(e) => ControlMsg::Error { msg: e.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::GetMemoryBudget => {
            let reply = match manager.get_memory_budget() {
                Ok(status) => ControlMsg::BudgetApplied {
                    mb: status.configured_mb.unwrap_or(0),
                    effective_budget_kb: status.effective_budget_kb.unwrap_or(0),
                    cgroup_limit_kb: status.cgroup_limit_kb.unwrap_or(0),
                    session_high_kb: status.session_high_kb,
                },
                Err(e) => ControlMsg::Error { msg: e.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::GetCapabilities => {
            // Solicited discovery only (B1): reply on this connection with
            // the features this build implements. Never broadcast.
            let reply = Frame::Control(ControlMsg::Capabilities {
                features: proto::supported_features(),
            });
            let _ = write_frame(writer, &reply);
        }
        ControlMsg::GetMemoryDetails => {
            // Explicit, read-only, capability-gated by callers. Collection
            // is single-flight/cached/budgeted in `memory_details`; the
            // reply goes to this connection only, never to watchers.
            let reply = match manager.memory_details() {
                Ok(report) => ControlMsg::MemoryDetails { report },
                Err(e) => ControlMsg::Error { msg: e.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::GetTasks { request_id, open, history } => {
            // A client asks again when it gets no answer.
            let Some(permit) = tasks.admit(Arc::as_ptr(writer) as usize) else { return };
            let (tasks, writer) = (Arc::clone(tasks), Arc::clone(writer));
            // Without room for another thread there is no answer either.
            let _ = thread::Builder::new().spawn(move || {
                let report = tasks.answer(&open, history);
                let reply = ControlMsg::Tasks { request_id, report };
                let _ = write_frame(&writer, &Frame::Control(reply));
                drop(permit);
            });
        }
        ControlMsg::TaskAction { request_id, pane, pid, start_time, whole_tree, action } => {
            let refuse = |why: &str| {
                let error = Some(format!("{why} Nothing was done."));
                let reply = ControlMsg::TaskActionDone { request_id, reached: 0, error };
                let _ = write_frame(writer, &Frame::Control(reply));
            };
            let Some(permit) = tasks.admit(Arc::as_ptr(writer) as usize) else {
                return refuse("Amber is busy right now.");
            };
            let (manager, tasks, writer) =
                (Arc::clone(manager), Arc::clone(tasks), Arc::clone(writer));
            let started = thread::Builder::new().spawn(move || {
                let request =
                    crate::task_actions::Request { pane, pid, start_time, whole_tree, action };
                let (reached, error) = match crate::task_actions::act(&manager, &request) {
                    Ok((reached, advice)) => (reached, advice.map(String::from)),
                    Err(error) => (0, Some(error)),
                };
                tasks.look_again();
                let reply = ControlMsg::TaskActionDone { request_id, reached, error };
                let _ = write_frame(&writer, &Frame::Control(reply));
                drop(permit);
            });
            if started.is_err() {
                refuse("Too many threads are running for Amber to start another one.");
            }
        }
        ControlMsg::Focus { name } => {
            if let Err(e) = manager.focus_session(&name) {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                );
            }
        }
        ControlMsg::DumpBacklog { name } => {
            let Some(sess) = manager.session(&name) else {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error {
                        msg: format!("no such session: {name}"),
                    }),
                );
                return;
            };
            // The reply can be up to the full ring (~2 MiB). Snapshot AND write
            // it on a forwarder thread — never inline on the read thread. A big
            // inline write to a slow client would head-of-line-block every
            // control frame multiplexed on the same socket (the backlog HOL
            // lesson). One frame: ring cap ≪ MAX_FRAME_LEN, no chunking.
            let writer = Arc::clone(writer);
            thread::spawn(move || {
                let bytes = sess.scrollback();
                // A dedicated binary frame, not `ControlMsg::Backlog`: as a
                // control message the bytes went through serde-JSON as a numeric
                // array, so a 2 MiB ring became ~8 MB of decimal text here and a
                // 2-million-element array on the client — per pane, per save.
                let _ = write_frame(&writer, &Frame::Backlog { session: name, bytes });
            });
        }
        ControlMsg::SearchScrollback { request_id, query, names, limit } => {
            // Validate tiny request bounds inline, then move scoped ring copies,
            // scan, and response write off the multiplexed connection's read
            // thread. A newer request on this connection cancels stale work.
            if crate::search::validate_query(&query).is_err()
                || names.len() > 1_000
                || names.iter().any(|name| name.len() > 512)
            {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error {
                        msg: "invalid scrollback search request".to_string(),
                    }),
                );
                return;
            }
            let manager = Arc::clone(manager);
            let writer = Arc::clone(writer);
            let search_epoch = Arc::clone(search_epoch);
            // Bump the epoch first, even for a request refused below: the
            // newest request on this connection is the only one whose work
            // may still publish, so superseded running or waiting work on
            // this connection cancels promptly either way.
            let token = search_epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            // Bounded admission: at most MAX_CONCURRENT_SEARCHES scans run at
            // once and at most MAX_PENDING_SEARCHES are admitted in total.
            // A superseded search still briefly counts until its worker
            // notices the epoch bump and releases its slot, so a burst of
            // rapid typing on one connection can transiently see the busy
            // reply; the client can simply search again.
            let Some(permit) = search_gate.try_admit() else {
                let _ = write_frame(
                    &writer,
                    &Frame::Control(ControlMsg::Error { msg: SEARCH_BUSY_MSG.to_string() }),
                );
                return;
            };
            let search_gate = Arc::clone(search_gate);
            thread::spawn(move || {
                let cancelled = || search_epoch.load(Ordering::Relaxed) != token;
                // Wait for one of the two scan slots, abandoning promptly if
                // this request was superseded while waiting.
                let Some(_permit) = search_gate.acquire_running(permit, &cancelled) else {
                    return;
                };
                let reply = match manager.search_scrollback_cancellable(&query, &names, limit, &cancelled) {
                    Ok(Some(results)) => Some(ControlMsg::SearchResults { request_id, query, results }),
                    Ok(None) => None,
                    Err(error) => Some(ControlMsg::Error { msg: error.to_string() }),
                };
                // Re-check supersession immediately before publishing: work
                // that finished scanning just as a newer request arrived
                // must not send its now-stale reply.
                if !cancelled() {
                    if let Some(reply) = reply {
                        // Release the scan slot before the potentially
                        // blocking write so a wedged client cannot hold it.
                        drop(_permit);
                        let _ = write_frame(&writer, &Frame::Control(reply));
                    }
                }
            });
        }
        ControlMsg::AgentHook { name } => {
            // A SessionStart hook just recorded a conversation for this
            // session. Capture it on this hook's own connection (blocking
            // nobody else) and ack only once the record is on disk, so the
            // hook's completion is the reliability guarantee.
            let reply = match manager.snapshot_session(&name) {
                Ok(()) => ControlMsg::SnapshotOk,
                Err(e) => ControlMsg::Error { msg: e.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::Snapshot => {
            let reply = match manager.snapshot() {
                Ok(()) => {
                    manager.record_recovery_event(
                        "info", "snapshot.completed", None,
                        "explicit snapshot completed", None,
                    );
                    ControlMsg::SnapshotOk
                }
                Err(e) => {
                    manager.record_recovery_event(
                        "error", "snapshot.failed", None, e.to_string(), None,
                    );
                    ControlMsg::Error { msg: e.to_string() }
                }
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::ListRecoveryEvents { limit } => {
            let reply = match manager.recovery_events(limit) {
                Ok(events) => ControlMsg::RecoveryEvents { events },
                Err(error) => ControlMsg::Error { msg: error.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::ClearRecoveryEvents => {
            let reply = match manager.clear_recovery_events() {
                Ok(()) => ControlMsg::RecoveryEventsCleared,
                Err(error) => ControlMsg::Error { msg: error.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::Resize { name, cols, rows } => {
            // A stale session name is not fatal to the connection — log and
            // carry on.
            if let Err(e) = manager.resize(&name, rows, cols) {
                eprintln!("amber daemon: resize of session {name} failed: {e}");
            }
        }
        ControlMsg::Kill { name } => {
            let existed = manager.session(&name).is_some();
            match manager.remove(&name) {
                Ok(()) if existed => {
                    if pi_bridges.remove(&name) {
                        watchers.broadcast_pi(&ControlMsg::PiBridgeStatus {
                            name: name.clone(), available: false,
                        });
                    }
                    watchers.broadcast(&ControlMsg::SessionsChanged {
                        added: vec![],
                        removed: vec![name.clone()],
                    });
                    manager.record_recovery_event(
                        "info", "session.killed", Some(&name),
                        "session killed by client request", None,
                    );
                }
                Ok(()) => {}
                Err(error) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                    );
                }
            }
        }
        ControlMsg::WatchSessions => {
            watchers.register_sessions(writer, || manager.session_infos().unwrap_or_default());
        }
        ControlMsg::WatchMemoryPressure { version } => {
            watchers.register_pressure(writer, version);
        }
        ControlMsg::WatchMemoryGuard { version } => watchers.register_guard(writer, version),
        ControlMsg::WatchPiEvents { version } => {
            watchers.register_pi(writer, version);
            // A watcher that reconnects needs current availability immediately;
            // status changes alone are insufficient after a transport gap.
            if version >= 1 {
                for info in manager.session_infos().unwrap_or_default() {
                    if info.kind == SessionKind::Pi.as_str() {
                        let _ = write_frame(
                            writer,
                            &Frame::Control(ControlMsg::PiBridgeStatus {
                                available: pi_bridges.contains(&info.name),
                                name: info.name,
                            }),
                        );
                    }
                }
            }
        }
        ControlMsg::PiBridgeHello { name } => {
            if manager.session_kind(&name) != Some(SessionKind::Pi) {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error {
                        msg: format!("Pi bridge rejected for non-Pi or missing session: {name}"),
                    }),
                );
                return;
            }
            if let Some((old_name, old_generation)) = pi_registration.take() {
                pi_bridges.unregister(&old_name, old_generation);
            }
            let registration = pi_bridges.register(&name);
            let generation = registration.generation;
            let bridge_name = registration.name.clone();
            let bridge_writer = Arc::clone(writer);
            thread::spawn(move || {
                while let Ok(command) = registration.rx.recv() {
                    if write_frame(
                        &bridge_writer,
                        &Frame::Control(ControlMsg::PiBridgeCommand {
                            name: bridge_name.clone(),
                            command,
                        }),
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });
            *pi_registration = Some((name.clone(), generation));
            watchers.broadcast_pi(&ControlMsg::PiBridgeStatus { name, available: true });
        }
        ControlMsg::PiBridgeCommand { name, command } => {
            if manager.session_kind(&name) != Some(SessionKind::Pi) {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error { msg: format!("not a Pi session: {name}") }),
                );
                return;
            }
            if let Err(error) = validate_pi_command(&command) {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                );
                return;
            }
            if !pi_bridges.contains(&name) {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::PiBridgeStatus { name, available: false }),
                );
                return;
            }
            if let Err(error) = pi_bridges.send(&name, command) {
                if !pi_bridges.contains(&name) {
                    let status = ControlMsg::PiBridgeStatus { name, available: false };
                    let _ = write_frame(writer, &Frame::Control(status.clone()));
                    watchers.broadcast_pi(&status);
                } else {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                    );
                }
            }
        }
        ControlMsg::PiEvent { name, seq, event } => {
            let authorized = pi_registration.as_ref().is_some_and(|(registered, generation)| {
                registered == &name
                    && manager.session_kind(&name) == Some(SessionKind::Pi)
                    && pi_bridges.is_current(&name, *generation)
            });
            if !authorized {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error {
                        msg: format!("unregistered Pi bridge event for session {name}"),
                    }),
                );
                return;
            }
            match validate_pi_event(&event) {
                Ok(()) => watchers.broadcast_pi(&ControlMsg::PiEvent { name, seq, event }),
                Err(error) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                    );
                }
            }
        }
        // Daemon-to-client only. A client-originated status is inert.
        ControlMsg::PiBridgeStatus { .. } => {}
        ControlMsg::ListSessionsDetailed => {
            let sessions = manager.session_infos().unwrap_or_default();
            let _ = write_frame(writer, &Frame::Control(ControlMsg::Sessions { sessions }));
        }
        ControlMsg::Detach { name } => {
            // Release this connection's subscriptions to that session. The
            // token is cancelled BEFORE unsubscribing so the forwarder
            // writes nothing further — not its late replay, not live chunks
            // already queued in its channel — even if this same connection
            // re-attaches a moment later (the fast detach/reattach a Pi
            // graphical-view switch performs). The forwarder thread exits
            // on its next guarded write or when its channel closes.
            subscriptions.retain(|(sess_name, sess, id, token)| {
                if *sess_name == name {
                    token.cancel();
                    sess.unsubscribe(*id);
                    false
                } else {
                    true
                }
            });
        }
        ControlMsg::Rename { from, to } => {
            // A cross-tab pane move: the tab is encoded in the session name, so
            // the move IS a rename (core rule #2). The manager does the work
            // (re-key + store move; claude respawns under the new name).
            let info = match manager.rename(&from, &to) {
                Ok(info) => info,
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                    return;
                }
            };
            // Drop this connection's subscriptions under the OLD name. The
            // forwarder thread bakes the session name into its `Data` frames, so
            // re-keying the entry alone would keep shipping bytes under the dead
            // name; the client re-attaches under the new name on the
            // SessionsChanged below (the same path it already takes for a claude
            // rename, whose PtySession is replaced outright).
            //
            // Known wart: another connection (e.g. a raw `amber attach`) still
            // attached to a renamed SHELL keeps receiving Data under the old
            // name and never sees an Exit. The app is the multiplexed connection
            // that matters here — accepted.
            subscriptions.retain(|(sess_name, sess, id, token)| {
                if *sess_name == from {
                    // Cancel first, as on replace/detach: the forwarder
                    // bakes the OLD name into its frames, and a queued
                    // chunk must not land under the dead name after the
                    // rename has been published.
                    token.cancel();
                    sess.unsubscribe(*id);
                    false
                } else {
                    true
                }
            });
            // The grouping signal (one-way flow): the old name goes, the new
            // arrives. `Created` doubles as the success ack — deliberately
            // reusing the existing variant rather than adding one, so the wire
            // surface (and the app's decoder) is unchanged.
            if pi_bridges.remove(&from) {
                watchers.broadcast_pi(&ControlMsg::PiBridgeStatus {
                    name: from.clone(), available: false,
                });
            }
            watchers.broadcast(&ControlMsg::SessionsChanged {
                added: vec![info],
                removed: vec![from.clone()],
            });
            manager.record_recovery_event(
                "info", "session.renamed", Some(&to),
                format!("renamed from {from}"), None,
            );
            let _ = write_frame(writer, &Frame::Control(ControlMsg::Created { name: to }));
        }
        ControlMsg::SetTitle { name, title } => {
            let info = match manager.set_title(&name, title.as_deref()) {
                Ok(info) => info,
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                    return;
                }
            };
            // The manager has persisted and returned authoritative metadata;
            // only now acknowledge the request. The direct ack is required by
            // newer clients to detect an older daemon that silently skipped
            // this additive request.
            let _ = write_frame(
                writer,
                &Frame::Control(ControlMsg::TitleSet {
                    name: name.clone(),
                    title: info.title.clone(),
                }),
            );
            // Title changes are metadata-only updates: keep the session name
            // stable and publish the complete authoritative SessionInfo through
            // the existing watcher delta. No optimistic client-side title state
            // or new wire event is needed.
            watchers.broadcast(&ControlMsg::SessionsChanged {
                added: vec![info],
                removed: vec![],
            });
        }
        ControlMsg::SetProtected { name, protected } => {
            let info = match manager.set_protected(&name, protected) {
                Ok(info) => info,
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                    return;
                }
            };
            // Metadata-only update like SetTitle: no new wire event, publish
            // the authoritative SessionInfo through the watcher delta.
            manager.record_recovery_event(
                "info",
                if protected { "session.protected" } else { "session.unprotected" },
                Some(&name),
                if protected {
                    "manually protected from automatic suspend"
                } else {
                    "automatic suspend protection cleared"
                },
                None,
            );
            watchers.broadcast(&ControlMsg::SessionsChanged {
                added: vec![info],
                removed: vec![],
            });
        }
        ControlMsg::SetPaneMemoryLimit { name, mb } => {
            let info = match manager.set_pane_memory_limit(&name, mb) {
                Ok(info) => info,
                Err(e) => {
                    let _ = write_frame(
                        writer,
                        &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                    );
                    return;
                }
            };
            manager.record_recovery_event(
                "info",
                "memory.limit_changed",
                Some(&name),
                format!(
                    "memory limit {} ({})",
                    crate::pane_limit::format_memory(info.memory_limit_kb),
                    if info.memory_limit_custom { "custom" } else { "default" }
                ),
                None,
            );
            watchers.broadcast(&ControlMsg::SessionsChanged {
                added: vec![info],
                removed: vec![],
            });
        }
        ControlMsg::ResolvePause { name, action, since } => {
            if let Err(e) = manager.resolve_pause(&name, action, since) {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error { msg: e.to_string() }),
                );
                return;
            }
            let kind = (action != PauseAction::Freeze).then_some(MemoryGuardKind::Resumed);
            crate::memory_guard::publish_pause_change(manager, watchers, &name, kind, None);
        }
        ControlMsg::ListClosed => {
            let reply = match manager.list_closed() {
                Ok(sessions) => ControlMsg::ClosedSessions { sessions },
                Err(error) => ControlMsg::Error { msg: error.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::ForgetClosed { id } => {
            let reply = match manager.forget_closed(&id).and_then(|()| manager.list_closed()) {
                Ok(sessions) => ControlMsg::ClosedSessions { sessions },
                Err(error) => ControlMsg::Error { msg: error.to_string() },
            };
            let _ = write_frame(writer, &Frame::Control(reply));
        }
        ControlMsg::ReopenClosed { id, name } => match manager.reopen_closed(&id, &name) {
            Ok(_) => {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Created { name: name.clone() }),
                );
                let info = manager.session_infos().ok().and_then(|infos| {
                    infos.into_iter().find(|info| info.name == name)
                });
                if let Some(info) = &info {
                    if info.title.is_some() {
                        let _ = write_frame(
                            writer,
                            &Frame::Control(ControlMsg::TitleSet {
                                name: name.clone(),
                                title: info.title.clone(),
                            }),
                        );
                    }
                }
                if let Some(info) = info {
                    watchers.broadcast(&ControlMsg::SessionsChanged {
                        added: vec![info],
                        removed: vec![],
                    });
                }
                let reply = match manager.list_closed() {
                    Ok(sessions) => ControlMsg::ClosedSessions { sessions },
                    Err(error) => ControlMsg::Error { msg: error.to_string() },
                };
                let _ = write_frame(writer, &Frame::Control(reply));
                manager.record_recovery_event(
                    "info",
                    "session.reopened",
                    Some(&name),
                    format!("reopened closed session {id} as {name}"),
                    None,
                );
            }
            Err(error) => {
                let _ = write_frame(
                    writer,
                    &Frame::Control(ControlMsg::Error { msg: error.to_string() }),
                );
            }
        },
        request @ (ControlMsg::GetUsage | ControlMsg::RefreshUsage) => {
            // Only wake the one background collector. Never put provider IO
            // on this multiplexed connection's read thread.
            if matches!(request, ControlMsg::RefreshUsage) { usage.request_refresh(); }
            let providers = usage.snapshot();
            let _ = write_frame(writer, &Frame::Control(ControlMsg::Usage { providers }));
        }
        // Hello and daemon->client-only variants (`Usage` included): no-op.
        // Well-formed but meaningless here; ignore rather than tear down the
        // connection.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::net::{UnixListener, UnixStream};

    struct WouldBlockThenWrite {
        remaining_blocks: usize,
        writes: usize,
    }

    impl Write for WouldBlockThenWrite {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if self.remaining_blocks > 0 {
                self.remaining_blocks -= 1;
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_accepts_local_transport_stream() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(dir.path()).unwrap());
        let daemon = Daemon::new(manager, Arc::new(crate::watchers::Watchers::new()));
        let (client, server) = crate::transport::test_pair().unwrap();
        drop(client);

        assert!(daemon.serve_one_for_test(server).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn capabilities_and_memory_details_are_solicited_replies() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(dir.path()).unwrap());
        let daemon = Daemon::new(manager, Arc::new(crate::watchers::Watchers::new()));
        let (mut client, server) = crate::transport::test_pair().unwrap();
        let server_thread = std::thread::spawn(move || daemon.serve_one_for_test(server));

        fn read_reply(
            client: &mut LocalStream,
            decoder: &mut Decoder,
            buf: &mut [u8; 8192],
        ) -> ControlMsg {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(Frame::Control(msg)) = decoder.next_frame().unwrap() {
                    return msg;
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!remaining.is_zero(), "timed out waiting for daemon reply");
                let n = client.read_with_timeout(buf, remaining).unwrap();
                assert!(n > 0, "daemon closed the connection");
                decoder.feed(&buf[..n]);
            }
        }
        let mut decoder = Decoder::new();
        let mut buf = [0u8; 8192];

        client
            .write_all(&proto::encode(&Frame::Control(ControlMsg::GetCapabilities)))
            .unwrap();
        match read_reply(&mut client, &mut decoder, &mut buf) {
            ControlMsg::Capabilities { features } => {
                assert!(
                    features.iter().any(|f| f == proto::FEATURE_CAPABILITIES),
                    "{features:?}"
                );
                assert!(
                    features.iter().any(|f| f == proto::FEATURE_MEMORY_DETAILS),
                    "{features:?}"
                );
            }
            other => panic!("expected Capabilities, got {other:?}"),
        }

        client
            .write_all(&proto::encode(&Frame::Control(
                ControlMsg::GetMemoryDetails,
            )))
            .unwrap();
        match read_reply(&mut client, &mut decoder, &mut buf) {
            ControlMsg::MemoryDetails { report } => {
                // Empty manager: unavailable source, nothing zero-filled.
                assert_eq!(report.source, proto::MEMORY_SOURCE_UNAVAILABLE);
                assert!(report.sessions.is_empty());
                assert_eq!(report.charged_kib, None);
            }
            other => panic!("expected MemoryDetails, got {other:?}"),
        }

        drop(client);
        assert!(server_thread.join().unwrap().is_ok());
    }

    #[test]
    fn write_bounded_retries_would_block_before_deadline() {
        let mut writer = WouldBlockThenWrite { remaining_blocks: 3, writes: 0 };

        write_bounded(&mut writer, b"frame", std::time::Duration::from_secs(1)).unwrap();

        assert_eq!(writer.writes, 4);
    }

    /// Regression (W2): a superseded attach's forwarder must never write its
    /// late replay or queued live chunks once its subscription has been
    /// invalidated (re-Attach replace, Detach/Pi switch, disconnect). The
    /// check is serialized with the write under the shared writer lock, so
    /// a forwarder that is WAITING for the lock when cancellation lands
    /// observes it and writes nothing — it cannot slip a stale frame
    /// between a replacement announcement and its replay.
    #[cfg(unix)]
    #[test]
    fn superseded_forwarder_writes_nothing_after_cancellation() {
        let (mut peer, server) = crate::transport::test_pair().unwrap();
        let (_reader, writer_half) = server.into_split().unwrap();
        let shared: SharedWriter = Arc::new(Mutex::new(writer_half));
        let frame = || Frame::Data { session: "s".into(), bytes: b"stale".to_vec() };
        let mut buf = [0u8; 4096];
        let nothing_arrives = |peer: &mut LocalStream, buf: &mut [u8; 4096]| {
            peer.read_with_timeout(buf, std::time::Duration::from_millis(250))
                .expect_err("a superseded forwarder must not write")
        };

        // 1) Cancelled before the write: skipped, and not one byte paid out.
        let stale = SubscriptionToken::new();
        stale.cancel();
        assert!(matches!(write_frame_if_current(&shared, &frame(), &stale), FrameWrite::Skipped));
        let err = nothing_arrives(&mut peer, &mut buf);
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");

        // 2) A DIFFERENT (replacement) subscription's token is unaffected:
        //    its frame still writes, in full and in order.
        let current = SubscriptionToken::new();
        assert!(matches!(
            write_frame_if_current(&shared, &frame(), &current),
            FrameWrite::Written
        ));
        let mut dec = Decoder::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(f) = dec.next_frame().unwrap() {
                assert_eq!(f, frame());
                break;
            }
            assert!(std::time::Instant::now() < deadline, "live frame never arrived");
            let n = peer
                .read_with_timeout(&mut buf, std::time::Duration::from_secs(2))
                .unwrap();
            assert!(n > 0, "connection closed");
            dec.feed(&buf[..n]);
        }

        // 3) Cancelled WHILE WAITING for the writer lock (the queued-chunk
        //    case: the old forwarder is behind another frame when the
        //    replacement lands): the lock holder here stands in for the
        //    in-flight frame, cancellation lands before the waiter can
        //    check, and the waiter then observes it under the lock and
        //    writes nothing. Deterministic in both schedulings — the
        //    waiter cannot write before the lock is released, and by then
        //    the token is already cancelled.
        let queued = SubscriptionToken::new();
        let lock = shared.lock().unwrap();
        let waiter = {
            let shared = Arc::clone(&shared);
            let queued = queued.clone();
            thread::spawn(move || {
                matches!(
                    write_frame_if_current(&shared, &frame(), &queued),
                    FrameWrite::Skipped
                )
            })
        };
        queued.cancel();
        drop(lock);
        assert!(waiter.join().unwrap(), "a waiter cancelled before its check must skip");
        let err = nothing_arrives(&mut peer, &mut buf);
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{err}");
    }

    #[test]
    fn backlog_suppressed_only_for_raw_client_on_claude_sessions() {
        assert!(suppress_backlog(true, Some(SessionKind::Claude)));
        // grok is an alt-screen TUI too — same rule, or a raw `amber attach`
        // repaints its history over a live full-screen UI.
        assert!(suppress_backlog(true, Some(SessionKind::Grok)));
        assert!(!suppress_backlog(false, Some(SessionKind::Grok)));
        assert!(suppress_backlog(true, Some(SessionKind::Codex)));
        assert!(!suppress_backlog(false, Some(SessionKind::Codex)));
        assert!(suppress_backlog(true, Some(SessionKind::OpenCode)));
        assert!(!suppress_backlog(false, Some(SessionKind::OpenCode)));
        assert!(suppress_backlog(true, Some(SessionKind::Hermes)));
        assert!(!suppress_backlog(false, Some(SessionKind::Hermes)));
        assert!(suppress_backlog(true, Some(SessionKind::Pi)));
        assert!(!suppress_backlog(false, Some(SessionKind::Pi)));
        assert!(suppress_backlog(true, Some(SessionKind::Muse)));
        assert!(!suppress_backlog(false, Some(SessionKind::Muse)));
        assert!(!suppress_backlog(true, Some(SessionKind::Shell)));
        assert!(!suppress_backlog(false, Some(SessionKind::Claude)));
        assert!(!suppress_backlog(false, Some(SessionKind::Shell)));
        assert!(!suppress_backlog(true, None));
    }

    #[test]
    fn search_gate_bounds_running_scans_and_total_pending() {
        let gate = Arc::new(SearchGate::new());
        let mut permits: Vec<SearchPermit> = (0..MAX_PENDING_SEARCHES)
            .map(|_| gate.try_admit().expect("within the pending bound"))
            .collect();
        assert!(gate.try_admit().is_none(), "one past the pending bound must be refused");
        assert!(SEARCH_BUSY_MSG.contains("busy"), "busy reply must say so: {SEARCH_BUSY_MSG}");

        let never_cancelled = || false;
        let first = gate.acquire_running(permits.pop().unwrap(), &never_cancelled).expect("first slot");
        let second = gate.acquire_running(permits.pop().unwrap(), &never_cancelled).expect("second slot");

        // A third scan must wait until a running scan releases its slot.
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter_gate = Arc::clone(&gate);
        let third = permits.pop().unwrap();
        let waiter = thread::spawn(move || {
            let acquired = waiter_gate.acquire_running(third, &never_cancelled);
            tx.send(acquired.is_some()).unwrap();
            acquired
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(150)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "third scan must not run while both slots are taken",
        );
        drop(first);
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)), Ok(true));
        let third = waiter.join().unwrap().expect("third scan took the freed slot");
        drop(second);
        drop(third);
        permits.clear();
        assert!(gate.try_admit().is_some(), "released slots must be reusable");
    }

    #[test]
    fn search_gate_waiter_abandons_promptly_when_superseded() {
        let gate = Arc::new(SearchGate::new());
        let never_cancelled = || false;
        let _running: Vec<SearchPermit> = (0..MAX_CONCURRENT_SEARCHES)
            .map(|_| gate.acquire_running(gate.try_admit().unwrap(), &never_cancelled).unwrap())
            .collect();

        let superseded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter_gate = Arc::clone(&gate);
        let flag = Arc::clone(&superseded);
        let waiter = thread::spawn(move || {
            let cancelled = move || flag.load(std::sync::atomic::Ordering::SeqCst);
            let acquired = waiter_gate.acquire_running(
                waiter_gate.try_admit().expect("waiter admitted"),
                &cancelled,
            );
            tx.send(acquired.is_some()).unwrap();
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(150)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "waiter stays queued while both scan slots are busy",
        );
        superseded.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(false),
            "superseded waiter must abandon instead of taking a slot",
        );
        waiter.join().unwrap();
        // The abandoned waiter freed its pending slot: admission succeeds again
        // up to the bound while the two running permits are still held.
        let mut extra = Vec::new();
        while let Some(permit) = gate.try_admit() {
            extra.push(permit);
        }
        assert_eq!(extra.len(), MAX_PENDING_SEARCHES - MAX_CONCURRENT_SEARCHES);
    }

    #[test]
    fn search_gate_already_cancelled_never_takes_a_slot() {
        let gate = Arc::new(SearchGate::new());
        let permit = gate.try_admit().unwrap();
        assert!(gate.acquire_running(permit, &|| true).is_none());
        let state = gate.state.lock().unwrap();
        assert_eq!(state.running, 0);
        assert_eq!(state.admitted, 0, "cancelled permit must free its pending slot");
    }

    #[test]
    fn pi_command_and_event_validation_enforces_bridge_bounds() {
        assert!(validate_pi_command(&PiCommand::Snapshot).is_ok());
        assert!(validate_pi_command(&PiCommand::Prompt {
            message: "hello".into(),
            delivery: amber_core::proto::PiDelivery::Now,
        }).is_ok());
        assert!(validate_pi_command(&PiCommand::Prompt {
            message: "  ".into(),
            delivery: amber_core::proto::PiDelivery::Now,
        }).is_err());
        assert!(validate_pi_command(&PiCommand::Prompt {
            message: "x".repeat(proto::PI_PROMPT_MAX_BYTES + 1),
            delivery: amber_core::proto::PiDelivery::Now,
        }).is_err());
        assert!(validate_pi_command(&PiCommand::SetThinkingLevel { level: "extreme".into() }).is_err());
        assert!(validate_pi_event(&serde_json::json!({"kind":"snapshot"})).is_ok());
        assert!(validate_pi_event(&serde_json::json!({"payload":true})).is_err());
        assert!(validate_pi_event(&serde_json::json!({
            "kind":"message_end", "text":"x".repeat(PI_EVENT_MAX_BYTES)
        })).is_err());
    }

    #[test]
    fn parse_kind_accepts_hermes_as_an_agent() {
        let kind = parse_kind("hermes").expect("hermes must be a create kind");
        assert!(kind.is_agent());
        assert_eq!(kind.as_str(), "hermes");
    }

    #[test]
    fn parse_kind_accepts_muse_as_an_agent() {
        let kind = parse_kind("muse").expect("muse must be a create kind");
        assert!(kind.is_agent());
        assert_eq!(kind.as_str(), "muse");
    }

    #[cfg(unix)]
    #[test]
    fn write_bounded_gives_up_after_one_timeout_on_a_non_reading_peer() {
        // The bound must be ONE timeout even for a buffer far larger than the
        // socket can take: a timed-out unix write returns a short count rather
        // than an error, so a naive retry loop (`write_all`) would stack
        // timeouts. Peer is never read from.
        let (_peer, mut server) = UnixStream::pair().unwrap();
        let timeout = std::time::Duration::from_millis(200);
        server.set_write_timeout(Some(timeout)).unwrap();
        let big = vec![0u8; 8 << 20];
        let t0 = std::time::Instant::now();
        let err = write_bounded(&mut server, &big, timeout).expect_err("wedged peer accepted 8 MiB");
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "unexpected error: {err}"
        );
        // Generously above one timeout, far below the several it would take if
        // the retry loop restarted the clock.
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t0.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_socket_binds_fresh_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.sock");
        assert!(prepare_socket(&path).is_ok());
        assert!(path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_socket_refuses_to_steal_a_live_socket() {
        // A second daemon instance must fail loudly, not silently unbind the
        // first one's socket (killing every client's connection path).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.sock");
        let _live = UnixListener::bind(&path).unwrap();
        let err = match prepare_socket(&path) {
            Ok(_) => panic!("stole a live socket"),
            Err(error) => error,
        };
        assert!(err.to_string().contains("already listening"), "{err}");
        assert!(path.exists(), "live socket file must be left alone");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_socket_replaces_stale_socket_file() {
        // A crashed daemon leaves a socket file behind with nobody accepting:
        // connect() cannot succeed, so prepare_socket removes it and rebinds.
        // We simulate the leftover with a plain file rather than drop()ing a
        // live listener in-process — the latter races the kernel's socket
        // teardown and can make connect() transiently succeed (false "already
        // listening"). A crashed daemon's fds are fully closed before restart,
        // so this deterministic form matches production.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale.sock");
        std::fs::write(&path, b"").unwrap();
        assert!(path.exists(), "precondition: stale file present");
        assert!(prepare_socket(&path).is_ok());
        assert!(path.exists(), "rebound socket present");
    }
}
