//! Slice 1 exit test: a raw client round-trips Create -> Attach -> input ->
//! output over the real unix socket, using amber_core::proto directly (no CLI).

use amber::daemon::Daemon;
use amber::manager::SessionManager;
use amber::pty::SuspendOrigin;
use amber::transport::{self, LocalStream};
use amber::watchers::Watchers;
use amber_core::proto::{self, ControlMsg, Decoder, Frame};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Spin up a Daemon on a temp socket + temp state root, serving on a
/// background thread. Returns the socket path (temp dirs kept alive via the
/// returned guards).
fn start_daemon() -> (PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    std::fs::create_dir_all(&root).unwrap();
    let socket_path = dir.path().join("amberd.sock");

    let manager = Arc::new(SessionManager::new(&root).unwrap());
    let listener = transport::bind(&socket_path).unwrap();
    let daemon = Daemon::new(manager, std::sync::Arc::new(Watchers::new()));
    thread::spawn(move || {
        let _ = daemon.serve(listener);
    });

    (socket_path, dir)
}

/// Like [`start_daemon`], but also hands back the manager so tests can seed
/// scrollback rings and flip persisted metadata directly.
fn start_daemon_with_manager() -> (PathBuf, Arc<SessionManager>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    std::fs::create_dir_all(&root).unwrap();
    let socket_path = dir.path().join("amberd.sock");

    let manager = Arc::new(SessionManager::new(&root).unwrap());
    let listener = transport::bind(&socket_path).unwrap();
    let daemon = Daemon::new(Arc::clone(&manager), Arc::new(Watchers::new()));
    thread::spawn(move || {
        let _ = daemon.serve(listener);
    });

    (socket_path, manager, dir)
}

/// Rewrite a session's persisted kind to `claude`. Tests cannot spawn a real
/// claude-kind session (its pty would run `current_exe() run <name>` — i.e.
/// this test binary), so they spawn a shell and flip the metadata the daemon
/// consults on Attach.
fn flip_kind_to_claude(state_root: &Path, name: &str) {
    let store = amber_core::state::StateStore::new(state_root);
    let mut meta = store.read_session(name).unwrap().unwrap();
    meta.kind = amber_core::state::SessionKind::Claude;
    store.write_session(&meta).unwrap();
}

fn mark_resume_as_claude(state_root: &Path, name: &str) {
    let store = amber_core::state::StateStore::new(state_root);
    let mut meta = store.read_session(name).unwrap().unwrap();
    meta.resume_as_claude = true;
    store.write_session(&meta).unwrap();
}

/// Accumulate Data-frame bytes from `stream` until `pred(acc)` matches, or
/// panic after `timeout`. Returns everything accumulated.
fn read_data_until<F: Fn(&[u8]) -> bool>(
    stream: &mut LocalStream,
    decoder: &mut Decoder,
    pred: F,
    timeout: Duration,
) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut acc = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        while let Some(frame) = decoder.next_frame().unwrap() {
            if let Frame::Data { bytes, .. } = frame {
                acc.extend_from_slice(&bytes);
            }
        }
        if pred(&acc) {
            return acc;
        }
        if Instant::now() > deadline {
            panic!(
                "timed out waiting for expected data; got {:?}",
                String::from_utf8_lossy(&acc)
            );
        }
        match stream.read_with_timeout(&mut buf, Duration::from_millis(100)) {
            Ok(0) => panic!("daemon closed the connection unexpectedly"),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => panic!("read error: {e}"),
        }
    }
}

fn connect_with_retry(path: &Path) -> LocalStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match transport::connect(path) {
            Ok(s) => return s,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("could not connect to daemon socket: {e}"),
        }
    }
}

fn send(stream: &mut LocalStream, frame: &Frame) {
    stream.write_all(&proto::encode(frame)).unwrap();
}

