#![cfg(unix)]

//! P1 regression suite: one pane whose child stops reading must not stall
//! the shared connection, a peer pane, or the session transition — and
//! input admitted to a dying incarnation must never reach the replacement
//! session that reuses its name.
//!
//! Fixture children are small python3 programs (written into the test's
//! temp dir, run by the pane's own shell) that put the pty in raw mode
//! and either pause before reading, stop themselves mid-stream, or echo.
//! The daemon under test is private and in-process, exactly like
//! `backlog_hol`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use amber::daemon::{prepare_socket, Daemon};
use amber::manager::SessionManager;
use amber::pty::SuspendOrigin;
use amber::watchers::Watchers;
use amber_core::proto::{self, ControlMsg, Decoder, Frame};

const SCRIPT: &str = r#"
import os, sys, time, select, signal, tty

def set_raw():
    try:
        tty.setraw(0)
    except Exception:
        pass

def drain_until_idle():
    data = b""
    while True:
        r, _, _ = select.select([0], [], [], 1.5)
        if not r:
            break
        chunk = os.read(0, 65536)
        if not chunk:
            break
        data += chunk
    return data

def emit_result(data):
    sys.stdout.write("RESULT-BEGIN %d\n" % len(data))
    sys.stdout.flush()
    os.write(1, data)
    sys.stdout.write("\nRESULT-END\n")
    sys.stdout.flush()

def pause_and_drain():
    set_raw()
    print("READY %d" % os.getpid(), flush=True)
    time.sleep(float(sys.argv[2]))
    emit_result(drain_until_idle())
    time.sleep(60)

def stop_after():
    set_raw()
    print("READY %d" % os.getpid(), flush=True)
    data = b""
    while len(data) < 4096:
        chunk = os.read(0, 65536)
        if not chunk:
            break
        data += chunk
    print("STOPPED %d" % os.getpid(), flush=True)
    os.kill(os.getpid(), signal.SIGSTOP)
    data += drain_until_idle()
    emit_result(data)
    time.sleep(60)

def echo_loop():
    set_raw()
    print("READY %d" % os.getpid(), flush=True)
    while True:
        chunk = os.read(0, 65536)
        if not chunk:
            break
        os.write(1, chunk)

mode = sys.argv[1]
if mode == "pause":
    pause_and_drain()
elif mode == "stop":
    stop_after()
elif mode == "echo":
    echo_loop()
"#;

struct Harness {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    manager: Arc<SessionManager>,
}

fn start_harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("amberd.sock");
    let manager = Arc::new(SessionManager::new(dir.path()).unwrap());
    let watchers = Arc::new(Watchers::new());
    let listener = prepare_socket(&sock).unwrap();
    let daemon = Daemon::new(Arc::clone(&manager), Arc::clone(&watchers));
    std::thread::spawn(move || {
        let _ = daemon.serve(listener);
    });
    Harness { _dir: dir, sock, manager }
}

struct Conn {
    stream: UnixStream,
    dec: Decoder,
    buf: [u8; 65536],
    controls: Vec<ControlMsg>,
    data: HashMap<String, Vec<u8>>,
}

impl Conn {
    fn connect(sock: &Path) -> Self {
        let stream = UnixStream::connect(sock).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        Conn { stream, dec: Decoder::new(), buf: [0u8; 65536], controls: Vec::new(), data: HashMap::new() }
    }

    fn send_ctrl(&self, msg: ControlMsg) {
        let mut w = &self.stream;
        w.write_all(&proto::encode(&Frame::Control(msg))).unwrap();
        w.flush().unwrap();
    }

    fn send_data(&self, session: &str, bytes: &[u8]) {
        let mut w = &self.stream;
        w.write_all(&proto::encode(&Frame::Data {
            session: session.to_string(),
            bytes: bytes.to_vec(),
        }))
        .unwrap();
        w.flush().unwrap();
    }

