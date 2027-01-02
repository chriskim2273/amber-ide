//! One owned pty + child process, with a reader/batcher thread pair that
//! coalesces output into ~16 ms frames (spec §9) — except that the first
//! small frame after an idle gap flushes within ~2 ms so interactive echo
//! is not held for the whole bulk window — and fans each frame into a
//! capped scrollback [`Ring`] and to any live subscribers.

use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use crate::input_queue::{InputQueue, TicketOutcome};
use crate::pane_jobs::JobTree;
use amber_core::modes::TerminalModes;
use amber_core::proto::{JobInfo, PauseInfo};
use amber_core::ring::{HistoryStamp, Ring};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};

/// Bounded per-subscriber output queue depth (in frames). Memory per
/// subscriber stays flat at `depth * BATCH_MAX_BYTES` = 2 MiB (spec §9, e.g.
/// `cat` of a huge file) — the same budget as the pre-batching
/// 256-chunks-of-8-KiB queue.
pub(crate) const SUBSCRIBER_QUEUE_DEPTH: usize = 8;

/// Output batching window (spec §9): pty reads landing within this span are
/// coalesced into one frame before fan-out — matches the app's render
/// cadence; never one frame per read. Worst-case added latency per byte.
const BATCH_WINDOW: std::time::Duration = std::time::Duration::from_millis(16);

/// Idle gap before a frame's first byte at/above which the frame takes the
/// quiet window instead of [`BATCH_WINDOW`]. Purely timing-based: the
/// batcher never inspects terminal content to classify output.
const IDLE_FLUSH_THRESHOLD_MS: u64 = 16;

/// Window for the first small frame after an idle gap (interactive echo):
/// long enough to coalesce fragments of one keystroke/escape sequence that
/// arrive as separate pty reads microseconds apart, short enough that a
/// quiet keypress is not held for the 16 ms bulk window.
const QUIET_BATCH_WINDOW: std::time::Duration = std::time::Duration::from_millis(2);

/// A quiet-window batch that grows past one raw read (8 KiB) inside its
/// window is a burst, not echo: its deadline extends to the full bulk
/// window so floods keep their coalescing efficiency.
const QUIET_FLUSH_MAX_BYTES: usize = 8 * 1024;

/// Batching window for a frame whose first byte arrived `idle_before_ms`
/// after the previous frame was flushed. Deterministic in its argument so
/// the policy is testable without a clock.
fn batch_window_for_idle(idle_before_ms: u64) -> std::time::Duration {
    if idle_before_ms >= IDLE_FLUSH_THRESHOLD_MS {
        QUIET_BATCH_WINDOW
    } else {
        BATCH_WINDOW
    }
}

/// Whether a batch opened with the quiet window has grown into a burst and
/// should extend to the bulk window deadline.
fn quiet_batch_wants_bulk_window(is_quiet: bool, batch_len: usize) -> bool {
    is_quiet && batch_len > QUIET_FLUSH_MAX_BYTES
}

/// A batch is flushed early once it reaches this size, so a torrent can't
/// grow an unbounded frame inside the window.
const BATCH_MAX_BYTES: usize = 256 * 1024;

/// Depth of the bounded raw-read -> batcher channel (in reads of <= 8 KiB).
/// Bounded so that when the batcher is blocked on saturated subscribers the
/// raw reader also blocks after ~256 KiB, the pty fills, and the child
/// throttles — the flat-memory backpressure invariant survives batching.
const READER_CHANNEL_DEPTH: usize = 32;

/// Retry cadence while at least one subscriber's queue is full.
const STALL_POLL: std::time::Duration = std::time::Duration::from_millis(2);

/// Give an ordinary PTY reader a brief chance to deliver its final buffered
/// output after the child exits. A ConPTY reader that remains open still gets
/// waiter-authoritative teardown after this bounded grace.
const EXIT_OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(100);

/// Minimum gap between activity notifications for one session (ms). A chatty
/// pty (e.g. `cat` of a huge file) must not flood watchers — at most one
/// `Activity` per session per this window (spec: background-activity dots).
const ACTIVITY_MIN_INTERVAL_MS: u64 = 500;

/// Fires (off the fan-out thread's rate-limit gate) when a session produces
/// output; the daemon wires this to `watchers.broadcast(Activity)`. Must be
/// non-blocking — it rides the existing bounded, non-blocking watcher queue.
pub type ActivityHook = Box<dyn Fn() + Send + Sync>;

/// Monotonic milliseconds since an arbitrary process-wide start. Cheap
/// (`Instant::now`), never goes backwards — the activity rate-limit clock.
pub(crate) fn monotonic_ms() -> u64 {
    use std::time::Instant;
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuspendOrigin {
    None = 0,
    Manual = 1,
    Pressure = 2,
}

impl SuspendOrigin {
    /// Source-compatible name for older in-tree callers. The runtime has one
    /// generalized automatic origin; memory and host PSI share `Pressure`.
    #[allow(non_upper_case_globals)]
    pub const Memory: Self = Self::Pressure;
}

struct Pause {
    info: PauseInfo,
    job: Option<JobTree>,
}

/// Rounds of [`STALL_POLL`] a full subscriber is tolerated for WHILE other
/// subscribers are making progress (~300 ms). Spec §9 isolation: when every
/// subscriber is saturated the reader blocks (true backpressure — the child
/// throttles, memory stays flat); but a lone laggard holding back healthy
/// subscribers is disconnected after this bound instead of freezing the
/// session. A disconnected laggard's byte stream simply ends — bytes are
/// never skipped for a live subscriber.
const STALL_ROUND_LIMIT: u32 = 150;

/// Live subscribers: `(id, bounded sender)`. The id lets the reader prune a
/// specific dead subscriber after a snapshot-then-send.
type Subscribers = Vec<(u64, SyncSender<Vec<u8>>)>;

/// The result of [`PtySession::subscribe_from`]: the subscriber id, whether
/// the backlog is the FULL scrollback (client must reset first) or only the
/// delta past the caller's watermark, those bytes, the watermark to present
/// on the next attach once they are consumed, and the live receiver.
///
/// `full: true` additionally carries `preamble`: the bytes that put a COLD
/// terminal into the live application's current private modes before the
/// backlog is replayed (see [`amber_core::modes`]). It is empty for a delta
/// (a surviving terminal already holds the state, and re-asserting the alt
/// screen would clear the pane) and for any session whose application is not
/// on the alt screen.
pub struct Subscription {
    pub id: u64,
    pub full: bool,
    pub backlog: Vec<u8>,
    pub preamble: Vec<u8>,
    pub end_offset: u64,
    pub rx: Receiver<Vec<u8>>,
}

/// A live session: owns the pty master, the child's writer, the scrollback
/// ring, and the subscriber list. Reader and waiter run on dedicated threads
/// (portable-pty's reader is a blocking `std::io::Read`).
pub struct PtySession {
    master: Mutex<Box<dyn MasterPty + Send>>,
    /// Bounded FIFO owning the pty writer (P1 input isolation). The
    /// writer lives in the queue's demand-driven worker, so a blocking
    /// write stalls only that worker — admission never blocks and the
    /// queue, being per-incarnation, can never deliver to a replacement
    /// child. See `input_queue`.
    input_queue: Arc<InputQueue>,
    ring: Arc<Mutex<Ring>>,
    /// The application's live private-mode state (alt screen, mouse reporting,
    /// bracketed paste, cursor visibility), fed the SAME bytes as `ring` in the
    /// same critical section. The ring is capped, so the enable sequences of a
    /// long-running full-screen TUI are eventually evicted from it; this state
    /// is O(1) and never evicts, which is what lets a cold client be put back
    /// into the modes the application is actually in.
    modes: Arc<Mutex<TerminalModes>>,
    subs: Arc<Mutex<Subscribers>>,
    /// Set by the batcher thread (under the `subs` lock) once the pty hits
    /// EOF and the final frame is flushed. After that nobody will ever clear
    /// a newly-registered sender, so `subscribe` must hand out an
    /// already-closed channel instead.
    reader_done: Arc<std::sync::atomic::AtomicBool>,
    /// Set by the waiter after reader EOF or the bounded non-EOF grace has
    /// closed subscriptions. `wait_exit` waits for this before returning.
    exit_teardown_done: Arc<AtomicBool>,
    next_sub_id: AtomicU64,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    exit: Arc<Mutex<Option<i32>>>,
    exit_error: Arc<Mutex<Option<String>>>,
    /// The child's OS process id, captured at spawn (for reading its live cwd
    /// via `procinfo::cwd_of` so `cd` inside a shell survives restart).
    pid: Option<u32>,
    /// Claude supervision phase reported by this session's `amber run`
    /// supervisor (`ReportRunState`). The manager uses it to reject unsafe
    /// suspend requests; it does not drive the supervisor loop itself.
    /// Mutex-guarded so `PtySession` stays `Send + Sync`.
    run_state: Mutex<Option<String>>,
    /// Highest acknowledged versioned `ReportRunState` sequence for this
    /// supervisor. Zero is the legacy, unversioned mode.
    run_state_seq: AtomicU64,
    suspend_origin: AtomicU8,
    /// Set exactly while the pane's processes are paused for lack of memory.
    paused: Mutex<Option<Pause>>,
    /// The user wants a paused pane to go on; the guard hasn't seen it yet.
    continued: AtomicBool,
    last_user_ms: AtomicU64,
    memory_suspend_started_ms: AtomicU64,
    /// A renamed, initially parked supervisor has not reported that its signal
    /// handlers are installed yet. Resume requests wait here rather than
    /// risking SIGUSR2's default action during exec startup.
    initial_suspend_ready: AtomicBool,
    pending_resume: AtomicBool,
    suspend_transition: Arc<Mutex<()>>,
    /// Optional output-activity notifier + its rate-limit clock, shared with
    /// the batcher thread. The batcher does a cheap atomic check on every
    /// frame and only locks/fires the hook once per `ACTIVITY_MIN_INTERVAL_MS`
    /// — so this never adds blocking work to the fan-out path.
    activity: Arc<ActivityState>,
}

/// Output truth plus a separate rate-limit clock for UI notifications. Output
/// activity itself must never be rate-limited: the memory guardian relies on
/// the exact last-output time for its final suspend check.
struct ActivityState {
    last_output_ms: AtomicU64,
    last_hook_ms: AtomicU64,
    hook: Mutex<Option<ActivityHook>>,
}

/// Fan one chunk out to every subscriber, returning the ids to prune.
///
/// Every live subscriber receives every chunk in order (no skips, no
/// corruption). A subscriber whose queue stays full is handled per spec §9:
/// - all subscribers saturated -> retry forever (backpressure: the reader
///   stops draining the pty, the child blocks, memory stays flat);
/// - some subscribers progressing -> the full one is a laggard; after
///   [`STALL_ROUND_LIMIT`] rounds it is disconnected so it cannot freeze the
///   healthy ones.
fn deliver_chunk(chunk: Vec<u8>, senders: Subscribers) -> Vec<u64> {
    use std::sync::mpsc::TrySendError;

    let mut dead: Vec<u64> = Vec::new();
    // Sole consumer (the common single-viewer case): move the batch buffer
    // into its channel instead of copying the whole frame. With several
    // subscribers each still gets its own copy, retained against its own
    // bounded queue exactly as before.
    let mut senders = senders;
    let mut pending: Vec<(u64, SyncSender<Vec<u8>>, Vec<u8>)> = if senders.len() == 1 {
        let (id, tx) = senders.pop().unwrap();
        vec![(id, tx, chunk)]
    } else {
        senders
            .into_iter()
            .map(|(id, tx)| (id, tx, chunk.clone()))
            .collect()
    };
    let mut delivered_any = false;
    let mut stall_rounds = 0u32;

    loop {
        pending = pending
            .into_iter()
            .filter_map(|(id, tx, payload)| match tx.try_send(payload) {
                Ok(()) => {
                    delivered_any = true;
                    None
                }
                Err(TrySendError::Full(payload)) => Some((id, tx, payload)),
                Err(TrySendError::Disconnected(_)) => {
                    dead.push(id);
                    None
                }
            })
            .collect();
        if pending.is_empty() {
            break;
        }
        if delivered_any {
            stall_rounds += 1;
            if stall_rounds >= STALL_ROUND_LIMIT {
                dead.extend(pending.iter().map(|(id, _, _)| *id));
                break;
            }
        }
        thread::sleep(STALL_POLL);
    }
    dead
}

/// The supported agent that a process name stands for. Muse execs a versioned
/// `muse-bin-*` binary, so no fixed list can name it.
fn agent_named(comm: &str) -> Option<&'static str> {
    const AGENTS: [&str; 6] = ["claude", "pi", "codex", "opencode", "hermes", "grok"];
    if crate::muse::is_muse_process(comm) {
        return Some("muse");
    }
    AGENTS.into_iter().find(|agent| *agent == comm)
}