#[cfg(unix)]
fn prepare_trapped_agent(manager: &SessionManager, state_root: &Path, name: &str) {
    manager
        .create(name, "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    // One line, run left to right: `stty -echo` first, then both traps,
    // and only then the ready marker (`&&` throughout, so a failed
    // stty/trap prints no marker and the poll below times out). Every
    // marker is split by '' concatenation, so the typed line — echoed
    // by the tty/readline until stty runs, however slow shell startup
    // is under load — never contains a contiguous marker. The ready
    // marker in scrollback can therefore only come from the executed
    // echo, after both traps are installed; the signal markers likewise
    // can only appear when a trap actually fires.
    manager
        .write(
            name,
            b"stty -echo && trap 'echo SOCKET_''SUSPEND_SIGNAL' USR1 && trap 'echo SOCKET_''RESUME_SIGNAL' USR2 && echo TRAPS_''READY\n",
        )
        .unwrap();
    let session = manager.session(name).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session
        .scrollback()
        .windows(b"TRAPS_READY".len())
        .any(|w| w == b"TRAPS_READY")
    {
        assert!(Instant::now() < deadline, "shell never installed signal traps");
        thread::sleep(Duration::from_millis(10));
    }
    flip_kind_to_claude(state_root, name);
    // These socket fixtures model a supervisor that has already parked. The
    // fake shell cannot report phase changes back to the daemon, so tests must
    // assert the observable resume signal rather than a pre-seeded "claude"
    // value that would make Focus look successful without proving anything.
    session.set_run_state(Some("suspended".into()));
}

#[cfg(windows)]
fn prepare_trapped_agent(
    manager: &SessionManager,
    state_root: &Path,
    socket_path: &Path,
    name: &str,
) -> (LocalStream, Decoder) {
    manager
        .create(name, state_root, amber_core::state::SessionKind::Shell)
        .unwrap();
    flip_kind_to_claude(state_root, name);
    manager
        .session(name)
        .unwrap()
        .set_run_state(Some("suspended".into()));
    let mut supervisor = connect_with_retry(socket_path);
    let mut decoder = Decoder::new();
    send(
        &mut supervisor,
        &Frame::Control(ControlMsg::SupervisorHello { name: name.into() }),
    );
    // A following request is processed only after SupervisorHello registered
    // this connection, so its reply is the registration barrier.
    send(&mut supervisor, &Frame::Control(ControlMsg::ListSessions));
    read_frame_until(
        &mut supervisor,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    (supervisor, decoder)
}

/// Pull frames from `stream` (via `decoder`) until `pred` matches one, or
/// panic after `timeout`.
fn read_frame_until<F: Fn(&Frame) -> bool>(
    stream: &mut LocalStream,
    decoder: &mut Decoder,
    pred: F,
    timeout: Duration,
) -> Frame {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 8192];
    loop {
        while let Some(frame) = decoder.next_frame().unwrap() {
            if pred(&frame) {
                return frame;
            }
        }
        if Instant::now() > deadline {
            panic!("timed out waiting for expected frame");
        }
        match stream.read_with_timeout(&mut buf, Duration::from_millis(100)) {
            Ok(0) => panic!("daemon closed the connection unexpectedly"),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => panic!("read error: {e}"),
        }
    }
}

#[test]
fn scrollback_search_returns_sanitized_hits_and_keeps_control_flowing() {
    let (socket_path, manager, _guard) = start_daemon_with_manager();
    manager
        .create("searchable", std::env::temp_dir(), amber_core::state::SessionKind::Shell)
        .unwrap();
    #[cfg(unix)]
    let (input, emitted): (&[u8], &[u8]) = (
        b"printf '\\033[31mUNIQUE_NEEDLE\\033[0m\\n'\n",
        b"\x1b[31mUNIQUE_NEEDLE",
    );
    #[cfg(windows)]
    let (input, emitted): (&[u8], &[u8]) = (b"echo UNIQUE_NEEDLE\r\n", b"UNIQUE_NEEDLE");
    manager.write("searchable", input).unwrap();
    let session = manager.session("searchable").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session
        .scrollback()
        .windows(emitted.len())
        .any(|window| window == emitted)
    {
        assert!(Instant::now() < deadline, "shell never produced searchable output");
        thread::sleep(Duration::from_millis(10));
    }

    let mut stream = connect_with_retry(&socket_path);
    send(&mut stream, &Frame::Control(ControlMsg::SearchScrollback {
        request_id: 41,
        query: "unique_needle".into(),
        names: vec!["searchable".into()],
        limit: 10,
    }));
    // This request shares the same socket and is sent immediately behind the
    // search. Both must complete; search work itself runs on a worker thread.
    send(&mut stream, &Frame::Control(ControlMsg::ListSessionsDetailed));

    let mut decoder = Decoder::new();
    let search = read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::SearchResults { request_id: 41, .. })),
        Duration::from_secs(5),
    );
    let Frame::Control(ControlMsg::SearchResults { results, .. }) = search else {
        unreachable!()
    };
    assert!(
        results.iter().any(|hit| hit.name == "searchable"
            && hit.preview.contains("UNIQUE_NEEDLE")
            && !hit.preview.contains("[31m")),
        "unexpected search results: {results:?}"
    );

    // The helper above may have consumed the first listing while waiting for
    // the worker's result (arrival order is intentionally unconstrained). A
    // fresh request proves the same connection remained responsive.
    send(&mut stream, &Frame::Control(ControlMsg::ListSessionsDetailed));
    let sessions = read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Sessions { .. })),
        Duration::from_secs(5),
    );
    assert!(matches!(sessions, Frame::Control(ControlMsg::Sessions { .. })));
}

#[test]
fn disconnecting_client_releases_its_subscription() {
    // A client that attaches and then drops its connection must not leave a
    // subscriber (and its blocked forwarder) behind on an idle session.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    std::fs::create_dir_all(&root).unwrap();
    let socket_path = dir.path().join("amberd.sock");

    let manager = Arc::new(SessionManager::new(&root).unwrap());
    let listener = transport::bind(&socket_path).unwrap();
    let daemon = Daemon::new(Arc::clone(&manager), std::sync::Arc::new(Watchers::new()));
    thread::spawn(move || {
        let _ = daemon.serve(listener);
    });

    // `cat` idles forever: no output, so nothing ever prunes a dead sender.
    manager
        .create("idle", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    let sess = manager.session("idle").unwrap();

    let mut stream = connect_with_retry(&socket_path);
    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "idle".into(), raw_client: false, preview: false, resume: None }));

    let deadline = Instant::now() + Duration::from_secs(5);
    while sess.subscriber_count() != 1 {
        assert!(Instant::now() < deadline, "attach never registered a subscriber");
        thread::sleep(Duration::from_millis(20));
    }

    drop(stream); // client goes away with NO further session output

    let deadline = Instant::now() + Duration::from_secs(5);
    while sess.subscriber_count() != 0 {
        assert!(
            Instant::now() < deadline,
            "subscription leaked after client disconnect"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn reattach_replaces_subscription_not_stacks_it() {
    // A re-Attach on the SAME connection (reconnect resubscribe / pane remount)
    // must REPLACE the prior subscription, not add a second — else every pty
    // byte is delivered twice and reads as duplicated input.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    std::fs::create_dir_all(&root).unwrap();
    let socket_path = dir.path().join("amberd.sock");

    let manager = Arc::new(SessionManager::new(&root).unwrap());
    let listener = transport::bind(&socket_path).unwrap();
    let daemon = Daemon::new(Arc::clone(&manager), std::sync::Arc::new(Watchers::new()));
    thread::spawn(move || {
        let _ = daemon.serve(listener);
    });

    manager
        .create("idle", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    let sess = manager.session("idle").unwrap();

    let mut stream = connect_with_retry(&socket_path);
    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "idle".into(), raw_client: false, preview: false, resume: None }));

    let deadline = Instant::now() + Duration::from_secs(5);
    while sess.subscriber_count() != 1 {
        assert!(Instant::now() < deadline, "first attach never subscribed");
        thread::sleep(Duration::from_millis(20));
    }

    // Re-Attach on the same connection; the count must never stack to 2.
    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "idle".into(), raw_client: false, preview: false, resume: None }));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        assert!(
            sess.subscriber_count() <= 1,
            "re-attach stacked a duplicate subscriber ({})",
            sess.subscriber_count()
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(sess.subscriber_count(), 1, "exactly one subscription after re-attach");
    drop(stream);
}