    fn pump_until<F: Fn(&Conn) -> bool>(&mut self, timeout: Duration, pred: F) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if pred(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return pred(self);
            }
            match self.stream.read(&mut self.buf) {
                Ok(0) => return pred(self),
                Ok(n) => {
                    self.dec.feed(&self.buf[..n]);
                    while let Some(frame) = self.dec.next_frame().unwrap() {
                        match frame {
                            Frame::Data { session, bytes } => {
                                self.data.entry(session).or_default().extend_from_slice(&bytes);
                            }
                            Frame::Backlog { session, bytes } => {
                                self.data.entry(session).or_default().extend_from_slice(&bytes);
                            }
                            Frame::Control(msg) => self.controls.push(msg),
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => panic!("read failed: {e}"),
            }
        }
    }

    fn output(&self, session: &str) -> &[u8] {
        self.data.get(session).map(Vec::as_slice).unwrap_or(&[])
    }

    fn output_contains(&self, session: &str, needle: &[u8]) -> bool {
        let out = self.output(session);
        out.len() >= needle.len() && out.windows(needle.len()).any(|w| w == needle)
    }

    fn has_control<F: Fn(&ControlMsg) -> bool>(&self, pred: F) -> bool {
        self.controls.iter().any(pred)
    }
}

fn error_count(c: &Conn, needle: &str) -> usize {
    c.controls
        .iter()
        .filter(|m| matches!(m, ControlMsg::Error { msg } if msg.contains(needle)))
        .count()
}

fn created_count(c: &Conn, name: &str) -> usize {
    c.controls
        .iter()
        .filter(|m| matches!(m, ControlMsg::Created { name: n } if n == name))
        .count()
}

fn create_shell(h: &Harness, conn: &mut Conn, name: &str) {
    // Delta-based acknowledgement: a connection reused across creates
    // (kill + recreate under the same name) already holds the FIRST
    // incarnation's `Created` in its control log. Waiting for any
    // matching message would return instantly on that stale signal,
    // letting the test attach and type before the replacement session
    // exists — its input is then (correctly) refused as "no such
    // session" and the echo never comes. Count instead: only a
    // `Created` past the pre-send total proves THIS create landed.
    // The daemon writes `Created` only after the session is in the
    // manager table, so control ordering is the synchronization.
    let before = created_count(conn, name);
    conn.send_ctrl(ControlMsg::Create {
        name: name.to_string(),
        cwd: h._dir.path().to_string_lossy().into_owned(),
        kind: "shell".into(),
        title: None,
    });
    assert!(
        conn.pump_until(Duration::from_secs(8), |c| created_count(c, name) > before),
        "create of {name} never acknowledged; controls: {:?}",
        conn.controls
    );
}

fn attach(sock: &Path, name: &str) -> Conn {
    let c = Conn::connect(sock);
    c.send_ctrl(ControlMsg::Attach {
        name: name.to_string(),
        raw_client: false,
        preview: false,
        resume: None,
    });
    c
}

fn start_fixture(h: &Harness, conn: &mut Conn, name: &str, args: &str) {
    let script = h._dir.path().join("fixture.py");
    std::fs::write(&script, SCRIPT).unwrap();
    conn.send_data(name, format!("exec python3 '{}' {args}\n", script.display()).as_bytes());
    assert!(
        conn.pump_until(Duration::from_secs(10), |c| c.output_contains(name, b"READY ")),
        "fixture never became ready; output: {:?}",
        String::from_utf8_lossy(conn.output(name))
    );
}

/// Extract the payload between RESULT-BEGIN / RESULT-END markers.
fn result_payload(output: &[u8]) -> Option<Vec<u8>> {
    let begin = b"RESULT-BEGIN ";
    let start = output.windows(begin.len()).position(|w| w == begin)? + begin.len();
    let line_end = output[start..].iter().position(|&b| b == b'\n').map(|p| start + p)?;
    let len: usize = std::str::from_utf8(&output[start..line_end]).ok()?.trim().parse().ok()?;
    let data_start = line_end + 1;
    if output.len() < data_start + len {
        return None;
    }
    let data = &output[data_start..data_start + len];
    let tail = &output[data_start + len..];
    if tail.starts_with(b"\nRESULT-END") {
        Some(data.to_vec())
    } else {
        None
    }
}

fn pid_after(output: &[u8], marker: &[u8]) -> Option<i32> {
    let at = output.windows(marker.len()).position(|w| w == marker)? + marker.len();
    let digits: String = output[at..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .map(|&b| b as char)
        .collect();
    digits.parse().ok()
}

fn cleanup(h: &Harness) {
    for name in h.manager.names() {
        let _ = h.manager.remove(&name);
    }
}

#[test]
fn paused_pane_does_not_block_list_or_peer_echo() {
    let h = start_harness();
    let name = "amber-1-1-0-paused";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    start_fixture(&h, &mut conn, name, "pause 4");

    // One 128 KiB paste into a child that is not reading: the queue
    // worker blocks on the pty, the connection reader must not.
    conn.send_data(name, &vec![b'A'; 128 * 1024]);
    std::thread::sleep(Duration::from_millis(300));

    let started = Instant::now();
    conn.send_ctrl(ControlMsg::ListSessions);
    let answered = conn.pump_until(Duration::from_secs(5), |c| {
        c.has_control(|m| matches!(m, ControlMsg::SessionList { names } if names.iter().any(|n| n == name)))
    });
    assert!(answered, "ListSessions on the shared connection never answered");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "ListSessions took {:?} behind a paused pane (reader still blocking on write?)",
        started.elapsed()
    );

    // A peer pane on its own connection echoes promptly meanwhile.
    let peer = "amber-1-1-1-peer";
    let mut peer_ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut peer_ctl, peer);
    let mut peer_conn = attach(&h.sock, peer);
    let started = Instant::now();
    peer_conn.send_data(peer, b"echo PEER-ALIVE\n");
    assert!(
        peer_conn.pump_until(Duration::from_secs(5), |c| c.output_contains(peer, b"PEER-ALIVE")),
        "peer echo never arrived; output: {:?}",
        String::from_utf8_lossy(peer_conn.output(peer))
    );
    assert!(started.elapsed() < Duration::from_secs(2), "peer echo took {:?}", started.elapsed());