/// Whether the agent above `pid`, a hook it runs, was started by another agent
/// of the same pane. Such an agent inherits `AMBER_SESSION`, but the pane must
/// keep resuming the outer one.
///
/// The pane ends at the first `amber` process. An agent directly below one of
/// the same kind counts as its launcher's program: refusing a real agent would
/// lose its conversation.
pub fn started_by_another_agent(table: &[crate::procinfo::ProcEntry], pid: u32) -> bool {
    let index = crate::procinfo::ProcessIndex::new(table);
    let mut agents = 0;
    let mut below = None;
    for entry in index.ancestors_of(pid).into_iter().filter_map(|pid| index.get(pid)) {
        if matches!(entry.comm.as_str(), "amber" | "amberd") {
            break;
        }
        let agent = agent_named(&entry.comm);
        if agent.is_some() && agent != below {
            agents += 1;
        }
        below = agent;
    }
    agents > 1
}

impl PtySession {
    /// Spawn `cmd` in a fresh pty of `rows`x`cols`, retaining at most `cap`
    /// bytes of scrollback.
    pub fn spawn(cmd: CommandBuilder, rows: u16, cols: u16, cap: usize) -> anyhow::Result<Self> {
        Self::spawn_with_reader_eof(cmd, rows, cols, cap, true)
    }