#[test]
fn socket_roundtrip_create_attach_write_read() {
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "s".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { name }) if name == "s"),
        Duration::from_secs(5),
    );

    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "s".into(), raw_client: false, preview: false, resume: None }));
    send(
        &mut stream,
        &Frame::Data {
            session: "s".into(),
            bytes: b"echo SOCKET_RT_OK\n".to_vec(),
        },
    );

    read_data_until(
        &mut stream,
        &mut decoder,
        |bytes| bytes.windows(12).any(|window| window == b"SOCKET_RT_OK"),
        Duration::from_secs(5),
    );
}

#[test]
fn title_bearing_create_emits_created_then_title_ack() {
    let (socket_path, dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "title-create".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: Some("  Build  ".into()),
        }),
    );
    let first = read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );
    assert!(matches!(
        first,
        Frame::Control(ControlMsg::Created { name }) if name == "title-create"
    ));
    let second = read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::TitleSet { .. })),
        Duration::from_secs(5),
    );
    assert!(matches!(
        second,
        Frame::Control(ControlMsg::TitleSet { name, title })
            if name == "title-create" && title.as_deref() == Some("Build")
    ));
    let stored = amber_core::state::StateStore::new(dir.path().join("state"))
        .read_session("title-create")
        .unwrap()
        .unwrap();
    assert_eq!(stored.title.as_deref(), Some("Build"));
}

#[test]
fn set_title_persists_and_replies_with_matching_ack_and_delta() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    manager
        .create("title-pane", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::WatchSessions));
    read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Sessions { .. })),
        Duration::from_secs(5),
    );

    send(
        &mut stream,
        &Frame::Control(ControlMsg::SetTitle {
            name: "title-pane".into(),
            title: Some("  Build monitor  ".into()),
        }),
    );
    let mut ack = false;
    let mut delta = false;
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && (!ack || !delta) {
        while let Some(frame) = decoder.next_frame().unwrap() {
            match frame {
                Frame::Control(ControlMsg::TitleSet { name, title }) => {
                    assert_eq!(name, "title-pane");
                    assert_eq!(title.as_deref(), Some("Build monitor"));
                    ack = true;
                }
                Frame::Control(ControlMsg::SessionsChanged { added, removed }) => {
                    assert!(removed.is_empty());
                    let info = added.iter().find(|info| info.name == "title-pane");
                    assert_eq!(info.and_then(|info| info.title.as_deref()), Some("Build monitor"));
                    delta = true;
                }
                _ => {}
            }
        }
        if ack && delta {
            break;
        }
        match stream.read_with_timeout(&mut buf, Duration::from_millis(100)) {
            Ok(0) => panic!("daemon closed the connection unexpectedly"),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => panic!("read error: {error}"),
        }
    }
    assert!(ack, "daemon did not send a matching TitleSet acknowledgement");
    assert!(delta, "daemon did not broadcast the authoritative title");
    let stored = amber_core::state::StateStore::new(dir.path().join("state"))
        .read_session("title-pane")
        .unwrap()
        .unwrap();
    assert_eq!(stored.title.as_deref(), Some("Build monitor"));
}

#[test]
fn set_protected_persists_and_broadcasts_authoritative_delta() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    manager
        .create("guarded-pane", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::WatchSessions));
    read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Sessions { .. })),
        Duration::from_secs(5),
    );

    send(
        &mut stream,
        &Frame::Control(ControlMsg::SetProtected {
            name: "guarded-pane".into(),
            protected: true,
        }),
    );
    let mut delta = false;
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !delta {
        while let Some(frame) = decoder.next_frame().unwrap() {
            if let Frame::Control(ControlMsg::SessionsChanged { added, removed }) = frame {
                assert!(removed.is_empty());
                delta |= added.iter().any(|info| info.name == "guarded-pane" && info.protected);
            }
        }
        if delta {
            break;
        }
        match stream.read_with_timeout(&mut buf, Duration::from_millis(100)) {
            Ok(0) => panic!("daemon closed the connection unexpectedly"),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => panic!("read error: {error}"),
        }
    }
    assert!(delta, "daemon did not broadcast the authoritative protection");
    let stored = amber_core::state::StateStore::new(dir.path().join("state"))
        .read_session("guarded-pane")
        .unwrap()
        .unwrap();
    assert!(stored.protected);

    send(
        &mut stream,
        &Frame::Control(ControlMsg::SetProtected {
            name: "missing-pane".into(),
            protected: true,
        }),
    );
    let error = read_frame_until(
        &mut stream,
        &mut decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Error { .. })),
        Duration::from_secs(5),
    );
    assert!(
        matches!(error, Frame::Control(ControlMsg::Error { msg }) if msg.contains("missing-pane")),
        "unknown sessions must be refused, not silently skipped",
    );
}