    cleanup(&h);
}

#[test]
fn two_senders_keep_frame_order() {
    let h = start_harness();
    let name = "amber-1-1-0-order";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut observer = attach(&h.sock, name);
    start_fixture(&h, &mut observer, name, "echo");

    let sender_b = Conn::connect(&h.sock);
    let mut expected: Vec<u8> = Vec::new();
    // Alternating senders, each frame confirmed echoed before the next
    // is admitted — so admission order is exactly send order, and the
    // FIFO must preserve it byte for byte.
    for i in 0..6usize {
        let mut frame = format!("FRAME-{i}-").into_bytes();
        frame.extend(std::iter::repeat_n(b'x', 120));
        frame.extend_from_slice(b"\n");
        if i == 3 {
            frame.extend(std::iter::repeat_n(b'y', 32 * 1024));
            frame.extend_from_slice(b"F3TAIL\n");
        }
        expected.extend_from_slice(&frame);
        if i % 2 == 0 {
            observer.send_data(name, &frame);
        } else {
            sender_b.send_data(name, &frame);
        }
        let want = expected.clone();
        assert!(
            observer.pump_until(Duration::from_secs(8), |c| {
                let out = c.output(name);
                out.len() >= want.len()
                    && out[out.len() - want.len()..] == want[..]
            }),
            "frame {i} not echoed in order; tail: {:?}",
            String::from_utf8_lossy(&observer.output(name)[observer.output(name).len().saturating_sub(200)..])
        );
    }
    cleanup(&h);
}