    /// Test fixture for the ConPTY lifecycle: Windows may retain an output
    /// reader after its child has exited, so EOF cannot be the authority that
    /// releases subscribers. The reader stays alive after EOF while the
    /// waiter remains responsible for closing every subscription.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn session_with_non_eof_reader_for_test(cmd: CommandBuilder) -> Self {
        Self::spawn_with_reader_eof(cmd, 24, 80, 4096, false)
            .expect("test pty session must spawn")
    }

    fn spawn_with_reader_eof(
        cmd: CommandBuilder,
        rows: u16,
        cols: u16,
        cap: usize,
        reader_eof_ends_stream: bool,
    ) -> anyhow::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut child = pair.slave.spawn_command(cmd)?;
        // Drop the local slave so the reader sees EOF once the child exits.
        drop(pair.slave);

        let killer = child.clone_killer();
        let pid = child.process_id();
        // If pty plumbing fails after the spawn, don't leak the child.
        let mut reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(e) => {
                let _ = child.kill();
                return Err(e);
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(e) => {
                let _ = child.kill();
                return Err(e);
            }
        };

        let ring = Arc::new(Mutex::new(Ring::new(cap)));
        let modes = Arc::new(Mutex::new(TerminalModes::new()));
        let subs: Arc<Mutex<Subscribers>> = Arc::new(Mutex::new(Vec::new()));
        let reader_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_teardown_done = Arc::new(AtomicBool::new(false));
        let activity = Arc::new(ActivityState {
            last_output_ms: AtomicU64::new(0),
            last_hook_ms: AtomicU64::new(0),
            hook: Mutex::new(None),
        });
        let suspend_transition = Arc::new(Mutex::new(()));

        // Output path, two threads (spec §9 batching):
        //
        //   raw reader --bounded chan--> batcher --> ring + fan-out
        //
        // The raw reader must block in `read()` (portable-pty gives a
        // blocking `std::io::Read` with no portable timed wait), so the ~16 ms
        // coalescing window lives on a second, batcher thread that waits on
        // the channel with `recv_timeout`. The channel is BOUNDED: when the
        // batcher is wedged on saturated subscribers the raw reader blocks
        // too, the pty fills, and the child throttles — batching cannot
        // create unbounded buffering.
        let (chunk_tx, chunk_rx) = sync_channel::<Vec<u8>>(READER_CHANNEL_DEPTH);

        // Raw reader thread: blocking pty reads -> channel. Dropping the
        // sender on EOF/read-error is the batcher's end-of-stream signal.
        let reader_activity = Arc::clone(&activity);
        let reader_suspend_transition = Arc::clone(&suspend_transition);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) if reader_eof_ends_stream => break,
                    Ok(0) | Err(_) => {
                        // Keep this test reader open to simulate a ConPTY
                        // output pipe retained past the child exit.
                        loop {
                            thread::sleep(Duration::from_secs(60));
                        }
                    }
                    Ok(n) => {
                        // Publish output truth at the earliest userspace
                        // boundary, before the bounded batch channel or a
                        // saturated subscriber can block this byte stream.
                        // The guardian takes the same guard around its final
                        // eligibility check + suspend claim, so either this
                        // activity wins first or suspension already committed.
                        let output_ms = monotonic_ms().max(1);
                        {
                            let _transition = reader_suspend_transition.lock().unwrap();
                            reader_activity.last_output_ms.store(output_ms, Ordering::SeqCst);
                        }
                        if chunk_tx.send(buf[..n].to_vec()).is_err() {
                            break; // batcher gone (unreachable in practice)
                        }
                    }
                }
            }
        });

        // Batcher thread: coalesce reads into ~BATCH_WINDOW frames, append
        // each frame to the ring, fan out to live subscribers. Senders are
        // snapshotted (subs lock released) BEFORE the blocking delivery, so a
        // backpressured send never wedges subscribe(); dead subscribers
        // (receiver dropped) are pruned afterward.
        {
            let ring = Arc::clone(&ring);
            let modes = Arc::clone(&modes);
            let subs = Arc::clone(&subs);
            let reader_done = Arc::clone(&reader_done);
            let activity = Arc::clone(&activity);
            thread::spawn(move || {
                use std::sync::mpsc::RecvTimeoutError;
                use std::time::Instant;

                // Flush time of the previous frame (thread-start until the
                // first): the gap to the next frame's first byte decides
                // quiet (interactive echo) vs bulk window below.
                let mut last_flush_ms = monotonic_ms();
                'stream: loop {
                    // Idle: block until the first bytes of a new frame.
                    let mut batch = match chunk_rx.recv() {
                        Ok(chunk) => chunk,
                        Err(_) => break 'stream, // EOF, nothing pending
                    };
                    // First bytes open a coalescing window; the frame closes
                    // when the window elapses, the size cap is hit, or the
                    // stream ends (EOF must flush the tail). After an idle
                    // gap the window is the short quiet one, so a lone
                    // keystroke's echo is not held for the bulk window —
                    // unless the batch grows past one raw read inside the
                    // window, in which case it extends to the bulk deadline
                    // and floods keep coalescing as before. Bytes already
                    // queued behind a still-busy batcher see a ~0 idle gap
                    // and always take the bulk window.
                    let batch_start = Instant::now();
                    let idle_before_ms = monotonic_ms().saturating_sub(last_flush_ms);
                    let is_quiet = idle_before_ms >= IDLE_FLUSH_THRESHOLD_MS;
                    let mut deadline = batch_start + batch_window_for_idle(idle_before_ms);
                    let bulk_deadline = batch_start + BATCH_WINDOW;
                    let mut eof = false;
                    while batch.len() < BATCH_MAX_BYTES {
                        if quiet_batch_wants_bulk_window(is_quiet, batch.len())
                            && deadline < bulk_deadline
                        {
                            deadline = bulk_deadline;
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match chunk_rx.recv_timeout(deadline - now) {
                            Ok(chunk) => batch.extend_from_slice(&chunk),
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => {
                                eof = true;
                                break;
                            }
                        }
                    }
                    // Push to the ring and snapshot the subscriber list while
                    // STILL holding the ring lock — subscribe() takes
                    // ring-then-subs in the same order, so a subscriber can
                    // never slip in between the push and the snapshot (which
                    // would hand it this frame both in its backlog and via
                    // its channel).
                    let senders: Subscribers = {
                        let mut ring_guard = ring.lock().unwrap();
                        ring_guard.push(&batch);
                        // Mode state rides the SAME critical section as the
                        // ring push (ring -> modes, the order `subscribe_from`
                        // takes too), so a subscriber can never observe bytes
                        // in the ring whose mode effects are not yet in the
                        // tracker — which would hand a cold client a stale
                        // preamble for the window it is about to replay.
                        modes.lock().unwrap().feed(&batch);
                        subs.lock().unwrap().clone()
                    };
                    let dead = deliver_chunk(batch, senders);
                    last_flush_ms = monotonic_ms();
                    if !dead.is_empty() {
                        subs.lock().unwrap().retain(|(id, _)| !dead.contains(id));
                    }
                    // Output activity notification, rate-limited to one per
                    // ACTIVITY_MIN_INTERVAL_MS. Cheap atomic gate on every frame;
                    // the hook (a non-blocking watcher broadcast) fires at most
                    // ~2/sec, so the fan-out thread is never blocked here.
                    let now = monotonic_ms();
                    let last = activity.last_hook_ms.load(Ordering::Relaxed);
                    // `last == 0` is the "never fired" sentinel: the first output
                    // frame *after the hook is installed* notifies immediately
                    // (monotonic_ms starts near 0, so a plain `now - last >=
                    // interval` would suppress it for the first 500 ms). The hook
                    // is installed after spawn, so a frame that lands before then
                    // still arms the sentinel here with `hook == None` — that one
                    // frame goes unnotified and its activity folds into the next
                    // 500 ms window (harmless). Store `now.max(1)` so a real fire
                    // never re-arms the sentinel.
                    if last == 0 || now.saturating_sub(last) >= ACTIVITY_MIN_INTERVAL_MS {
                        activity.last_hook_ms.store(now.max(1), Ordering::Relaxed);
                        if let Some(hook) = activity.hook.lock().unwrap().as_ref() {
                            hook();
                        }
                    }
                    if eof {
                        break 'stream;
                    }
                }
                // Pty EOF/read error: the child is gone and the tail frame
                // (if any) was delivered above. Drop every subscriber's
                // sender so their channels close — attached clients must
                // observe the pane ending, not silence. The done-flag is set
                // under the same lock `subscribe` takes, so a late subscriber
                // can never register a sender that nobody will clear.
                let mut subs = subs.lock().unwrap();
                reader_done.store(true, Ordering::SeqCst);
                subs.clear();
            });
        }

        // The input queue owns the writer from here on; the synchronous
        // `write` path used to lock it inline (blocking under every
        // caller-held lock). See `input_queue`.
        let input_queue = InputQueue::new(writer);

        // Waiter thread: terminal child status is authoritative. In
        // particular, ConPTY can retain its output reader after the child has
        // exited, so waiting for reader EOF would leave clients subscribed to
        // a pane that can no longer produce output.
        let exit = Arc::new(Mutex::new(None));
        let exit_error = Arc::new(Mutex::new(None));
        {
            let exit = Arc::clone(&exit);
            let exit_error = Arc::clone(&exit_error);
            let subs = Arc::clone(&subs);
            let reader_done = Arc::clone(&reader_done);
            let exit_teardown_done = Arc::clone(&exit_teardown_done);
            let input_queue = Arc::clone(&input_queue);
            thread::spawn(move || {
                let result = child.wait().map(|status| status.exit_code() as i32);
                // Publish terminal status promptly for reaping, but let a
                // normal PTY's reader deliver bytes already buffered by the
                // kernel. ConPTY can hold that reader open forever; its
                // bounded fallback is still this waiter, not EOF.
                match result {
                    Ok(code) => *exit.lock().unwrap() = Some(code),
                    Err(error) => *exit_error.lock().unwrap() = Some(error.to_string()),
                }
                // The incarnation is over: cancel queued input instead of
                // letting it linger against a dead pty (or, worse, appear
                // deliverable). Report the cancelled amount — never drop
                // accepted bytes silently.
                let (cancelled_frames, cancelled_bytes) = input_queue.close();
                if cancelled_bytes > 0 {
                    eprintln!(
                        "amber: child exited with {cancelled_bytes} queued input bytes cancelled ({cancelled_frames} frames)"
                    );
                }
                if !reader_done.load(Ordering::SeqCst) {
                    thread::sleep(EXIT_OUTPUT_DRAIN_GRACE);
                    let mut subs = subs.lock().unwrap();
                    reader_done.store(true, Ordering::SeqCst);
                    subs.clear();
                }
                exit_teardown_done.store(true, Ordering::SeqCst);
            });
        }

        Ok(PtySession {
            master: Mutex::new(pair.master),
            input_queue,
            ring,
            modes,
            subs,
            reader_done,
            exit_teardown_done,
            next_sub_id: AtomicU64::new(0),
            killer: Mutex::new(killer),
            exit,
            exit_error,
            pid,
            run_state: Mutex::new(None),
            run_state_seq: AtomicU64::new(0),
            suspend_origin: AtomicU8::new(SuspendOrigin::None as u8),
            paused: Mutex::new(None),
            continued: AtomicBool::new(false),
            last_user_ms: AtomicU64::new(monotonic_ms().max(1)),
            memory_suspend_started_ms: AtomicU64::new(0),
            initial_suspend_ready: AtomicBool::new(true),
            pending_resume: AtomicBool::new(false),
            suspend_transition,
            activity,
        })
    }

    /// Install the output-activity notifier (see [`ActivityHook`]). Set once by
    /// the manager after spawn/restore; the batcher fires it, rate-limited.
    pub fn set_activity_hook(&self, hook: ActivityHook) {
        *self.activity.hook.lock().unwrap() = Some(hook);
    }

    /// The last-reported claude supervision phase, if any.
    pub fn run_state(&self) -> Option<String> {
        self.run_state.lock().unwrap().clone()
    }

    /// Record the claude supervision phase (from `ReportRunState`, or reset to
    /// `Some("claude")` on restore).
    pub fn set_run_state(&self, state: Option<String>) {
        *self.run_state.lock().unwrap() = state;
    }

    pub(crate) fn run_state_seq(&self) -> u64 {
        self.run_state_seq.load(Ordering::SeqCst)
    }

    pub(crate) fn set_run_state_seq(&self, seq: u64) {
        self.run_state_seq.store(seq, Ordering::SeqCst);
    }

    pub fn pause_info(&self) -> Option<PauseInfo> {
        self.paused.lock().unwrap().as_ref().map(|pause| pause.info.clone())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.lock().unwrap().is_some()
    }

    /// Pause the pane. `freeze` runs under the lock that guards the state, so
    /// that a pane is never stopped without saying so.
    pub fn pause_with(
        &self,
        info: PauseInfo,
        freeze: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let mut paused = self.paused.lock().unwrap();
        freeze()?;
        *paused = Some(Pause { info, job: None });
        Ok(())
    }

    /// Let a paused pane go on. `Ok(false)`, without calling `thaw`, when it
    /// isn't paused: whoever comes first does it, and only once.
    pub fn resume_with(
        &self,
        thaw: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let mut paused = self.paused.lock().unwrap();
        if paused.is_none() {
            return Ok(false);
        }
        thaw()?;
        *paused = None;
        Ok(true)
    }

    /// The job to offer to stop. Ignored once the pane goes on.
    pub fn set_pause_job(&self, job: JobTree) {
        if let Some(pause) = self.paused.lock().unwrap().as_mut() {
            pause.info.biggest =
                Some(JobInfo { label: job.label.clone(), rss_kb: job.rss_kb, certain: true });
            pause.job = Some(job);
        }
    }

    /// The pause and the job that can be stopped to end it, read together.
    pub fn pause_choice(&self) -> Option<(PauseInfo, Option<JobTree>)> {
        let paused = self.paused.lock().unwrap();
        paused.as_ref().map(|pause| (pause.info.clone(), pause.job.clone()))
    }

    pub fn set_continued(&self) {
        self.continued.store(true, Ordering::SeqCst);
    }

    pub fn take_continued(&self) -> bool {
        self.continued.swap(false, Ordering::SeqCst)
    }

    pub fn suspend_origin(&self) -> SuspendOrigin {
        match self.suspend_origin.load(Ordering::SeqCst) {
            1 => SuspendOrigin::Manual,
            2 => SuspendOrigin::Pressure,
            _ => SuspendOrigin::None,
        }
    }

    pub fn claim_suspend(
        &self,
        origin: SuspendOrigin,
    ) -> Result<SuspendOrigin, SuspendOrigin> {
        loop {
            let previous = self.suspend_origin();
            let allowed = match origin {
                SuspendOrigin::Pressure => previous == SuspendOrigin::None,
                SuspendOrigin::Manual => previous != SuspendOrigin::Manual,
                SuspendOrigin::None => false,
            };
            if !allowed {
                return Err(previous);
            }
            if self
                .suspend_origin
                .compare_exchange(
                    previous as u8,
                    origin as u8,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                return Ok(previous);
            }
        }
    }

    pub fn restore_suspend_origin(&self, expected: SuspendOrigin, previous: SuspendOrigin) {
        let _ = self.suspend_origin.compare_exchange(
            expected as u8,
            previous as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    pub fn clear_suspend_origin(&self) -> SuspendOrigin {
        match self.suspend_origin.swap(SuspendOrigin::None as u8, Ordering::SeqCst) {
            1 => SuspendOrigin::Manual,
            2 => SuspendOrigin::Pressure,
            _ => SuspendOrigin::None,
        }
    }

    pub fn mark_user_activity(&self) {
        self.last_user_ms.store(monotonic_ms().max(1), Ordering::Relaxed);
    }

    /// The most recent direct user focus or input. Unlike [`last_used_ms`],
    /// this deliberately excludes PTY output so host-pressure policy can park
    /// a noisy background agent without weakening memory-budget safety.
    pub fn last_user_ms(&self) -> u64 {
        self.last_user_ms.load(Ordering::Relaxed)
    }

    pub fn last_used_ms(&self) -> u64 {
        self.last_user_ms
            .load(Ordering::Relaxed)
            .max(self.activity.last_output_ms.load(Ordering::SeqCst))
    }

    pub fn memory_suspend_started_ms(&self) -> u64 {
        self.memory_suspend_started_ms.load(Ordering::SeqCst)
    }

    pub(crate) fn set_memory_suspend_started_ms(&self, value: u64) {
        self.memory_suspend_started_ms.store(value, Ordering::SeqCst);
    }

    pub(crate) fn await_initial_suspend_ready(&self) {
        self.initial_suspend_ready.store(false, Ordering::SeqCst);
    }

    pub(crate) fn initial_suspend_ready(&self) -> bool {
        self.initial_suspend_ready.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_initial_suspend_ready(&self) {
        self.initial_suspend_ready.store(true, Ordering::SeqCst);
    }

    pub(crate) fn queue_pending_resume(&self) {
        self.pending_resume.store(true, Ordering::SeqCst);
    }

    pub(crate) fn take_pending_resume(&self) -> bool {
        self.pending_resume.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn restore_pending_resume(&self) {
        self.pending_resume.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn pending_resume_for_test(&self) -> bool {
        self.pending_resume.load(Ordering::SeqCst)
    }

    pub(crate) fn lock_suspend_transition(&self) -> MutexGuard<'_, ()> {
        self.suspend_transition.lock().unwrap()
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn lock_killer_for_test(
        &self,
    ) -> MutexGuard<'_, Box<dyn ChildKiller + Send + Sync>> {
        self.killer.lock().unwrap()
    }

    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn lock_exit_for_test(&self) -> MutexGuard<'_, Option<i32>> {
        self.exit.lock().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn suspend_transition_locked_for_test(&self) -> bool {
        self.suspend_transition.try_lock().is_err()
    }

    /// The child's OS process id (None if the platform didn't report one).
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The child process's current working directory. For a shell this tracks
    /// the user's `cd`s, so it can be snapshotted and restored. None if
    /// unavailable (no pid, unsupported OS, the process is gone, or the read
    /// fails). Backed by `procinfo::cwd_of` (Linux `/proc`, macOS `libc`).
    pub fn live_cwd(&self) -> Option<std::path::PathBuf> {
        self.pid.and_then(crate::procinfo::cwd_of)
    }

    /// True if a `claude` process is currently a descendant of the child (i.e.
    /// the user started claude by hand inside this shell). Used to decide
    /// whether to relaunch the pane as a supervised, resumable claude on
    /// restore. Backed by `procinfo` (Linux `/proc`, macOS `libc`); false on
    /// unsupported OSes.
    pub fn is_running_claude(&self) -> bool {
        self.is_running_claude_in(&crate::procinfo::process_table_lite())
    }

    /// Same check against a CALLER-SUPPLIED table.
    ///
    /// The snapshot asks this for every session, and building the table is the
    /// expensive part (a full `/proc` walk). Taking it once per snapshot instead
    /// of once per session turns N scans into one. Only the nearest supported
    /// agent counts: a Claude/Pi subagent launched by the primary agent must not
    /// reclassify the pane or replace its restore record.
    pub fn is_running_claude_in(&self, table: &[crate::procinfo::ProcEntry]) -> bool {
        self.primary_agent_in(table) == Some("claude")
    }

    /// True when Pi is the nearest supported coding agent below this pane's pty
    /// child. This is deliberately stricter than “any Pi descendant” so a
    /// nested Pi process cannot overwrite the parent conversation's recording.
    pub fn is_running_pi_in(&self, table: &[crate::procinfo::ProcEntry]) -> bool {
        self.primary_agent_in(table) == Some("pi")
    }

    /// True when Muse is the nearest supported coding agent below this pane's
    /// pty child (i.e. the user started `muse` by hand inside this shell, or a
    /// supervised muse pane is up). Used for the `resume_as_muse` promotion —
    /// the claude equivalent is [`Self::is_running_claude_in`].
    pub fn is_running_muse_in(&self, table: &[crate::procinfo::ProcEntry]) -> bool {
        self.primary_agent_in(table) == Some("muse")
    }

    /// Return the nearest supported agent's process name. The daemon uses the
    /// same ordering for hand-started detection and hook validation.
    pub fn primary_agent_in(&self, table: &[crate::procinfo::ProcEntry]) -> Option<&'static str> {
        let pid = self.pid?;
        // One walk keeps the nearest-depth/conflict rules identical for all.
        crate::procinfo::nearest_matching_descendant(table, pid, |comm| agent_named(comm).is_some())
            .and_then(|(_, name)| agent_named(&name))
    }

    /// Every Muse CLI process below this pane's pty child (launcher `muse`
    /// and versioned `muse-bin-*` alike). The snapshot uses these pids to bind
    /// a pane to exactly its own Muse conversation in Muse's session store.
    pub fn muse_descendant_pids(&self, table: &[crate::procinfo::ProcEntry]) -> Vec<u32> {
        let Some(pid) = self.pid else {
            return Vec::new();
        };
        let below: std::collections::HashSet<u32> =
            crate::procinfo::descendants_of(table, pid).into_iter().collect();
        table
            .iter()
            .filter(|entry| {
                below.contains(&entry.pid) && crate::muse::is_muse_process(&entry.comm)
            })
            .map(|entry| entry.pid)
            .collect()
    }

    /// Admit bytes to this incarnation's input FIFO without blocking on
    /// the child reading them. Rejection (queue full / closed) is an
    /// error and guarantees no byte was accepted. The returned ticket
    /// reports the frame's honest terminal outcome.
    pub fn enqueue_input(
        &self,
        data: &[u8],
    ) -> anyhow::Result<crate::input_queue::Ticket> {
        self.input_queue.enqueue(data).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Cancel everything still queued for this incarnation and reject
    /// future admission. Called on kill; the waiter closes the queue on
    /// natural exit. Cancelled amounts are reported, never silent.
    pub fn cancel_input(&self, reason: &str) {
        let (frames, bytes) = self.input_queue.close();
        if bytes > 0 {
            eprintln!(
                "amber: cancelled {bytes} queued input bytes ({frames} frames) for pty pid {:?}: {reason}",
                self.pid
            );
        }
    }

    /// Cancel everything still queued for this incarnation WITHOUT
    /// closing its input queue. Called at supervisor phase transitions
    /// (suspended, shell fallback, a replacement child): the queued
    /// suffix must never cross into the next phase, while future
    /// input on this same continuing pty stays admitted. Cancelled
    /// amounts are reported, never silent.
    pub fn cancel_pending_input(&self, reason: &str) {
        let (frames, bytes) = self.input_queue.cancel_pending();
        if bytes > 0 {
            eprintln!(
                "amber: cancelled {bytes} queued input bytes ({frames} frames) at phase transition for pty pid {:?}: {reason}",
                self.pid
            );
        }
    }

    /// Bytes currently queued or in flight for this incarnation.
    pub fn input_outstanding_bytes(&self) -> usize {
        self.input_queue.outstanding_bytes()
    }

    /// Wait (bounded) until this incarnation's input queue is drained.
    pub fn wait_input_drained(&self, timeout: Duration) -> bool {
        self.input_queue.wait_drained(timeout)
    }

    /// Write bytes to the child's stdin, waiting for completion.
    ///
    /// Preserves the historical synchronous contract for callers that
    /// require the write to have landed (manager unit paths, supervisor
    /// control): admission is non-blocking, but this caller waits on
    /// the ticket — outside every lock, so a paused child stalls only
    /// this thread. Partial delivery is an error and is never retried.
    pub fn write(&self, data: &[u8]) -> anyhow::Result<()> {
        let ticket = self.enqueue_input(data)?;
        match ticket.wait() {
            TicketOutcome::Written => Ok(()),
            TicketOutcome::Failed(error) => {
                anyhow::bail!("pty input write failed: {error}")
            }
            TicketOutcome::Partial { written, error } => anyhow::bail!(
                "pty input write partially delivered ({written} of {} bytes): {error}",
                data.len()
            ),
            TicketOutcome::Cancelled => {
                anyhow::bail!("pty input cancelled before delivery")
            }
            TicketOutcome::Pending => unreachable!("wait() returns only terminal outcomes"),
        }
    }

    /// Resize the pty (delivers SIGWINCH to the child).
    pub fn resize(&self, rows: u16, cols: u16) -> anyhow::Result<()> {
        self.master.lock().unwrap().resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        Ok(())
    }

    /// Current pty size as `(rows, cols)`, if the master reports one. Used
    /// by the daemon's repaint nudge (resize away and back, spec §5).
    pub fn size(&self) -> Option<(u16, u16)> {
        self.master
            .lock()
            .unwrap()
            .get_size()
            .ok()
            .map(|s| (s.rows, s.cols))
    }

    /// Current scrollback contents (oldest byte first).
    pub fn scrollback(&self) -> Vec<u8> {
        self.ring.lock().unwrap().snapshot()
    }

    /// Total bytes ever written into this session's scrollback ring (monotonic).
    /// The snapshot timer compares it against the value it last persisted to
    /// skip both the clone and the disk write for an unchanged session — see
    /// `SessionManager::snapshot_inner`. Cheap: a lock and a counter read, never
    /// a copy of the ring.
    pub fn scrollback_written(&self) -> u64 {
        self.ring.lock().unwrap().written()
    }

    /// This ring's current [`HistoryStamp`] (epoch + byte counter, read
    /// together under the ring lock). The snapshot records it after a
    /// durable scrollback write and compares against it next tick.
    pub fn history_stamp(&self) -> HistoryStamp {
        self.ring.lock().unwrap().stamp()
    }

    /// Atomically capture this ring's dirty scrollback for a snapshot:
    /// counters read and dirty bytes copied under ONE ring lock, so the
    /// returned stamp describes exactly the returned bytes. `saved` is the
    /// stamp of the last durably written copy; `None` comes back when it
    /// still matches (nothing to write). The lock is released before any
    /// filesystem work — the caller writes `bytes`, then records the
    /// returned stamp, so output pushed during the write stays dirty and
    /// is recaptured next tick.
    pub fn capture_history(
        &self,
        saved: Option<HistoryStamp>,
    ) -> Option<(HistoryStamp, Vec<u8>)> {
        self.ring.lock().unwrap().capture_history(saved)
    }

    /// Seed the ring with persisted history (used on restore, before live output).
    ///
    /// The mode tracker is fed the same bytes: a restored session's live child
    /// re-asserts its own modes when it starts, but until it does — and for a
    /// session whose child is already running under a restarted daemon — the
    /// persisted tail is the only evidence of what the application had set.
    /// Best effort by construction (the ring is capped and may be cut mid-
    /// sequence), which is exactly why the tracker's own knowledge is never
    /// evicted once the live stream has asserted it.
    pub fn preload(&self, bytes: &[u8]) {
        let mut ring = self.ring.lock().unwrap();
        ring.push(bytes);
        self.modes.lock().unwrap().feed(bytes);
    }

    /// Atomically capture the current scrollback and start receiving live
    /// output — no bytes lost or duplicated across the handoff. Returns the
    /// subscriber id (for [`unsubscribe`](Self::unsubscribe)), the backlog,
    /// and the live receiver.
    pub fn subscribe(&self) -> (u64, Vec<u8>, Receiver<Vec<u8>>) {
        let sub = self.subscribe_from(0, 0); // epoch 0 never matches: full replay
        (sub.id, sub.backlog, sub.rx)
    }

    /// The scrollback ring's stream identity — see [`Ring::epoch`]. A client
    /// watermark is only meaningful when its epoch matches.
    pub fn scrollback_epoch(&self) -> u64 {
        self.ring.lock().unwrap().epoch()
    }

    /// Like [`subscribe`](Self::subscribe), but a caller holding a valid
    /// `(epoch, offset)` watermark gets only the bytes it has not seen.
    ///
    /// `full` says which kind of backlog came back: `true` = the whole
    /// ring (the watermark was stale, evicted, or from a previous stream
    /// lifetime — the client must reset its terminal first), `false` =
    /// exactly the missing tail. Either way `end_offset` is the watermark to
    /// present on the NEXT attach once every returned byte plus all live
    /// output has been consumed, and the live receiver continues seamlessly
    /// after the backlog with the same no-dup/no-loss guarantee as
    /// [`subscribe`](Self::subscribe).
    pub fn subscribe_from(&self, epoch: u64, offset: u64) -> Subscription {
        let ring = self.ring.lock().unwrap();
        let current_epoch = ring.epoch();
        let written = ring.written();
        let (full, backlog) = if current_epoch == epoch && epoch != 0 {
            match ring.since(offset) {
                Some(delta) => (false, delta),
                None => (true, ring.snapshot()),
            }
        } else {
            (true, ring.snapshot())
        };
        // The mode preamble belongs to a FULL replay only: it is what a COLD
        // terminal needs before the window lands. A delta goes to a terminal
        // that already holds the modes, and `ESC [ ? 1049 h` there would clear
        // the alternate buffer the user is looking at.
        let preamble = if full {
            self.modes.lock().unwrap().replay_preamble()
        } else {
            Vec::new()
        };
        let (tx, rx) = sync_channel(SUBSCRIBER_QUEUE_DEPTH);
        let id = self.next_sub_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut subs = self.subs.lock().unwrap();
            // If the pty already hit EOF the reader will never clear this
            // sender; drop it now so the subscriber sees a closed channel
            // (backlog still delivered above). Same discipline as `subscribe`:
            // taken under the ring lock so no batcher push can slip between
            // the snapshot and the registration.
            if !self.reader_done.load(Ordering::SeqCst) {
                subs.push((id, tx));
            }
        }
        drop(ring);
        Subscription { id, full, backlog, preamble, end_offset: written, rx }
    }

    /// Drop a subscriber's sender so its channel closes and it stops
    /// receiving output. Used when a client detaches or its connection dies;
    /// without this an idle session (no output to flush the dead sender out)
    /// would keep the subscription and its forwarder thread alive forever.
    pub fn unsubscribe(&self, id: u64) {
        self.subs.lock().unwrap().retain(|(sid, _)| *sid != id);
    }

    /// Number of live subscribers (dead/laggard ones are pruned by the
    /// reader thread).
    pub fn subscriber_count(&self) -> usize {
        self.subs.lock().unwrap().len()
    }

    /// Exit code if the child has exited, else `None`.
    pub fn exit_code(&self) -> Option<i32> {
        *self.exit.lock().unwrap()
    }

    /// Block until the pty child has a terminal status, returning its exit
    /// code. Subscription teardown is complete before this returns.
    pub fn wait_exit(&self) -> anyhow::Result<i32> {
        loop {
            if self.exit_teardown_done.load(Ordering::SeqCst) {
                if let Some(code) = self.exit_code() {
                    return Ok(code);
                }
                if let Some(error) = self.exit_error.lock().unwrap().clone() {
                    anyhow::bail!("pty child wait failed: {error}");
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn is_alive(&self) -> bool {
        self.exit_code().is_none() && self.exit_error.lock().unwrap().is_none()
    }

    pub(crate) fn wait_for_exit(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.exit.try_lock() {
                Ok(exit) if exit.is_some() => return true,
                Ok(_) | Err(std::sync::TryLockError::WouldBlock) => {}
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    return error.into_inner().is_some();
                }
            }
            // A failed `child.wait()` has no exit code, but after the waiter
            // has closed subscriptions it is just as terminal as a normal
            // status. Managers must reap it rather than waiting out their
            // child-exit timeout and leaving stale metadata behind.
            if self.exit_teardown_done.load(Ordering::SeqCst) {
                match self.exit_error.try_lock() {
                    Ok(error) if error.is_some() => return true,
                    Ok(_) | Err(std::sync::TryLockError::WouldBlock) => {}
                    Err(std::sync::TryLockError::Poisoned(error)) => {
                        return error.into_inner().is_some();
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Mark the session as if its waiter exhausted a `child.wait()` error and
    /// completed teardown. Kept out of production builds so tests can cover
    /// the manager's error-terminal lifecycle without an OS-specific wait
    /// ownership fault.
    #[cfg(test)]
    pub(crate) fn record_wait_error_after_teardown_for_test(&self, error: impl Into<String>) {
        *self.exit_error.lock().unwrap() = Some(error.into());
        let mut subs = self.subs.lock().unwrap();
        self.reader_done.store(true, Ordering::SeqCst);
        subs.clear();
        self.exit_teardown_done.store(true, Ordering::SeqCst);
    }

    /// Terminate the child AND everything it started.
    ///
    /// Killing only the direct child leaves descendants behind. It mostly
    /// looked fine because the child IS the pty's session leader, so its death
    /// makes the kernel SIGHUP the terminal's foreground group — which takes an
    /// ordinary background job down for free (measured: a plain `sleep &` dies
    /// either way). What survived is the child that ignores that hangup: a
    /// `nohup`ed dev server, a job that traps HUP. Those kept running with no
    /// pane left to see them.
    ///
    /// Two sweeps, because neither alone is enough. The pty child is a session
    /// leader (the pty allocation calls `setsid`), so its pgid equals its pid
    /// and one `killpg` reaches the group — but an INTERACTIVE shell has job
    /// control on, so `cmd &` starts a job in its OWN process group that the
    /// group signal never touches (measured live: a `nohup sleep &` outlived
    /// the pane). Parentage is what still links those, so a descendant sweep
    /// follows, taken from a snapshot read BEFORE the first kill — killing the
    /// child first reparents its tree to init and erases the links.
    ///
    /// ESRCH (already gone/reaped) is expected, not an error. The direct-child
    /// kill still runs last, as the fallback for a missing pid.
    pub fn kill(&self) -> anyhow::Result<()> {
        // Pending input dies with this incarnation — it must never be
        // delivered to a replacement child reusing the session name.
        self.cancel_input("session killed");
        if let Some(pid) = self.pid {
            kill_process_tree(pid);
        }
        match self.killer.lock().unwrap().kill() {
            Ok(()) => Ok(()),
            // kill_process_tree may already have killed/reaped the child before
            // portable-pty's second signal. Absence is success, not a kill error.
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Kill a pty child and everything parented beneath it. Shared by whole-session
/// teardown and the supervisor's uncontained suspend fallback.
pub(crate) fn kill_process_tree(pid: u32) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill, killpg, Signal};
        use nix::unistd::Pid;

        let strays = crate::procinfo::descendants_of(&crate::procinfo::process_table(), pid);
        match killpg(Pid::from_raw(pid as i32), Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(e) => eprintln!("amber: killpg({pid}) failed: {e}"),
        }
        // ponytail: bare-pid kill, so a stray whose pid is recycled between
        // snapshot and signal can be hit. Use pidfd/kqueue if this is observed.
        for stray in strays {
            let _ = kill(Pid::from_raw(stray as i32), Signal::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

// These assertions drive `/bin/sh` and `cat`; `windows_pty` is the native
// ConPTY counterpart selected explicitly by the Windows CI workflow.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use portable_pty::CommandBuilder;
    use std::time::{Duration, Instant};

    #[test]
    fn only_an_agent_below_another_agent_of_the_pane_is_nested() {
        // Nearest first, as in a hook's ancestry.
        let nested = |names: &[&str]| {
            let table: Vec<_> = std::iter::once(&"amber").chain(names).enumerate()
                .map(|(i, name)| crate::procinfo::ProcEntry {
                    pid: 100 + i as u32, ppid: 101 + i as u32, comm: name.to_string(), rss_kb: 0,
                })
                .collect();
            started_by_another_agent(&table, 100)
        };
        assert!(!nested(&["sh", "claude", "amber", "amber", "systemd"]));
        assert!(!nested(&["sh", "claude", "bash", "amber", "systemd"]), "started by hand");
        assert!(!nested(&["sh", "claude", "amber", "bash", "claude"]), "above the pane");
        assert!(!nested(&["muse-bin-1.2", "muse", "amber"]), "a launcher and its program");
        assert!(!nested(&["sh", "bash", "amber"]));
        assert!(!nested(&[]));
        assert!(nested(&["sh", "codex", "bash", "claude", "amber"]));
        assert!(nested(&["sh", "claude", "bash", "claude", "bash", "amber"]));
        assert!(nested(&["sh", "claude", "codex", "amber"]), "a shell that exec'd");
    }

    fn wait_for(sess: &PtySession, needle: &[u8]) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let sb = sess.scrollback();
            if sb.windows(needle.len()).any(|w| w == needle) {
                return sb;
            }
            if Instant::now() > deadline {
                panic!(
                    "timed out waiting for {:?}; got {:?}",
                    String::from_utf8_lossy(needle),
                    String::from_utf8_lossy(&sb)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn captures_child_output_into_ring() {
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf amber-hello");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        wait_for(&sess, b"amber-hello");
    }

    #[test]
    fn write_reaches_child_and_echoes_back() {
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        sess.write(b"ping-pong\n").unwrap();
        wait_for(&sess, b"ping-pong");
    }

    #[test]
    fn manual_origin_overrides_memory_but_memory_never_overrides_manual() {
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();

        assert_eq!(sess.claim_suspend(SuspendOrigin::Pressure), Ok(SuspendOrigin::None));
        assert_eq!(sess.claim_suspend(SuspendOrigin::Manual), Ok(SuspendOrigin::Pressure));
        assert_eq!(
            sess.claim_suspend(SuspendOrigin::Pressure),
            Err(SuspendOrigin::Manual)
        );
        assert_eq!(sess.suspend_origin(), SuspendOrigin::Manual);
    }

    #[test]
    fn new_session_starts_recently_used() {
        let cmd = CommandBuilder::new("/bin/sh");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        assert_ne!(sess.last_used_ms(), 0);
    }

    #[test]
    fn output_activity_updates_last_output_clock() {
        let cmd = CommandBuilder::new("/bin/cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let before = sess.last_used_ms();
        std::thread::sleep(Duration::from_millis(2));
        sess.write(b"activity\n").unwrap();
        wait_for(&sess, b"activity");
        assert!(sess.last_used_ms() > before);
    }

    #[test]
    fn output_does_not_refresh_user_activity() {
        // Host-pressure parking ranks only actual focus/input. A noisy hidden
        // agent must not gain protection simply by continuing to print output.
        let cmd = CommandBuilder::new("/bin/cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let before = sess.last_user_ms();
        std::thread::sleep(Duration::from_millis(2));
        sess.write(b"background-output\n").unwrap();
        wait_for(&sess, b"background-output");
        assert_eq!(sess.last_user_ms(), before);
    }

    #[test]
    fn subscriber_receives_live_output_with_backlog() {
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf first-; sleep 0.2; printf second-live");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        // give "first-" time to land in the ring
        wait_for(&sess, b"first-");
        let (_id, backlog, rx) = sess.subscribe();
        assert!(
            backlog.windows(6).any(|w| w == b"first-"),
            "backlog should contain already-produced bytes"
        );
        // now collect live bytes until the post-subscribe output arrives
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut acc = Vec::new();
        while Instant::now() < deadline {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
                acc.extend_from_slice(&chunk);
                if acc.windows(11).any(|w| w == b"second-live") {
                    return;
                }
            }
        }
        panic!("no live bytes; got {:?}", String::from_utf8_lossy(&acc));
    }

    #[test]
    fn preload_seeds_ring_for_restore() {
        // A restored session should show its persisted scrollback immediately.
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        sess.preload(b"RESTORED-HISTORY\n");
        assert!(sess
            .scrollback()
            .windows(16)
            .any(|w| w == b"RESTORED-HISTORY"));
    }

    /// Spawn a shell that asserts a full-screen TUI's modes ONCE and then
    /// floods the ring far past `cap`, so the enables are evicted while the
    /// application (as far as the tracker knows) is still in them. This is the
    /// real shape of the refresh/reload bug: Pi writes
    /// `?1049h ?1000h ?1002h ?1003h ?1004h ?1006h` in `beforeTerminalStart` and
    /// never again, so a 2 MiB ring of frames loses the enable within minutes.
    fn alt_screen_flood_session(cap: usize) -> PtySession {
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        // Inside single quotes the ESC bytes are literal argv bytes, so no
        // shell/printf escape dialect is involved.
        cmd.arg(
            "printf '\u{1b}[?1049h\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1003h\u{1b}[?1004h\u{1b}[?1006h\u{1b}[?25l'; \
             i=0; while [ $i -lt 300 ]; do printf 'frame-%s\n' $i; i=$((i+1)); done; sleep 30",
        );
        PtySession::spawn(cmd, 24, 80, cap).unwrap()
    }

    #[test]
    fn a_cold_replay_is_led_by_the_modes_the_ring_can_no_longer_show() {
        // The whole point of tracking state instead of bytes: the ring is tiny
        // here, so the mode enables are long gone, yet a cold client still gets
        // them.
        let sess = alt_screen_flood_session(64);
        wait_for(&sess, b"frame-299");

        let cold = sess.subscribe_from(0, 0); // epoch 0 = cold terminal
        assert!(cold.full);
        assert!(
            !cold.backlog.windows(8).any(|w| w == b"\x1b[?1049"),
            "precondition: the capped ring must have evicted the alt-screen enable"
        );
        assert_eq!(
            cold.preamble,
            b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h\x1b[?25l"
        );
    }

    #[test]
    fn a_delta_subscription_never_repeats_the_mode_preamble() {
        // A surviving terminal already holds the state, and re-asserting
        // `?1049h` would clear the alternate buffer the user is reading.
        let sess = alt_screen_flood_session(4096);
        wait_for(&sess, b"frame-299");
        let epoch = sess.scrollback_epoch();
        let offset = sess.scrollback_written();

        let delta = sess.subscribe_from(epoch, offset);

        assert!(!delta.full, "a current watermark must yield a delta");
        assert!(delta.preamble.is_empty(), "a live terminal needs no preamble");
    }

    #[test]
    fn a_session_with_no_full_screen_application_has_no_preamble() {
        // A shell (or a TUI that exited) must never have the modes re-asserted:
        // that is the "every click spams encoded mouse reports" hazard. The
        // client's own post-replay reset (see the app's `settleReplayedModes`)
        // covers this shape; the daemon must not fight it.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf '\u{1b}[?1000h\u{1b}[?1002h\u{1b}[?1006hplain text'; sleep 30");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        wait_for(&sess, b"plain text");

        let cold = sess.subscribe_from(0, 0);

        assert!(cold.full);
        assert!(
            cold.backlog.windows(8).any(|w| w == b"\x1b[?1000h"),
            "precondition: the window really does carry a mouse enable"
        );
        assert!(
            cold.preamble.is_empty(),
            "without an alt screen the modes belong to nobody: asserting them would spam a shell"
        );
    }

    #[test]
    fn subscribe_from_a_current_watermark_serves_only_the_missing_tail() {
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        sess.write(b"AAA").unwrap();
        wait_for(&sess, b"AAA");
        let epoch = sess.scrollback_epoch();
        let offset = sess.scrollback_written();

        sess.write(b"BBB").unwrap();
        wait_for(&sess, b"BBB");

        let sub = sess.subscribe_from(epoch, offset);
        assert!(!sub.full, "a current watermark must yield a delta");
        assert_eq!(sub.backlog, b"BBB", "delta must be exactly the unseen bytes");
        assert_eq!(sub.end_offset, sess.scrollback_written());
    }

    #[test]
    fn subscribe_from_a_caught_up_watermark_yields_an_empty_delta() {
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        sess.write(b"AAA").unwrap();
        wait_for(&sess, b"AAA");
        let sub = sess.subscribe_from(sess.scrollback_epoch(), sess.scrollback_written());
        assert!(!sub.full);
        assert!(sub.backlog.is_empty(), "nothing missed: empty delta, not a full replay");
    }

    #[test]
    fn subscribe_from_a_stale_epoch_falls_back_to_a_full_replay() {
        // The watermark of a PREVIOUS stream lifetime (previous spawn or
        // previous daemon) must never address this one.
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        sess.write(b"AAA").unwrap();
        wait_for(&sess, b"AAA");
        let sub = sess.subscribe_from(sess.scrollback_epoch() + 999, sess.scrollback_written());
        assert!(sub.full);
        assert_eq!(sub.backlog, sess.scrollback());
    }

    #[test]
    fn subscribe_from_zero_epoch_is_always_full() {
        // `subscribe()` delegates with (0, 0); epochs are never 0, so this is
        // the legacy full-replay path.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf hi");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        wait_for(&sess, b"hi");
        let sub = sess.subscribe_from(0, 0);
        assert!(sub.full);
        assert!(sub.backlog.windows(2).any(|w| w == b"hi"));
    }

    #[test]
    fn delta_subscription_never_duplicates_or_loses_live_bytes() {
        // The no-dup/no-loss invariant across a DELTA handoff: backlog + live
        // bytes must be an exact suffix of the final stream.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf FIRSTHALF; sleep 0.15; seq 1 5000");
        let sess = Arc::new(PtySession::spawn(cmd, 24, 80, 8 * 1024 * 1024).unwrap());
        wait_for(&sess, b"FIRSTHALF");
        let epoch = sess.scrollback_epoch();

        // Subscribe mid-stream from an offset INSIDE the first burst, so the
        // delta straddles produced-before and produced-after bytes.
        let cut = sess.scrollback_written() - 3;
        let handle = {
            let sess = Arc::clone(&sess);
            std::thread::spawn(move || {
                let sub = sess.subscribe_from(epoch, cut);
                assert!(!sub.full, "recent watermark must stay servable");
                let mut acc = sub.backlog;
                while let Ok(chunk) = sub.rx.recv_timeout(Duration::from_secs(10)) {
                    acc.extend_from_slice(&chunk);
                }
                acc
            })
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        while sess.is_alive() {
            assert!(Instant::now() < deadline, "producer never finished");
            std::thread::sleep(Duration::from_millis(20));
        }

        let acc = handle.join().unwrap();
        let full = sess.scrollback();
        assert!(
            full.ends_with(&acc),
            "delta backlog+live is not a suffix of the final stream \
             (duplicated or lost bytes at the subscribe_from boundary)"
        );
    }

    #[test]
    fn slow_subscriber_backpressures_producer() {
        // A subscriber that never drains must throttle the child: the reader
        // blocks on the full bounded queue, the pty fills, and the producer
        // can't finish. With an UNBOUNDED queue the reader would drain forever
        // (memory ballooning) and the producer would reach the sentinel.
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("done");
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg(format!(
            "yes PADDING_LINE_TO_FILL_THE_PIPE | head -n 400000; : > '{}'",
            sentinel.display()
        ));
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        // Subscribe but NEVER read from rx — hold it so the channel fills.
        let (_id, _backlog, _rx) = sess.subscribe();
        std::thread::sleep(Duration::from_millis(700));
        assert!(
            !sentinel.exists(),
            "producer finished despite a stalled subscriber — no backpressure"
        );
    }

    #[test]
    fn stalled_subscriber_does_not_freeze_healthy_subscriber() {
        // Spec §9 isolation: one fully-stalled subscriber must not
        // backpressure the whole session when another subscriber is healthy.
        // The laggard is disconnected after a bounded grace; the healthy one
        // keeps receiving and the producer completes.
        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("done");
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg(format!(
            "yes PADDING_LINE_TO_FILL_THE_PIPE | head -n 400000; : > '{}'",
            sentinel.display()
        ));
        let sess = Arc::new(PtySession::spawn(cmd, 24, 80, 4096).unwrap());

        // Stalled: subscribed but NEVER drained (receiver kept alive).
        let (_id1, _b1, rx_stalled) = sess.subscribe();
        // Healthy: drained continuously on its own thread.
        let (_id2, _b2, rx_healthy) = sess.subscribe();
        let drained = Arc::new(AtomicU64::new(0));
        {
            let drained = Arc::clone(&drained);
            std::thread::spawn(move || {
                while let Ok(chunk) = rx_healthy.recv_timeout(Duration::from_secs(5)) {
                    drained.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
            });
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        while !sentinel.exists() {
            assert!(
                Instant::now() < deadline,
                "producer never finished: the stalled subscriber froze the session \
                 (healthy subscriber drained {} bytes)",
                drained.load(Ordering::Relaxed)
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // The laggard must have been disconnected; the healthy one survives.
        let deadline = Instant::now() + Duration::from_secs(5);
        while sess.subscriber_count() > 1 {
            assert!(Instant::now() < deadline, "stalled subscriber was never pruned");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(drained.load(Ordering::Relaxed) > 0, "healthy subscriber got nothing");
        drop(rx_stalled);
    }

    #[test]
    fn dead_subscriber_does_not_wedge_reader() {
        // Dropping a subscriber's receiver must not stall the reader: output
        // keeps flowing to the ring after the dead one is pruned.
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, _backlog, rx) = sess.subscribe();
        drop(rx); // subscriber goes away
        sess.write(b"AFTER_DROP\n").unwrap();
        wait_for(&sess, b"AFTER_DROP");
    }

    #[test]
    fn subscribe_backlog_and_live_never_duplicate_or_lose_bytes() {
        // Invariant: for any subscriber, backlog + live bytes must be an
        // exact suffix of the session's final stream — a subscriber added
        // between the ring push and the fan-out must not receive the same
        // chunk twice (once in backlog, once live) or miss it entirely.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("seq 1 20000");
        let sess = Arc::new(PtySession::spawn(cmd, 24, 80, 8 * 1024 * 1024).unwrap());

        let mut handles = Vec::new();
        for i in 0..16 {
            let sess = Arc::clone(&sess);
            handles.push(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(3 * i as u64));
                let (_id, backlog, rx) = sess.subscribe();
                let mut acc = backlog;
                // Drain until the channel closes (child exit closes it). A wide
                // idle bound — NOT a mid-stream gap timeout — so a scheduling
                // stall can't end the drain early and yield a middle segment
                // (which would fail the suffix invariant under load).
                while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(10)) {
                    acc.extend_from_slice(&chunk);
                }
                acc
            }));
        }

        // Wait for the child to finish and output to settle.
        let deadline = Instant::now() + Duration::from_secs(10);
        while sess.is_alive() {
            assert!(Instant::now() < deadline, "producer never finished");
            std::thread::sleep(Duration::from_millis(20));
        }

        let streams: Vec<Vec<u8>> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let full = sess.scrollback();
        for (i, s) in streams.iter().enumerate() {
            assert!(
                full.ends_with(s),
                "subscriber {i}: backlog+live is not a suffix of the final stream \
                 (duplicated or lost bytes at the subscribe boundary); \
                 got {} bytes vs full {} bytes",
                s.len(),
                full.len()
            );
        }
    }

    #[test]
    fn subscriber_channel_closes_when_child_exits() {
        // When the child exits, subscribers must see their channel close
        // (sender dropped) instead of blocking forever on a silent session —
        // this is what lets the daemon tell attached clients the pane ended.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf bye");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, _backlog, rx) = sess.subscribe();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(_) => {}                                      // live bytes
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return, // closed: pass
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    assert!(
                        Instant::now() < deadline,
                        "channel never closed after child exit"
                    );
                }
            }
        }
    }

    #[test]
    fn wait_exit_returns_a_recorded_wait_error_after_teardown() {
        let sess = PtySession::spawn(CommandBuilder::new("cat"), 24, 80, 4096).unwrap();
        let (_id, _backlog, receiver) = sess.subscribe();
        *sess.exit_error.lock().unwrap() = Some("injected child wait failure".into());
        sess.subs.lock().unwrap().clear();
        sess.exit_teardown_done.store(true, Ordering::SeqCst);

        assert!(sess.wait_exit().unwrap_err().to_string().contains("injected child wait failure"));
        assert!(receiver.recv_timeout(Duration::from_secs(1)).is_err());
        let _ = sess.kill();
    }

    #[test]
    fn subscribe_after_child_exit_yields_closed_channel() {
        // Attaching to a session whose child already died must yield an
        // immediately-closed channel (backlog still readable), not a sender
        // that nothing will ever clear — the reader thread has already
        // exited, so nobody else can close it.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("printf gone");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while sess.is_alive() {
            assert!(Instant::now() < deadline, "child never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_for(&sess, b"gone"); // reader has drained the output
        let (_id, backlog, rx) = sess.subscribe();
        assert!(backlog.windows(4).any(|w| w == b"gone"));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => assert!(
                    Instant::now() < deadline,
                    "channel from a post-exit subscribe never closed"
                ),
            }
        }
    }

    #[test]
    fn rapid_writes_coalesce_into_fewer_frames() {
        // Spec §9 batching: many small writes landing within ~16 ms of each
        // other must be coalesced into shared frames before fan-out — never
        // one frame per pty read. The child emits 50 distinct small writes
        // ~2 ms apart (each lands as its own pty read); unbatched delivery
        // yields ~50 frames, ~16 ms batching yields roughly 100ms/16ms ≈ 7.
        // Assert by frame COUNT with a generous margin (<= 20), never by
        // tight wall-clock, so CI load can't flake it. Content equality also
        // proves ordering and losslessness across batch boundaries.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("sleep 0.1; for i in $(seq 1 50); do printf '%s,' \"$i\"; sleep 0.002; done");
        let sess = PtySession::spawn(cmd, 24, 80, 64 * 1024).unwrap();
        let (_id, backlog, rx) = sess.subscribe();
        assert!(backlog.is_empty(), "child ran before subscribe could race it");

        let mut frames = 0usize;
        let mut acc: Vec<u8> = Vec::new();
        // Drain until the channel closes (child exit closes it).
        while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(10)) {
            frames += 1;
            acc.extend_from_slice(&chunk);
        }

        let expected: Vec<u8> = (1..=50).fold(Vec::new(), |mut v, i| {
            v.extend_from_slice(format!("{i},").as_bytes());
            v
        });
        assert_eq!(
            acc, expected,
            "bytes were lost, duplicated, or reordered across batches"
        );
        assert!(
            frames <= 20,
            "50 rapid writes arrived in {frames} frames — output is not being \
             coalesced into ~16 ms batches (spec §9)"
        );
        assert!(frames >= 2, "sanity: expected multiple frames, got {frames}");
    }

    #[test]
    fn tail_bytes_flush_on_child_exit() {
        // Bytes emitted immediately before exit must be flushed to
        // subscribers BEFORE their channels close — a pending ~16 ms batch
        // must never be dropped on EOF.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        // A beat of silence first so the tail bytes sit in a fresh,
        // not-yet-elapsed batch window when EOF lands.
        cmd.arg("sleep 0.1; printf tail-marker");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, backlog, rx) = sess.subscribe();
        let mut acc = backlog;
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(chunk) => acc.extend_from_slice(&chunk),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("channel never closed after child exit")
                }
            }
        }
        assert!(
            acc.windows(11).any(|w| w == b"tail-marker"),
            "tail bytes lost at EOF; got {:?}",
            String::from_utf8_lossy(&acc)
        );
    }

    #[test]
    fn slow_trickle_is_not_held_hostage_by_the_batch_window() {
        // A trickle (1 write per 50 ms — slower than the batch window) must
        // still be delivered promptly: each write's window times out alone,
        // so writes arrive as separate frames instead of clumping into one
        // giant late frame. Frame count is the latency proxy (per task spec:
        // no tight wall-clock asserts); a coarse overall deadline guards
        // against pathological holding.
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("sleep 0.1; for i in a b c d e; do printf '%s' \"$i\"; sleep 0.05; done");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, backlog, rx) = sess.subscribe();
        assert!(backlog.is_empty(), "child ran before subscribe could race it");

        let start = Instant::now();
        let mut frames = 0usize;
        let mut acc: Vec<u8> = Vec::new();
        while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(10)) {
            frames += 1;
            acc.extend_from_slice(&chunk);
        }
        let elapsed = start.elapsed();

        assert_eq!(acc, b"abcde", "trickle bytes lost or reordered");
        assert!(
            frames >= 4,
            "5 writes spaced 50 ms apart arrived in only {frames} frames — \
             the batch window is holding bytes across idle gaps (latency \
             far exceeds ~16 ms)"
        );
        // 5 x 50 ms of production + generous CI slack. Only guards against
        // a window that never flushes; NOT a tight latency assertion.
        assert!(
            elapsed < Duration::from_secs(5),
            "trickle took {elapsed:?} to drain"
        );
    }

    #[test]
    fn idle_first_byte_flushes() {
        // Deterministic policy (injected idle gap, no clock): a frame whose
        // first byte lands <16 ms after the previous flush takes the bulk
        // window; at/after 16 ms idle it takes the 1-2 ms quiet window.
        assert_eq!(batch_window_for_idle(0), BATCH_WINDOW);
        assert_eq!(
            batch_window_for_idle(IDLE_FLUSH_THRESHOLD_MS - 1),
            BATCH_WINDOW
        );
        assert_eq!(
            batch_window_for_idle(IDLE_FLUSH_THRESHOLD_MS),
            QUIET_BATCH_WINDOW
        );
        assert_eq!(batch_window_for_idle(60_000), QUIET_BATCH_WINDOW);
        assert!(
            QUIET_BATCH_WINDOW <= Duration::from_millis(2),
            "quiet window must stay within the 1-2 ms budget"
        );

        // Integration: single-byte echoes after a 30 ms idle gap must not
        // wait out the 16 ms bulk window. Median of 20 samples, so one
        // loaded-CI scheduling spike cannot flake the assertion; with the
        // old fixed window every sample would sit at >=16 ms.
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, _backlog, rx) = sess.subscribe();
        std::thread::sleep(Duration::from_millis(50));
        let mut samples: Vec<Duration> = Vec::new();
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(30));
            let t = Instant::now();
            sess.write(b"k").unwrap();
            let chunk = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("quiet echo never arrived");
            assert_eq!(chunk, b"k", "quiet echo chunk corrupted");
            samples.push(t.elapsed());
        }
        samples.sort();
        let median = samples[samples.len() / 2];
        assert!(
            median < Duration::from_millis(8),
            "quiet echo median {median:?} held by the batch window \
             (samples: {samples:?})"
        );
    }

    #[test]
    fn flood_respects_batch_bounds() {
        // Deterministic policy: a quiet batch that grows past one raw read
        // extends to the bulk window; a bulk batch never needs extension,
        // and a quiet batch within one read stays quiet.
        assert!(!quiet_batch_wants_bulk_window(true, QUIET_FLUSH_MAX_BYTES));
        assert!(quiet_batch_wants_bulk_window(
            true,
            QUIET_FLUSH_MAX_BYTES + 1
        ));
        assert!(!quiet_batch_wants_bulk_window(false, usize::MAX));

        // Integration: a ~1.3 MiB flood is delivered byte-exactly, split
        // into far fewer frames than raw 8 KiB reads, and no frame exceeds
        // the 256 KiB cap by more than one raw read (the collecting loop
        // checks the cap before extending by a single chunk).
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("seq 1 200000");
        let sess = PtySession::spawn(cmd, 24, 80, 8 * 1024 * 1024).unwrap();
        let (_id, backlog, rx) = sess.subscribe();
        let mut acc = backlog;
        let mut frames = 0usize;
        while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(30)) {
            assert!(
                chunk.len() <= BATCH_MAX_BYTES + 8192,
                "frame of {} bytes exceeds the batch cap plus one raw read",
                chunk.len()
            );
            frames += 1;
            acc.extend_from_slice(&chunk);
        }
        assert_eq!(acc, sess.scrollback(), "flood bytes lost or reordered");
        let raw_reads = acc.len() / 8192;
        assert!(
            frames >= 2,
            "1.3 MiB flood arrived in a single frame — cap not enforced"
        );
        assert!(
            frames * 2 < raw_reads,
            "{frames} frames for {raw_reads} raw reads — flood is not coalescing"
        );
    }

    #[test]
    fn final_bytes_precede_exit() {
        // Bytes emitted in the child's last instant must reach subscribers
        // in ordinary frames BEFORE their channel closes (EOF flushes the
        // tail; close is the exit signal, never a substitute for the data).
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("sleep 0.1; printf final-marker; printf second-tail");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, backlog, rx) = sess.subscribe();
        // Backlog bytes are also received before the close is observed.
        let mut saw_final_before_close =
            backlog.windows(12).any(|w| w == b"final-marker");
        let mut acc = backlog;
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(chunk) => {
                    if chunk.windows(12).any(|w| w == b"final-marker") {
                        saw_final_before_close = true;
                    }
                    acc.extend_from_slice(&chunk);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("channel never closed after child exit")
                }
            }
        }
        assert!(
            saw_final_before_close,
            "final bytes arrived only at/after close, or not at all; got {:?}",
            String::from_utf8_lossy(&acc)
        );
        let final_at = acc.windows(12).position(|w| w == b"final-marker").unwrap();
        let tail_at = acc.windows(11).position(|w| w == b"second-tail").unwrap();
        assert!(
            final_at < tail_at,
            "final bytes reordered at exit: {acc:?}"
        );
    }

    /// Manual benchmark probe (ignored in normal runs): quiet-key echo
    /// latency after an idle gap, and flood throughput with 1 vs 4
    /// consumers. Run:
    /// `cargo test -p amber --lib pty::tests::bench_batching -- --ignored --nocapture`
    #[test]
    #[ignore = "manual benchmark probe; run with --ignored --nocapture"]
    fn bench_batching_quiet_echo_and_flood() {
        // Quiet echo: 100 single-byte writes, each after 30 ms idle (a human
        // typing one key at a time). cat's line discipline echoes instantly,
        // so write->recv isolates reader/batcher latency.
        let cmd = CommandBuilder::new("cat");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let (_id, _backlog, rx) = sess.subscribe();
        std::thread::sleep(Duration::from_millis(50));
        let mut samples: Vec<Duration> = Vec::new();
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(30));
            let t = Instant::now();
            sess.write(b"k").unwrap();
            let chunk = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("quiet echo never arrived");
            assert_eq!(chunk, b"k", "unexpected echo chunk");
            samples.push(t.elapsed());
        }
        samples.sort();
        let med = samples[samples.len() / 2];
        let p95 = samples[(samples.len() as f64 * 0.95) as usize];
        eprintln!(
            "BENCH quiet-echo n=100 median={med:?} p95={p95:?} max={:?}",
            samples[samples.len() - 1]
        );
        let _ = sess.kill();

        // Flood: `seq 1..=200000` with N draining consumers. The pty's
        // default ONLCR translates every `\n` to `\r\n` (+200_000 CR
        // bytes), so disable it explicitly and hold EVERY reader to the
        // exact LF stream, byte-for-byte (backlog + live frames).
        let mut expected: Vec<u8> = Vec::new();
        for i in 1..=200_000u32 {
            expected.extend_from_slice(format!("{i}\n").as_bytes());
        }
        for consumers in [1usize, 4usize] {
            let mut cmd = CommandBuilder::new("sh");
            cmd.arg("-c");
            cmd.arg("stty -onlcr; seq 1 200000");
            let sess = Arc::new(PtySession::spawn(cmd, 24, 80, 8 * 1024 * 1024).unwrap());
            let t = Instant::now();
            let mut handles = Vec::new();
            for _ in 0..consumers {
                let (_id, backlog, rx) = sess.subscribe();
                handles.push(std::thread::spawn(move || {
                    let mut data = backlog;
                    let mut frames = 0usize;
                    while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(30)) {
                        frames += 1;
                        data.extend_from_slice(&chunk);
                    }
                    (data, frames)
                }));
            }
            let mut results = Vec::new();
            for h in handles {
                results.push(h.join().unwrap());
            }
            let elapsed = t.elapsed();
            for (idx, (data, frames)) in results.iter().enumerate() {
                eprintln!(
                    "BENCH flood consumers={consumers} reader={idx} bytes={} frames={frames}",
                    data.len()
                );
                assert_eq!(
                    data.len(),
                    expected.len(),
                    "flood byte count mismatch for reader {idx} of {consumers}"
                );
                assert!(
                    data[..] == expected[..],
                    "flood bytes differ for reader {idx} of {consumers}"
                );
            }
            eprintln!(
                "BENCH flood consumers={consumers} bytes={} expected={} elapsed={elapsed:?} exact=true",
                results[0].0.len(),
                expected.len()
            );
        }
    }

    #[test]
    fn exit_code_observed_after_child_exits() {
        let mut cmd = CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("exit 3");
        let sess = PtySession::spawn(cmd, 24, 80, 4096).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(code) = sess.exit_code() {
                assert_eq!(code, 3);
                assert!(!sess.is_alive());
                return;
            }
            if Instant::now() > deadline {
                panic!("child never reported exit");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