#[test]
fn resolving_a_pause_tells_every_client_and_refuses_what_makes_no_sense() {
    let (socket_path, manager, _dir) = start_daemon_with_manager();
    let kind = amber_core::state::SessionKind::Shell;
    let session = manager.create("paused-pane", "/tmp", kind).unwrap();
    let info = amber_core::proto::PauseInfo {
        since: 1,
        grew_kb: 1,
        over_ms: 1,
        current_kb: 1,
        biggest: None,
        can_freeze: false,
        auto_resume: true,
    };
    session.pause_with(info, || Ok(())).unwrap();

    let mut watcher = connect_with_retry(&socket_path);
    let mut watched = Decoder::new();
    send(&mut watcher, &Frame::Control(ControlMsg::WatchSessions));
    let is_paused = |frame: &Frame, expected: bool| match frame {
        Frame::Control(
            ControlMsg::Sessions { sessions }
            | ControlMsg::SessionsChanged { added: sessions, .. },
        ) => sessions.iter().any(|s| s.name == "paused-pane" && s.paused.is_some() == expected),
        _ => false,
    };
    let patience = Duration::from_secs(5);
    read_frame_until(&mut watcher, &mut watched, |frame| is_paused(frame, true), patience);

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    let mut resolve = |action| {
        let name = "paused-pane".to_string();
        send(&mut stream, &Frame::Control(ControlMsg::ResolvePause { name, action, since: 1 }));
    };
    resolve(amber_core::proto::PauseAction::Freeze);
    resolve(amber_core::proto::PauseAction::Continue);
    resolve(amber_core::proto::PauseAction::Continue);
    read_frame_until(&mut watcher, &mut watched, |frame| is_paused(frame, false), patience);
    for expected in ["only an agent", "session is not paused: paused-pane"] {
        let error = read_frame_until(
            &mut stream,
            &mut decoder,
            |frame| matches!(frame, Frame::Control(ControlMsg::Error { .. })),
            patience,
        );
        assert!(
            matches!(&error, Frame::Control(ControlMsg::Error { msg }) if msg.contains(expected)),
            "{error:?}",
        );
    }
}

#[test]
fn socket_create_pi_reports_pi_session_kind() {
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::Create {
        name: "pi-pane".into(), cwd: "/tmp".into(), kind: "pi".into(), title: None,
    }));
    read_frame_until(&mut stream, &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { name }) if name == "pi-pane"),
        Duration::from_secs(5));

    send(&mut stream, &Frame::Control(ControlMsg::ListSessionsDetailed));
    let frame = read_frame_until(&mut stream, &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Sessions { .. })), Duration::from_secs(5));
    let Frame::Control(ControlMsg::Sessions { sessions }) = frame else { unreachable!() };
    assert_eq!(sessions.iter().find(|session| session.name == "pi-pane")
        .map(|session| session.kind.as_str()), Some("pi"));
}

#[test]
fn cli_pi_extension_repair_fails_when_the_destination_is_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("not-a-directory");
    std::fs::write(&blocked, "file blocks extension directory").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "install-pi-extension"])
        .env("HOME", dir.path())
        .env("PI_CODING_AGENT_DIR", &blocked)
        .output()
        .unwrap();

    assert!(!out.status.success(), "repair falsely succeeded: {out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("installed"));
}

#[test]
fn snapshot_control_flushes_scrollback_and_acks() {
    let (socket_path, dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "snap".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );

    send(&mut stream, &Frame::Control(ControlMsg::Snapshot));
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SnapshotOk)),
        Duration::from_secs(5),
    );

    // The ack must mean the flush actually happened.
    let scrollback = dir.path().join("state/scrollback/snap.bin");
    assert!(scrollback.exists(), "snapshot did not write {scrollback:?}");
}

#[test]
fn agent_hook_captures_one_session_and_acks_only_after_it_lands() {
    let (socket_path, dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "hooked".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );

    // No periodic snapshot exists in this test: the hook alone must capture
    // the session and write the health proof before it acks.
    send(&mut stream, &Frame::Control(ControlMsg::AgentHook { name: "hooked".into() }));
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SnapshotOk)),
        Duration::from_secs(5),
    );
    let health = std::fs::read_to_string(dir.path().join("state/snapshot-health.json"))
        .expect("agent hook must write snapshot health");
    assert!(health.contains("\"hooked\""), "health must name the session: {health}");

    // An unknown session is an explicit error, never a false ack.
    send(&mut stream, &Frame::Control(ControlMsg::AgentHook { name: "nope".into() }));
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Error { .. })),
        Duration::from_secs(5),
    );
}

#[test]
fn agent_hook_burst_acks_each_connection() {
    // A burst of hooks on independent connections (the 45-pane session
    // start shape): every waiter gets its own SnapshotOk once its pane
    // is captured — coalescing must never drop, delay past the reply
    // timeout, or falsely ack a waiter.
    let (socket_path, dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    let names = ["burst-a", "burst-b", "burst-c", "burst-d"];
    for name in names {
        send(
            &mut stream,
            &Frame::Control(ControlMsg::Create {
                name: name.into(),
                cwd: "/tmp".into(),
                kind: "shell".into(),
                title: None,
            }),
        );
        read_frame_until(
            &mut stream,
            &mut decoder,
            |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
            Duration::from_secs(5),
        );
    }
    let mut threads = Vec::new();
    for name in names {
        let socket_path = socket_path.clone();
        threads.push(thread::spawn(move || {
            let mut conn = connect_with_retry(&socket_path);
            let mut dec = Decoder::new();
            send(
                &mut conn,
                &Frame::Control(ControlMsg::AgentHook { name: name.into() }),
            );
            read_frame_until(
                &mut conn,
                &mut dec,
                |f| matches!(f, Frame::Control(ControlMsg::SnapshotOk)),
                Duration::from_secs(10),
            );
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let health = std::fs::read_to_string(dir.path().join("state/snapshot-health.json"))
        .expect("hook burst must write snapshot health");
    for name in names {
        assert!(health.contains(name), "health must name {name}: {health}");
    }
}

#[test]
fn attached_client_receives_exit_when_child_dies() {
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "mortal".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );

    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "mortal".into(), raw_client: false, preview: false, resume: None }));
    #[cfg(unix)]
    let exit_command = b"exit\n".to_vec();
    #[cfg(windows)]
    let exit_command = b"exit\r\n".to_vec();
    send(
        &mut stream,
        &Frame::Data { session: "mortal".into(), bytes: exit_command },
    );

    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Exit { name, .. }) if name == "mortal"),
        Duration::from_secs(10),
    );
}