#[test]
fn overflow_has_explicit_outcome() {
    let h = start_harness();
    let name = "amber-1-1-0-overflow";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    start_fixture(&h, &mut conn, name, "pause 3");

    // 4 x 128 KiB = the 512 KiB per-pane trial limit, all admitted
    // while the child is paused.
    let mut expected: Vec<u8> = Vec::new();
    for fill in *b"ABCD" {
        let frame = vec![fill; 128 * 1024];
        expected.extend_from_slice(&frame);
        conn.send_data(name, &frame);
    }
    // One more frame cannot fit: explicit Error, no partial acceptance.
    conn.send_data(name, &vec![b'E'; 128 * 1024]);
    assert!(
        conn.pump_until(Duration::from_secs(8), |c| {
            c.has_control(|m| matches!(m, ControlMsg::Error { msg } if msg.contains("input queue full")))
        }),
        "no explicit overflow Error arrived; controls: {:?}",
        conn.controls
    );

    // After the child resumes it must receive exactly the accepted
    // bytes — the rejected 'E' frame contributes nothing.
    assert!(
        conn.pump_until(Duration::from_secs(15), |c| result_payload(c.output(name)).is_some()),
        "accepted bytes never drained; output len {}",
        conn.output(name).len()
    );
    let payload = result_payload(conn.output(name)).unwrap();
    assert_eq!(payload.len(), expected.len());
    assert_eq!(payload, expected, "drained bytes differ from the accepted sequence");
    cleanup(&h);
}

#[test]
fn partial_paste_is_never_retried() {
    let h = start_harness();
    let name = "amber-1-1-0-partial";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    start_fixture(&h, &mut conn, name, "stop");

    // Header the fixture reads before stopping itself.
    let header = vec![b'h'; 4096];
    conn.send_data(name, &header);
    assert!(
        conn.pump_until(Duration::from_secs(10), |c| c.output_contains(name, b"STOPPED ")),
        "fixture never stopped; output: {:?}",
        String::from_utf8_lossy(conn.output(name))
    );
    let pid = pid_after(conn.output(name), b"STOPPED ").expect("STOPPED pid");
    assert!(pid > 0);

    // 256 KiB into a stopped child: part lands in the pty buffer, the
    // worker blocks mid-frame. Resume the child and require the exact
    // frame exactly once (a resend of the written prefix would corrupt
    // the byte comparison).
    let mut frame: Vec<u8> = Vec::with_capacity(256 * 1024);
    for block in 0..64u8 {
        frame.extend(std::iter::repeat_n(b'P' + (block % 20), 4096));
    }
    assert_eq!(frame.len(), 256 * 1024);
    conn.send_data(name, &frame);
    std::thread::sleep(Duration::from_millis(400));
    let rc = unsafe { libc::kill(pid, libc::SIGCONT) };
    assert_eq!(rc, 0, "SIGCONT to fixture failed");

    assert!(
        conn.pump_until(Duration::from_secs(15), |c| result_payload(c.output(name)).is_some()),
        "fixture never drained after SIGCONT"
    );
    let payload = result_payload(conn.output(name)).unwrap();
    let mut expected = header;
    expected.extend_from_slice(&frame);
    assert_eq!(payload.len(), expected.len(), "byte count mismatch (loss or resend)");
    assert_eq!(payload, expected, "bytes differ: partial frame was resent or reordered");
    cleanup(&h);
}

