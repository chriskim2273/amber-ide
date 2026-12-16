//! The local transport server: accepts connections, speaks the `amber_core::proto`
//! wire protocol, and dispatches to the [`SessionManager`].

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use amber_core::proto::{self, validate_pi_command, ControlMsg, Decoded, Decoder, Frame};
#[cfg(test)]
use amber_core::proto::PiCommand;
use amber_core::state::SessionKind;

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

/// Shared handle to a connection's write half — both the control-reply path
/// and a per-attach output-forwarder thread write to it, so it must be
/// mutex-guarded.
type SharedWriter = Arc<Mutex<LocalWriter>>;

/// Subscriptions this connection holds: `(session name, session, sub id)`.
/// Released on `Detach` and when the connection ends, so a vanished client
/// never leaves a subscriber (and its forwarder thread) behind on an idle
/// session.
type Subscriptions = Vec<(String, Arc<PtySession>, u64)>;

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
}

impl Daemon {
    pub fn new(manager: Arc<SessionManager>, watchers: Arc<crate::watchers::Watchers>) -> Self {
        Daemon {
            manager,
            watchers,
            pi_bridges: Arc::new(crate::pi_bridge::PiBridges::new()),
            usage: crate::usage::UsageCache::new(),
        }
    }

    /// Attach the usage poller's cache (the daemon's only quota source).
    pub fn with_usage(mut self, cache: Arc<crate::usage::UsageCache>) -> Self {
        self.usage = cache;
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
                    thread::spawn(move || {
                        if let Err(e) = handle_connection(manager, watchers, usage, pi_bridges, stream) {
                            eprintln!("amber daemon: connection error: {e}");
                        }
                    });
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
    let bytes = proto::encode(frame);
    let mut w = writer.lock().unwrap();
    let res = write_bounded(&mut *w, &bytes, CLIENT_WRITE_TIMEOUT);
    if let Err(e) = res {
        let who = match frame {
            Frame::Data { session, .. } | Frame::Backlog { session, .. } => {
                format!(" (session {session})")
            }
            Frame::Control(_) => String::new(),
        };
        eprintln!("amber daemon: dropping client{who}: write failed: {e}");
        let _ = w.shutdown();
        return Err(e.into());
    }
    Ok(())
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
}

/// Per-connection loop: decode frames from the read half, dispatch each one,
/// and reply/forward via the shared write half.
fn handle_connection(
    manager: Arc<SessionManager>,
    watchers: Arc<crate::watchers::Watchers>,
    usage: Arc<crate::usage::UsageCache>,
    pi_bridges: Arc<crate::pi_bridge::PiBridges>,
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
    let deps = ConnectionDeps {
        manager: &manager,
        watchers: &watchers,
        usage: &usage,
        pi_bridges: &pi_bridges,
    };
    let result = connection_loop(
        deps,
        &writer,
        read_half,
        &mut subscriptions,
        &mut pi_registration,
        &search_epoch,
    );
    search_epoch.fetch_add(1, Ordering::Relaxed);
    // However the connection ended, release every subscription it held.
    for (_, sess, id) in subscriptions {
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
) -> anyhow::Result<()> {
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];

    loop {
        while let Some(decoded) = decoder.next_decoded()? {
            match decoded {
                Decoded::Frame(frame) => {
                    handle_frame(
                        deps, writer, frame, subscriptions, pi_registration, search_epoch,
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
) {
    match frame {
        Frame::Control(msg) => {
            handle_control(
                deps, writer, msg, subscriptions, pi_registration, search_epoch,
            )
        }
        Frame::Data { session, bytes } => {
            // Input from the client: forward to the child's stdin. A stale
            // session name is not fatal to the connection — log and carry on.
            if let Err(e) = deps.manager.write(&session, &bytes) {
                eprintln!("amber daemon: write to session {session} failed: {e}");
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
            subscriptions.retain(|(sess_name, prev, id)| {
                if *sess_name == name {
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
            subscriptions.push((name.clone(), Arc::clone(&sess), sub.id));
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
                if write_frame(writer, &announce).is_err() {
                    sess.unsubscribe(sub.id);
                    return;
                }
            }
            let writer = Arc::clone(writer);
            // `sess` moves into the forwarder so it can report the exit code.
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
                    if write_frame(&writer, &frame).is_err() {
                        sess.unsubscribe(sub.id);
                        return;
                    }
                }
                let rx = sub.rx;
                while let Ok(chunk) = rx.recv() {
                    let frame = Frame::Data { session: name.clone(), bytes: chunk };
                    if write_frame(&writer, &frame).is_err() {
                        return;
                    }
                }
                // Channel closed: either the child exited (the pty reader
                // clears all subscribers) or this subscriber was pruned as a
                // laggard. If the child is gone, tell the client the pane
                // ended. The exit code is recorded by a separate waiter
                // thread, so give it a moment to land.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    if let Some(code) = sess.exit_code() {
                        let _ = write_frame(
                            &writer,
                            &Frame::Control(ControlMsg::Exit { name, code }),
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
            let token = search_epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            thread::spawn(move || {
                let cancelled = || search_epoch.load(Ordering::Relaxed) != token;
                let reply = match manager.search_scrollback_cancellable(&query, &names, limit, &cancelled) {
                    Ok(Some(results)) => Some(ControlMsg::SearchResults { request_id, query, results }),
                    Ok(None) => None,
                    Err(error) => Some(ControlMsg::Error { msg: error.to_string() }),
                };
                if let Some(reply) = reply {
                    let _ = write_frame(&writer, &Frame::Control(reply));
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
            // Release this connection's subscriptions to that session; the
            // forwarder thread exits once its channel drains.
            subscriptions.retain(|(sess_name, sess, id)| {
                if *sess_name == name {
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
            subscriptions.retain(|(sess_name, sess, id)| {
                if *sess_name == from {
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

    #[test]
    fn write_bounded_retries_would_block_before_deadline() {
        let mut writer = WouldBlockThenWrite { remaining_blocks: 3, writes: 0 };

        write_bounded(&mut writer, b"frame", std::time::Duration::from_secs(1)).unwrap();

        assert_eq!(writer.writes, 4);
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