#[test]
fn rename_moves_a_live_shell_session_and_broadcasts_the_delta() {
    // A cross-tab pane move IS a session rename (grouping is name-encoded).
    // The daemon acks with `Created { name: to }` and tells watchers about the
    // delta; the shell keeps running (no respawn).
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "amber-1-1-0-mv".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { name }) if name == "amber-1-1-0-mv"),
        Duration::from_secs(5),
    );

    // A second connection watches, so we can assert the broadcast delta.
    let mut watcher = connect_with_retry(&socket_path);
    let mut wdec = Decoder::new();
    send(&mut watcher, &Frame::Control(ControlMsg::WatchSessions));
    read_frame_until(
        &mut watcher,
        &mut wdec,
        |f| matches!(f, Frame::Control(ControlMsg::Sessions { .. })),
        Duration::from_secs(5),
    );

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Rename {
            from: "amber-1-1-0-mv".into(),
            to: "amber-1-2-0-mv".into(),
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { name }) if name == "amber-1-2-0-mv"),
        Duration::from_secs(5),
    );

    let frame = read_frame_until(
        &mut watcher,
        &mut wdec,
        |frame| {
            matches!(
                frame,
                Frame::Control(ControlMsg::SessionsChanged { added, removed })
                    if removed.iter().any(|name| name == "amber-1-1-0-mv")
                        && added.iter().any(|info| info.name == "amber-1-2-0-mv")
            )
        },
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::SessionsChanged { added, removed }) => {
            assert_eq!(removed, vec!["amber-1-1-0-mv".to_string()]);
            assert_eq!(added.len(), 1);
            assert_eq!(added[0].name, "amber-1-2-0-mv");
            assert!(added[0].alive, "the renamed shell must still be running");
        }
        _ => unreachable!(),
    }

    // The live table follows the rename.
    send(&mut stream, &Frame::Control(ControlMsg::ListSessions));
    let frame = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::SessionList { names }) => {
            assert!(names.contains(&"amber-1-2-0-mv".to_string()), "{names:?}");
            assert!(!names.contains(&"amber-1-1-0-mv".to_string()), "{names:?}");
        }
        _ => unreachable!(),
    }
}

#[test]
fn rename_of_an_unknown_or_colliding_session_is_refused() {
    // Spec §7: never clobber another session, never invent one.
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Rename { from: "ghost".into(), to: "elsewhere".into() }),
    );
    let frame = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Error { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::Error { msg }) => {
            assert!(msg.contains("ghost"), "unexpected error: {msg}");
        }
        _ => unreachable!(),
    }

    for name in ["occupied-a", "occupied-b"] {
        send(
            &mut stream,
            &Frame::Control(ControlMsg::Create {
                name: name.into(),
                cwd: "/tmp".into(),
                kind: "shell".into(),
                title: None,
            }),
        );
        read_frame_until(
            &mut stream,
            &mut decoder,
            |f| matches!(f, Frame::Control(ControlMsg::Created { name: n }) if n == name),
            Duration::from_secs(5),
        );
    }
    send(
        &mut stream,
        &Frame::Control(ControlMsg::Rename {
            from: "occupied-a".into(),
            to: "occupied-b".into(),
        }),
    );
    let frame = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Error { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::Error { msg }) => {
            assert!(msg.contains("occupied-b"), "unexpected error: {msg}");
        }
        _ => unreachable!(),
    }

    // Both sessions survived the refused rename.
    send(&mut stream, &Frame::Control(ControlMsg::ListSessions));
    let frame = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::SessionList { names }) => {
            assert!(names.contains(&"occupied-a".to_string()), "{names:?}");
            assert!(names.contains(&"occupied-b".to_string()), "{names:?}");
        }
        _ => unreachable!(),
    }
}

#[test]
fn kill_via_cli_removes_the_session() {
    // `amber kill <name>` over the real socket must remove the session. The
    // daemon sends no reply to Kill, so the client verifies removal with a
    // follow-up ListSessions on the same (in-order) connection.
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "victim".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["kill", "victim", "--socket"])
        .arg(&socket_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "amber kill failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Independently confirm the session is gone.
    let mut probe = connect_with_retry(&socket_path);
    let mut pdec = Decoder::new();
    send(&mut probe, &Frame::Control(ControlMsg::ListSessions));
    let frame = read_frame_until(
        &mut probe,
        &mut pdec,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::SessionList { names }) => {
            assert!(!names.contains(&"victim".to_string()), "victim survived kill: {names:?}");
        }
        _ => unreachable!(),
    }
}

fn cli_stderr(socket: &Path, args: &[&str]) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_amber"));
    cmd.args(args).arg("--socket").arg(socket);
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success(), format!("{stdout}{stderr}"))
}

#[test]
fn kill_via_cli_errors_on_a_missing_name_or_slot() {
    let (socket_path, _dir) = start_daemon();
    let (ok, msg) = cli_stderr(&socket_path, &["kill", "ghost"]);
    assert!(!ok, "missing name must fail: {msg}");
    assert!(msg.contains("no such session: ghost"), "{msg}");

    let (ok, msg) = cli_stderr(&socket_path, &["kill", "9"]);
    assert!(!ok, "missing slot must fail: {msg}");
    assert!(msg.contains("no session with slot 9 (see `amber ls`)"), "{msg}");
}

#[test]
fn kill_via_cli_resolves_a_slot_number() {
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    for name in ["keep-me", "drop-me"] {
        send(
            &mut stream,
            &Frame::Control(ControlMsg::Create {
                name: name.into(),
                cwd: "/tmp".into(),
                kind: "shell".into(),
                title: None,
            }),
        );
        read_frame_until(
            &mut stream,
            &mut decoder,
            |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
            Duration::from_secs(5),
        );
    }

    send(&mut stream, &Frame::Control(ControlMsg::ListSessionsDetailed));
    let frame = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Sessions { .. })),
        Duration::from_secs(5),
    );
    let slot = match frame {
        Frame::Control(ControlMsg::Sessions { sessions }) => {
            sessions.iter().find(|s| s.name == "drop-me").unwrap().slot
        }
        _ => unreachable!(),
    };
    assert!(slot > 0, "created session must have a slot");

    let (ok, msg) = cli_stderr(&socket_path, &["kill", &slot.to_string()]);
    assert!(ok, "amber kill {slot} failed: {msg}");
    assert!(msg.contains("killed drop-me"), "{msg}");

    let (ok, msg) = cli_stderr(&socket_path, &["kill", "keep-me"]);
    assert!(ok, "{msg}");
}