#[test]
fn reused_name_never_receives_old_bytes() {
    let h = start_harness();
    let name = "amber-1-1-0-victim";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    start_fixture(&h, &mut conn, name, "pause 6");

    // Queue distinctive bytes behind a paused reader, then kill the
    // incarnation and recreate the same name from scratch.
    for _ in 0..4 {
        conn.send_data(name, &vec![b'Z'; 64 * 1024]);
    }
    std::thread::sleep(Duration::from_millis(300));
    conn.send_ctrl(ControlMsg::Kill { name: name.to_string() });
    let deadline = Instant::now() + Duration::from_secs(8);
    while h.manager.names().iter().any(|n| n == name) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!h.manager.names().iter().any(|n| n == name), "kill never took effect");

    create_shell(&h, &mut ctl, name);
    // The delta `Created` above already proves the replacement is in
    // the manager table; assert it once more against the table itself
    // so the attach + first keystrokes below can never race a spawn
    // that has not landed yet (that race is what lost the echo).
    let deadline = Instant::now() + Duration::from_secs(8);
    while !h.manager.names().iter().any(|n| n == name) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(h.manager.names().iter().any(|n| n == name), "recreated session never registered");
    let mut fresh = Conn::connect(&h.sock);
    fresh.send_ctrl(ControlMsg::Attach {
        name: name.to_string(),
        raw_client: false,
        preview: false,
        resume: None,
    });
    fresh.send_data(name, b"echo REUSED-ALIVE\n");
    assert!(
        fresh.pump_until(Duration::from_secs(8), |c| c.output_contains(name, b"REUSED-ALIVE")),
        "recreated session never echoed; output: {:?}",
        String::from_utf8_lossy(fresh.output(name))
    );
    // Give any (buggy) late delivery a chance to land, then prove the
    // old incarnation's queued bytes never crossed over.
    let _ = fresh.pump_until(Duration::from_millis(800), |_| false);
    let out = fresh.output(name);
    assert!(
        !out.windows(64).any(|w| w.iter().all(|&b| b == b'Z')),
        "old incarnation bytes leaked into the reused name"
    );
    cleanup(&h);
}

#[test]
fn late_outcome_is_reported_to_originating_connection() {
    let h = start_harness();
    let name = "amber-1-1-0-late";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    start_fixture(&h, &mut conn, name, "pause 6");

    // Queue distinctive bytes behind a paused reader. Admission
    // succeeds (tickets dropped by the daemon reader, as in real
    // keystroke traffic), so any terminal outcome can only reach
    // this connection if the daemon reports accepted-frame outcomes
    // asynchronously — the originating connection sends nothing more.
    for _ in 0..4 {
        conn.send_data(name, &vec![b'Z'; 64 * 1024]);
    }
    std::thread::sleep(Duration::from_millis(300));

    // Killing the incarnation from a second connection cancels the
    // queued suffix and fails/partials the in-flight frame. The
    // origin connection must learn that explicitly — an `Error`
    // naming its session — not silence.
    let killer = Conn::connect(&h.sock);
    killer.send_ctrl(ControlMsg::Kill { name: name.to_string() });
    assert!(
        conn.pump_until(Duration::from_secs(10), |c| {
            c.has_control(|m| matches!(m, ControlMsg::Error { msg }
                if msg.contains(&format!("input for session {name}"))
                    && (msg.contains("cancelled") || msg.contains("partially") || msg.contains("failed"))))
        }),
        "no late input-outcome Error arrived on the origin connection; controls: {:?}",
        conn.controls
    );
    cleanup(&h);
}