#[test]
fn freeze_via_cli_errors_on_missing_and_non_agent() {
    let (socket_path, _dir) = start_daemon();
    let (ok, msg) = cli_stderr(&socket_path, &["freeze", "ghost"]);
    assert!(!ok, "missing name must fail: {msg}");
    assert!(msg.contains("no such session: ghost"), "{msg}");

    let (ok, msg) = cli_stderr(&socket_path, &["freeze", "9"]);
    assert!(!ok, "missing slot must fail: {msg}");
    assert!(msg.contains("no session with slot 9 (see `amber ls`)"), "{msg}");

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "sh".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),
    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );

    let (ok, msg) = cli_stderr(&socket_path, &["freeze", "sh"]);
    assert!(!ok, "freezing a shell must fail: {msg}");
    assert!(
        msg.contains("suspend applies only to agent sessions: sh"),
        "{msg}"
    );
}

#[test]
fn failed_kill_returns_error_and_does_not_broadcast_removal() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    manager
        .create("blocked-kill", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    // `remove_file` on this artifact must fail, leaving authoritative metadata
    // and the live-table entry retryable.
    std::fs::create_dir_all(dir.path().join("state/scrollback/blocked-kill.bin")).unwrap();

    let mut watcher = connect_with_retry(&socket_path);
    let mut watcher_decoder = Decoder::new();
    send(&mut watcher, &Frame::Control(ControlMsg::WatchSessions));
    read_frame_until(
        &mut watcher,
        &mut watcher_decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Sessions { .. })),
        Duration::from_secs(5),
    );

    let mut control = connect_with_retry(&socket_path);
    let mut control_decoder = Decoder::new();
    send(
        &mut control,
        &Frame::Control(ControlMsg::Kill { name: "blocked-kill".into() }),
    );
    let error = read_frame_until(
        &mut control,
        &mut control_decoder,
        |frame| matches!(frame, Frame::Control(ControlMsg::Error { .. })),
        Duration::from_secs(5),
    );
    assert!(matches!(error, Frame::Control(ControlMsg::Error { .. })));

    send(
        &mut watcher,
        &Frame::Control(ControlMsg::ListSessions),
    );
    loop {
        let frame = read_frame_until(
            &mut watcher,
            &mut watcher_decoder,
            |frame| {
                matches!(
                    frame,
                    Frame::Control(
                        ControlMsg::SessionsChanged { .. } | ControlMsg::SessionList { .. }
                    )
                )
            },
            Duration::from_secs(5),
        );
        match frame {
            Frame::Control(ControlMsg::SessionsChanged { removed, .. }) => {
                assert!(!removed.contains(&"blocked-kill".to_string()));
            }
            Frame::Control(ControlMsg::SessionList { names }) => {
                assert!(names.contains(&"blocked-kill".to_string()));
                break;
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn rename_via_cli_moves_the_session() {
    // `amber rename <from> <to>` over the real socket must succeed and be
    // independently visible; a rename of a nonexistent session must still
    // surface the daemon's error (nonzero exit).
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(
        &mut stream,
        &Frame::Control(ControlMsg::Create {
            name: "cli-mv".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        }),    );
    read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
        Duration::from_secs(5),
    );

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["rename", "cli-mv", "cli-moved", "--socket"])
        .arg(&socket_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "amber rename failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut probe = connect_with_retry(&socket_path);
    let mut pdec = Decoder::new();
    send(&mut probe, &Frame::Control(ControlMsg::ListSessions));
    let frame = read_frame_until(
        &mut probe,
        &mut pdec,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::SessionList { names }) => {
            assert!(names.contains(&"cli-moved".to_string()), "{names:?}");
            assert!(!names.contains(&"cli-mv".to_string()), "{names:?}");
        }
        _ => unreachable!(),
    }

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["rename", "no-such-session", "whatever", "--socket"])
        .arg(&socket_path)
        .output()
        .unwrap();
    assert!(!out.status.success(), "renaming a ghost unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no-such-session"), "daemon error not surfaced: {stderr}");
}

#[test]
fn malformed_frame_kills_only_that_connection_not_the_daemon() {
    let (socket_path, _dir) = start_daemon();

    // Connection A sends garbage: an unknown tag inside a valid length
    // prefix. Its connection is torn down...
    let mut bad = connect_with_retry(&socket_path);
    bad.write_all(&[0, 0, 0, 1, 99]).unwrap(); // len=1, tag=99
    let mut buf = [0u8; 64];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match bad.read_with_timeout(&mut buf, Duration::from_millis(100)) {
            Ok(0) => break, // daemon dropped the bad connection
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                assert!(Instant::now() < deadline, "bad connection never dropped");
            }
            Err(_) => break,
        }
    }

    // ...but the daemon keeps serving fresh connections.
    let mut good = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut good, &Frame::Control(ControlMsg::ListSessions));
    read_frame_until(
        &mut good,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
}

#[test]
fn list_sessions_returns_all_created_names() {
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    for name in ["a", "b"] {
        send(
            &mut stream,
            &Frame::Control(ControlMsg::Create {
                name: name.into(),
                cwd: "/tmp".into(),
                kind: "shell".into(),
                title: None,
            }),
        );        read_frame_until(
            &mut stream,
            &mut decoder,
            |f| matches!(f, Frame::Control(ControlMsg::Created { .. })),
            Duration::from_secs(5),
        );
    }

    send(&mut stream, &Frame::Control(ControlMsg::ListSessions));
    let frame = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    match frame {
        Frame::Control(ControlMsg::SessionList { mut names }) => {
            names.sort();
            assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
        }
        _ => unreachable!(),
    }
}

// --- spec §5 reconnect semantics: backlog replay depends on client + kind ---

#[test]
fn raw_attach_to_claude_session_skips_backlog() {
    // A plain-terminal client (`amber attach`, raw_client: true) attaching to
    // an alt-screen (claude) session must NOT receive historical backlog —
    // replaying alt-screen bytes into a cold terminal corrupts it (spec §5).
    // The child repaints via the daemon's resize nudge instead.
    let (socket_path, manager, dir) = start_daemon_with_manager();
    manager
        .create("c", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    flip_kind_to_claude(&dir.path().join("state"), "c");
    let sess = manager.session("c").unwrap();
    sess.preload(b"OLD_ALT_SCREEN_BYTES");

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "c".into(), raw_client: true, preview: false, resume: None }));
    // Same connection, so the daemon handles Attach before this input.
    send(&mut stream, &Frame::Data { session: "c".into(), bytes: b"echo LIVE_MARKER\n".to_vec() });

    // Wait for live output to prove the attach is fully serviced; only then
    // is "no backlog arrived" meaningful (backlog would have been sent first).
    let acc = read_data_until(
        &mut stream,
        &mut decoder,
        |acc| acc.windows(11).any(|w| w == b"LIVE_MARKER"),
        Duration::from_secs(10),
    );
    assert!(
        !acc.windows(20).any(|w| w == b"OLD_ALT_SCREEN_BYTES"),
        "raw client got historical alt-screen backlog: {:?}",
        String::from_utf8_lossy(&acc)
    );
}

#[test]
fn raw_attach_to_shell_session_replays_backlog() {
    // Shell history replays cleanly into a plain terminal (spec §5): a raw
    // client attaching to a shell session still gets the full backlog.
    let (socket_path, manager, _dir) = start_daemon_with_manager();
    manager
        .create("sh", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    manager.session("sh").unwrap().preload(b"SHELL_HISTORY_OK");

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "sh".into(), raw_client: true, preview: false, resume: None }));
    read_data_until(
        &mut stream,
        &mut decoder,
        |acc| acc.windows(16).any(|w| w == b"SHELL_HISTORY_OK"),
        Duration::from_secs(10),
    );
}

#[test]
fn raw_attach_to_live_resume_flagged_shell_still_replays_backlog() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    manager
        .create("flagged-shell", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    mark_resume_as_claude(&dir.path().join("state"), "flagged-shell");
    manager
        .session("flagged-shell")
        .unwrap()
        .preload(b"FLAGGED_SHELL_HISTORY");

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(
        &mut stream,
        &Frame::Control(ControlMsg::Attach {
            name: "flagged-shell".into(),
            raw_client: true,
            preview: false,
            resume: None,
        }),
    );
    read_data_until(
        &mut stream,
        &mut decoder,
        |acc| acc.windows(21).any(|w| w == b"FLAGGED_SHELL_HISTORY"),
        Duration::from_secs(10),
    );
}

#[test]
fn default_attach_to_claude_session_replays_backlog() {
    // Backward compatibility: a client that does not set raw_client (the
    // Electron app — xterm.js is a full emulator, raw replay is clean) keeps
    // getting the full backlog even for claude sessions.
    let (socket_path, manager, dir) = start_daemon_with_manager();
    manager
        .create("c2", "/tmp", amber_core::state::SessionKind::Shell)
        .unwrap();
    flip_kind_to_claude(&dir.path().join("state"), "c2");
    manager.session("c2").unwrap().preload(b"XTERM_BACKLOG_OK");

    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::Attach { name: "c2".into(), raw_client: false, preview: false, resume: None }));
    read_data_until(
        &mut stream,
        &mut decoder,
        |acc| acc.windows(16).any(|w| w == b"XTERM_BACKLOG_OK"),
        Duration::from_secs(10),
    );
}

#[test]
fn stale_session_write_and_resize_do_not_kill_the_connection() {
    // Input/Resize aimed at a session that no longer exists is logged on the
    // daemon side but must NOT tear down the client's connection — the same
    // socket keeps serving control traffic afterward.
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    send(&mut stream, &Frame::Data { session: "ghost".into(), bytes: b"boo".to_vec() });
    send(&mut stream, &Frame::Control(ControlMsg::Resize { name: "ghost".into(), cols: 80, rows: 24 }));
    send(&mut stream, &Frame::Control(ControlMsg::ListSessions));

    let reply = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    assert_eq!(
        reply,
        Frame::Control(ControlMsg::SessionList { names: vec![] }),
        "connection died after a stale-session write/resize"
    );
}