#[test]
fn stale_data_is_rejected_visibly_and_connection_carries_on() {
    let h = start_harness();
    let ghost = "amber-1-1-0-ghost";
    let mut conn = Conn::connect(&h.sock);

    // Data for a name that does not exist: refused before
    // acceptance, and the refusal must be explicit on THIS
    // connection — not stderr-only silence. The payload is
    // distinctive so any leak of refused bytes into a notice (or
    // the pane) fails loudly below.
    conn.send_data(ghost, b"SECRET-PAYLOAD-12345\n");
    assert!(
        conn.pump_until(Duration::from_secs(8), |c| {
            c.has_control(|m| matches!(m, ControlMsg::Error { msg }
                if msg.contains(&format!("input for session {ghost} rejected:"))
                    && msg.contains("no such session")))
        }),
        "no explicit stale-session rejection arrived; controls: {:?}",
        conn.controls
    );

    // Historical carry-on: stale Data sent alongside other control
    // ops must not tear the connection down — a ListSessions on the
    // same connection is still answered.
    conn.send_ctrl(ControlMsg::ListSessions);
    assert!(
        conn.pump_until(Duration::from_secs(5), |c| {
            c.has_control(|m| matches!(m, ControlMsg::SessionList { .. }))
        }),
        "connection did not carry on after stale Data; controls: {:?}",
        conn.controls
    );

    // Repeated keystrokes at the dead name coalesce to the one
    // notice already delivered — no per-keystroke Error stream.
    for _ in 0..5 {
        conn.send_data(ghost, b"x");
    }
    let _ = conn.pump_until(Duration::from_millis(700), |_| false);
    assert_eq!(
        error_count(&conn, &format!("input for session {ghost} rejected:")),
        1,
        "stale rejection was not coalesced: {:?}",
        conn.controls
    );
    assert!(
        !conn.controls.iter().any(|m| matches!(m, ControlMsg::Error { msg }
            if msg.contains("SECRET-PAYLOAD"))),
        "refused input bytes leaked into a notice: {:?}",
        conn.controls
    );
    cleanup(&h);
}

#[test]
fn pending_and_manual_suspend_rejections_are_visible_and_coalesced() {
    let h = start_harness();
    let name = "amber-1-1-0-phases";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    let session = h.manager.session(name).expect("session registered");

    // Fake-agent fixture (as in socket.rs): the pty keeps running
    // this shell, but the persisted metadata says Claude and the
    // supervisor phase is `claude`, set BEFORE the pressure claim
    // below. Admission's focus-resume then treats a pressure park
    // as a pending agent suspension — resume queued, origin kept,
    // input refused during the transition — instead of bailing
    // `resume applies only to agent sessions` for a shell pane.
    {
        let store = amber_core::state::StateStore::new(h._dir.path());
        let mut meta = store.read_session(name).unwrap().expect("session metadata");
        meta.kind = amber_core::state::SessionKind::Claude;
        store.write_session(&meta).unwrap();
    }
    session.set_run_state(Some("claude".into()));

    // Pending phase: a pressure park has been claimed but the
    // supervisor has not confirmed `suspended` yet. Admission must
    // refuse whole — and now say so on this connection instead of
    // vanishing into the daemon log.
    assert!(session.claim_suspend(SuspendOrigin::Pressure).is_ok());
    conn.send_data(name, b"PRESSURE-PHASE-MARKER\n");
    assert!(
        conn.pump_until(Duration::from_secs(8), |c| {
            c.has_control(|m| matches!(m, ControlMsg::Error { msg }
                if msg.contains(&format!("input for session {name} rejected:"))
                    && msg.contains("input refused during suspend transition")))
        }),
        "no explicit pending-phase rejection arrived; controls: {:?}",
        conn.controls
    );
    let _ = conn.pump_until(Duration::from_millis(600), |_| false);
    assert!(
        !conn.output_contains(name, b"PRESSURE-PHASE-MARKER"),
        "phase-refused bytes reached the pane"
    );

    // The phase clears: input flows again (an accepted frame also
    // resets rejection coalescing for this session).
    session.clear_suspend_origin();
    conn.send_data(name, b"echo PHASE-ALIVE\n");
    assert!(
        conn.pump_until(Duration::from_secs(8), |c| c.output_contains(name, b"PHASE-ALIVE")),
        "input after the phase cleared never echoed; output: {:?}",
        String::from_utf8_lossy(conn.output(name))
    );

    // Manual suspension: refused whole, and a burst of keystrokes
    // aimed at the frozen pane yields ONE visible notice.
    assert!(session.claim_suspend(SuspendOrigin::Manual).is_ok());
    for _ in 0..4 {
        conn.send_data(name, b"MANUAL-MARKER\n");
    }
    assert!(
        conn.pump_until(Duration::from_secs(8), |c| {
            c.has_control(|m| matches!(m, ControlMsg::Error { msg }
                if msg.contains(&format!("input for session {name} rejected:"))
                    && msg.contains("manually suspended")))
        }),
        "no explicit manual-suspend rejection arrived; controls: {:?}",
        conn.controls
    );
    let _ = conn.pump_until(Duration::from_millis(700), |_| false);
    assert_eq!(
        error_count(&conn, "manually suspended"),
        1,
        "manual-suspend rejection was not coalesced: {:?}",
        conn.controls
    );
    assert!(
        !conn.output_contains(name, b"MANUAL-MARKER"),
        "manually refused bytes reached the pane"
    );
    session.clear_suspend_origin();
    cleanup(&h);
}