#[test]
fn focus_refreshes_use_and_resumes_only_memory_suspension() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    #[cfg(unix)]
    prepare_trapped_agent(&manager, &dir.path().join("state"), "agent");
    #[cfg(windows)]
    let (mut supervisor, mut supervisor_decoder) =
        prepare_trapped_agent(&manager, &dir.path().join("state"), &socket_path, "agent");
    let session = manager.session("agent").unwrap();
    session.claim_suspend(SuspendOrigin::Memory).unwrap();
    let before = session.last_used_ms();
    thread::sleep(Duration::from_millis(2));

    let mut stream = connect_with_retry(&socket_path);
    send(&mut stream, &Frame::Control(ControlMsg::Focus { name: "agent".into() }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while session.suspend_origin() != SuspendOrigin::None {
        assert!(Instant::now() < deadline, "focus never resumed memory suspension");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(session.last_used_ms() > before);
    #[cfg(windows)]
    assert!(matches!(
        read_frame_until(
            &mut supervisor,
            &mut supervisor_decoder,
            |frame| matches!(frame, Frame::Control(ControlMsg::SupervisorCommand { command, .. }) if command == "resume"),
            Duration::from_secs(5),
        ),
        Frame::Control(ControlMsg::SupervisorCommand { command, .. }) if command == "resume"
    ));
    #[cfg(unix)]
    {
        // Bash/dash can defer a trap while their interactive read is idle. The
        // empty line is a fixture wake-up only; the assertion below still
        // requires the Focus-triggered SIGUSR2 to produce its marker.
        send(&mut stream, &Frame::Data { session: "agent".into(), bytes: b"\n".to_vec() });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session
            .scrollback()
            .windows(b"SOCKET_RESUME_SIGNAL".len())
            .any(|w| w == b"SOCKET_RESUME_SIGNAL")
        {
            assert!(Instant::now() < deadline, "focus cleared origin without signalling resume");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn focus_never_resumes_manual_suspension() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    #[cfg(unix)]
    prepare_trapped_agent(&manager, &dir.path().join("state"), "agent");
    #[cfg(windows)]
    let _supervisor =
        prepare_trapped_agent(&manager, &dir.path().join("state"), &socket_path, "agent");
    let session = manager.session("agent").unwrap();
    session.set_run_state(Some("suspended".into()));
    session.claim_suspend(SuspendOrigin::Manual).unwrap();

    let mut stream = connect_with_retry(&socket_path);
    send(&mut stream, &Frame::Control(ControlMsg::Focus { name: "agent".into() }));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
    assert_eq!(manager.session_infos().unwrap()[0].run_state.as_deref(), Some("suspended"));
}

#[test]
fn input_uses_the_same_focus_boundary_before_write() {
    let (socket_path, manager, dir) = start_daemon_with_manager();
    #[cfg(unix)]
    prepare_trapped_agent(&manager, &dir.path().join("state"), "agent");
    #[cfg(windows)]
    let (mut supervisor, mut supervisor_decoder) =
        prepare_trapped_agent(&manager, &dir.path().join("state"), &socket_path, "agent");
    let session = manager.session("agent").unwrap();
    session.claim_suspend(SuspendOrigin::Memory).unwrap();

    let mut stream = connect_with_retry(&socket_path);
    #[cfg(unix)]
    let input = b"echo INPUT_AFTER_FOCUS\n".to_vec();
    #[cfg(windows)]
    let input = b"echo INPUT_AFTER_FOCUS\r\n".to_vec();
    send(
        &mut stream,
        &Frame::Data { session: "agent".into(), bytes: input },
    );
    #[cfg(windows)]
    assert!(matches!(
        read_frame_until(
            &mut supervisor,
            &mut supervisor_decoder,
            |frame| matches!(frame, Frame::Control(ControlMsg::SupervisorCommand { command, .. }) if command == "resume"),
            Duration::from_secs(5),
        ),
        Frame::Control(ControlMsg::SupervisorCommand { command, .. }) if command == "resume"
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session
        .scrollback()
        .windows(b"INPUT_AFTER_FOCUS".len())
        .any(|w| w == b"INPUT_AFTER_FOCUS")
    {
        assert!(Instant::now() < deadline, "input never reached resumed session");
        thread::sleep(Duration::from_millis(10));
    }
    #[cfg(unix)]
    {
        // The fixture shell was never SIGSTOP-suspended (claim_suspend
        // only models the parked origin), so delivery alone would pass
        // even if the focus boundary forgot to signal. The input line
        // above doubles as the wake-up for a trap deferred while the
        // shell sat in its interactive read; require the SIGUSR2 to
        // have actually fired.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session
            .scrollback()
            .windows(b"SOCKET_RESUME_SIGNAL".len())
            .any(|w| w == b"SOCKET_RESUME_SIGNAL")
        {
            assert!(
                Instant::now() < deadline,
                "input reached session without the focus resume signal"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert_eq!(session.suspend_origin(), SuspendOrigin::None);
}

#[test]
fn focus_of_unknown_session_returns_an_error_without_closing_connection() {
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();
    send(&mut stream, &Frame::Control(ControlMsg::Focus { name: "ghost".into() }));
    let error = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::Error { .. })),
        Duration::from_secs(5),
    );
    assert!(matches!(error, Frame::Control(ControlMsg::Error { msg }) if msg.contains("no such session")));

    send(&mut stream, &Frame::Control(ControlMsg::ListSessions));
    assert_eq!(
        read_frame_until(
            &mut stream,
            &mut decoder,
            |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
            Duration::from_secs(5),
        ),
        Frame::Control(ControlMsg::SessionList { names: vec![] })
    );
}

#[test]
fn unknown_control_frame_is_skipped_not_fatal() {
    // Forward-compat: a newer client sends a control message this daemon can't
    // decode (simulated here by a raw control frame with an unknown JSON
    // variant). The daemon must log-and-skip it and keep serving the
    // multiplexed connection — a subsequent ListSessions still answers.
    let (socket_path, _dir) = start_daemon();
    let mut stream = connect_with_retry(&socket_path);
    let mut decoder = Decoder::new();

    // Hand-encode a control frame (tag 0) whose body is a valid-JSON but
    // unknown-to-this-build ControlMsg variant. Framing stays length-prefixed.
    const TAG_CONTROL: u8 = 0;
    let json = br#"{"FutureMsg":{"x":1}}"#;
    let mut body = vec![TAG_CONTROL];
    body.extend_from_slice(json);
    let mut raw = (body.len() as u32).to_be_bytes().to_vec();
    raw.extend_from_slice(&body);
    stream.write_all(&raw).unwrap();

    // A normal request after the unknown one must still be served.
    send(&mut stream, &Frame::Control(ControlMsg::ListSessions));
    let reply = read_frame_until(
        &mut stream,
        &mut decoder,
        |f| matches!(f, Frame::Control(ControlMsg::SessionList { .. })),
        Duration::from_secs(5),
    );
    assert_eq!(
        reply,
        Frame::Control(ControlMsg::SessionList { names: vec![] }),
        "connection died after an undecodable control frame"
    );
}