#[test]
fn reporting_overflow_is_one_explicit_notice() {
    let h = start_harness();
    let mut conn = Conn::connect(&h.sock);

    // Distinct stale names (nothing coalesces) at a rate the
    // bounded reporting channel (128) plus the socket buffer
    // cannot all absorb while this client deliberately does not
    // read: excess reports must come back as an explicit overflow
    // summary, never silent drops.
    for i in 0..4000 {
        conn.send_data(&format!("overflow-probe-{i:04}-xxxxxxxxxxxxxxxx"), b"k");
    }
    assert!(
        conn.pump_until(Duration::from_secs(20), |c| {
            c.has_control(|m| matches!(m, ControlMsg::Error { msg }
                if msg.contains("reporting overflow")))
        }),
        "no explicit overflow notice arrived; controls received: {}",
        conn.controls.len()
    );
    // The summary is one notice per overflow episode, not one per
    // dropped report.
    let _ = conn.pump_until(Duration::from_millis(700), |_| false);
    let overflows = error_count(&conn, "reporting overflow");
    assert!(
        (1..=3).contains(&overflows),
        "expected a small number of overflow summaries, got {overflows}: {:?}",
        &conn.controls[conn.controls.len().saturating_sub(5)..]
    );
    assert!(
        conn.controls.len() < 4000,
        "reporting degenerated into one Error per refused frame"
    );
    cleanup(&h);
}

#[test]
fn disconnect_with_pending_ticket_teardown_is_clean() {
    let h = start_harness();
    let name = "amber-1-1-0-teardown";
    let mut ctl = Conn::connect(&h.sock);
    create_shell(&h, &mut ctl, name);
    let mut conn = attach(&h.sock, name);
    start_fixture(&h, &mut conn, name, "pause 6");

    // Admitted input whose tickets stay pending behind the paused
    // reader; the originating connection then vanishes outright.
    for _ in 0..4 {
        conn.send_data(name, &vec![b'Z'; 64 * 1024]);
    }
    std::thread::sleep(Duration::from_millis(300));
    drop(conn);

    // Killing the incarnation finishes those pending tickets. Their
    // watcher closures must neither pin the dead connection's
    // writer nor wedge teardown: the session goes away and a fresh
    // connection answers controls promptly.
    ctl.send_ctrl(ControlMsg::Kill { name: name.to_string() });
    let deadline = Instant::now() + Duration::from_secs(8);
    while h.manager.names().iter().any(|n| n == name) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!h.manager.names().iter().any(|n| n == name), "kill never took effect");

    let mut probe = Conn::connect(&h.sock);
    probe.send_ctrl(ControlMsg::ListSessions);
    assert!(
        probe.pump_until(Duration::from_secs(5), |c| {
            c.has_control(|m| matches!(m, ControlMsg::SessionList { .. }))
        }),
        "daemon unresponsive after pending-ticket teardown; controls: {:?}",
        probe.controls
    );
    cleanup(&h);
}
