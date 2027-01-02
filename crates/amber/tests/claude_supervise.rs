#![cfg(unix)]

//! Slice 2 exit test: the claude supervisor loop (resume/continue argv
//! selection, bounded-retry crash handling) and the `amber hook` subcommand
//! that records the rotating session id (spec §6.2, §8).

use amber::supervisor::{supervise_agent, Agent, SuperviseOutcome, SuspendControl};
use amber_core::proto::{self, ControlMsg, Decoder, Frame, SessionInfo};
use amber_core::state::{ClaudeMeta, StateStore};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Serializes the tests in this file, which would otherwise flake with
/// `ETXTBSY` ("Text file busy") when the supervisor execs its fake `claude`.
///
/// Every test here writes an executable script and then execs it, while the
/// others concurrently `Command::spawn` (fork+exec). `fork` copies the parent's
/// whole fd table, so a fork that lands between another thread's
/// `fs::write(script)` open and close leaves the forked child holding a WRITE fd
/// to that script's inode. `O_CLOEXEC` only closes it at the child's `execve`,
/// so for that window the kernel sees the script as open-for-writing and refuses
/// to exec it. It is the inherited fd, not a shared path, that collides —
/// per-test tempdirs cannot help, and neither can an atomic write+rename (the
/// inherited fd follows the inode through the rename).
///
/// Pre-existing flake, reproducible on an untouched tree: 4/10 runs of this file
/// alone failed before the guard, 0/15 after.
// ponytail: whole-test mutex (these tests run serially, ~4s). The alternative —
// retrying an ETXTBSY exec inside the supervisor — would inject extra phases
// into the exact sequences these tests assert.
fn exec_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    // Poison-tolerant: one failing test must not cascade into the others.
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Poll `phases` until `pred` holds or `timeout` elapses; panic on timeout.
fn wait_until(
    phases: &Arc<Mutex<Vec<String>>>,
    pred: impl Fn(&[String]) -> bool,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if pred(&phases.lock().unwrap()) {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out; phases so far: {:?}", phases.lock().unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// `supervise_agent`'s reporter is invoked at each supervision transition; a
// `Mutex<Vec<String>>` records the exact phase sequence for assertions. The
// closure borrows the vec immutably, so it can be read back after the call.

/// Write a fake `claude` shell script into `dir/bin` (kept out of the state
/// root's own `claude/` metadata subdirectory) that appends its received
/// argv to `$AMBER_STATE_DIR/claude_argv.log` (one line per invocation) and
/// exits with `code`.
fn write_fake_claude(dir: &Path, code: i32) -> std::path::PathBuf {
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let path = bin_dir.join("claude");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\nexit {code}\n"
    );
    fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn log_lines(root: &Path) -> Vec<String> {
    match fs::read_to_string(root.join("claude_argv.log")) {
        Ok(s) => s.lines().map(|l| l.to_string()).collect(),
        Err(_) => Vec::new(),
    }
}

enum TestDaemon {
    Direct(Child),
    #[cfg(target_os = "linux")]
    Systemd(String),
    #[cfg(target_os = "linux")]
    PrivateSystemd(PrivateSystemdDaemon),
}

#[cfg(target_os = "linux")]
struct PrivateSystemdDaemon {
    unit: String,
    root: PathBuf,
    systemctl: OsString,
}

#[cfg(target_os = "linux")]
impl Drop for PrivateSystemdDaemon {
    fn drop(&mut self) {
        for action in ["stop", "reset-failed"] {
            let _ = Command::new(&self.systemctl)
                .args(["--user", action, &self.unit])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        match self {
            TestDaemon::Direct(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            #[cfg(target_os = "linux")]
            TestDaemon::Systemd(unit) => {
                let _ = Command::new("systemctl")
                    .args(["--user", "stop", unit])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            #[cfg(target_os = "linux")]
            TestDaemon::PrivateSystemd(_daemon) => {}
        }
    }
}

struct RunningDaemon {
    _handle: TestDaemon,
    delegated_root: Option<PathBuf>,
}

fn wait_for_socket(socket: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if UnixStream::connect(socket).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn try_start_delegated_daemon(root: &Path, socket: &Path) -> Option<RunningDaemon> {
    let unit = format!("amber-task4-cgroup-{}.service", std::process::id());
    let output = Command::new("systemd-run")
        .args(["--user", "--unit", &unit, "--property=Delegate=yes", "--collect", "--quiet"])
        .args(["/usr/bin/env", "-u", "HOME", "-u", "CODEX_HOME"])
        .arg(env!("CARGO_BIN_EXE_amber"))
        .args(["daemon", "--root"])
        .arg(root)
        .arg("--socket")
        .arg(socket)
        .output()
        .ok()?;
    if !output.status.success() || !wait_for_socket(socket, Duration::from_secs(5)) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return None;
    }
    let control_group = Command::new("systemctl")
        .args(["--user", "show", &unit, "--property=ControlGroup", "--value"])
        .output()
        .ok()
        .filter(|result| result.status.success())
        .and_then(|result| String::from_utf8(result.stdout).ok())
        .map(|path| PathBuf::from("/sys/fs/cgroup").join(path.trim().trim_start_matches('/')))
        .filter(|path| path.join("_daemon").is_dir());
    Some(RunningDaemon {
        _handle: TestDaemon::Systemd(unit),
        delegated_root: control_group,
    })
}

fn start_test_daemon(root: &Path, socket: &Path) -> RunningDaemon {
    #[cfg(target_os = "linux")]
    if let Some(daemon) = try_start_delegated_daemon(root, socket) {
        return daemon;
    }

    let child = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["daemon", "--root"])
        .arg(root)
        .arg("--socket")
        .arg(socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("HOME")
        .env_remove("CODEX_HOME")
        .spawn()
        .unwrap();
    assert!(wait_for_socket(socket, Duration::from_secs(5)), "test daemon did not start");
    RunningDaemon { _handle: TestDaemon::Direct(child), delegated_root: None }
}

#[cfg(target_os = "linux")]
fn assert_normal_absolute(path: &Path, label: &str) {
    assert!(path.is_absolute(), "{label} must be absolute: {}", path.display());
    assert!(
        path.components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_))),
        "{label} must not contain relative or prefix components: {}",
        path.display(),
    );
}

#[cfg(target_os = "linux")]
const PRIVATE_TEST_ROOT_MARKER: &str = ".amber-private-test-root";

#[cfg(target_os = "linux")]
const PRIVATE_TEST_ROOT_MARKER_CONTENT: &[u8] = b"amber private integration test root\n";

#[cfg(target_os = "linux")]
fn mark_private_test_root(root: &Path) {
    fs::write(
        root.join(PRIVATE_TEST_ROOT_MARKER),
        PRIVATE_TEST_ROOT_MARKER_CONTENT,
    )
    .expect("mark private test root");
}

#[cfg(target_os = "linux")]
fn assert_private_root_socket(root: &Path, socket: &Path) {
    assert_normal_absolute(root, "private state root");
    assert_normal_absolute(socket, "private daemon socket");
    let temp_root = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    let root_canonical = root.canonicalize().expect("private state root must exist");
    assert!(
        root_canonical != temp_root && root_canonical.starts_with(&temp_root),
        "private state root must be a strict child of the OS temp directory: {}",
        root.display(),
    );
    assert_eq!(
        fs::read(root_canonical.join(PRIVATE_TEST_ROOT_MARKER)).ok().as_deref(),
        Some(PRIVATE_TEST_ROOT_MARKER_CONTENT),
        "private state root must carry the test-owned cleanup marker: {}",
        root.display(),
    );
    assert_eq!(
        socket.parent(),
        Some(root),
        "private socket must be directly under the private state root",
    );
    assert_eq!(
        socket.file_name(),
        Some(OsStr::new("amberd.sock")),
        "private socket must use the expected test-only filename",
    );
}

#[cfg(target_os = "linux")]
#[test]
fn private_root_validator_rejects_temp_directory_and_unmarked_children() {
    let temp_root = std::env::temp_dir()
        .canonicalize()
        .unwrap_or_else(|_| std::env::temp_dir());
    assert!(
        std::panic::catch_unwind(|| {
            assert_private_root_socket(&temp_root, &temp_root.join("amberd.sock"));
        })
        .is_err(),
        "the OS temp directory itself must never be cleanup-owned",
    );

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("private-state");
    fs::create_dir(&root).unwrap();
    let socket = root.join("amberd.sock");
    assert!(
        std::panic::catch_unwind(|| assert_private_root_socket(&root, &socket)).is_err(),
        "an arbitrary temp child must not become cleanup-owned",
    );

    mark_private_test_root(&root);
    assert_private_root_socket(&root, &socket);
}

#[cfg(target_os = "linux")]
fn private_amber_command(root: &Path, socket: &Path, args: Vec<OsString>) -> Command {
    assert_private_root_socket(root, socket);
    assert!(
        args.windows(2).any(|pair| {
            pair[0].as_os_str() == OsStr::new("--socket") && pair[1].as_os_str() == socket
        }),
        "private CLI invocation must include an explicit --socket {}",
        socket.display(),
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_amber"));
    command
        .args(args)
        .current_dir(root)
        .env_remove("AMBER_SOCK")
        .env_remove("HOME")
        .env_remove("CODEX_HOME");
    command
}

#[cfg(target_os = "linux")]
fn create_private_session(root: &Path, socket: &Path, name: &str) {
    create_private_session_of_kind(root, socket, name, "claude");
}

fn create_private_session_of_kind(root: &Path, socket: &Path, name: &str, kind: &str) {
    let output = private_amber_command(
        root,
        socket,
        vec![
            OsString::from("create"),
            OsString::from(name),
            OsString::from("--cwd"),
            root.as_os_str().to_os_string(),
            OsString::from("--kind"),
            OsString::from(kind),
            OsString::from("--socket"),
            socket.as_os_str().to_os_string(),
        ],
    )
    .output()
    .unwrap();
    assert!(
        output.status.success(),
        "private create {name} failed: {}",
        String::from_utf8_lossy(&output.stderr),
    );
}

#[cfg(target_os = "linux")]
fn start_required_delegated_daemon(root: &Path, socket: &Path) -> RunningDaemon {
    start_required_delegated_daemon_with_programs(
        root,
        socket,
        OsStr::new("systemd-run"),
        OsStr::new("systemctl"),
    )
}

#[cfg(target_os = "linux")]
fn start_required_delegated_daemon_with_programs(
    root: &Path,
    socket: &Path,
    systemd_run: &OsStr,
    systemctl: &OsStr,
) -> RunningDaemon {
    assert_private_root_socket(root, socket);
    static NEXT_UNIT: AtomicUsize = AtomicUsize::new(0);
    let unit = format!(
        "amber-task6-cgroup-{}-{}.service",
        std::process::id(),
        NEXT_UNIT.fetch_add(1, Ordering::SeqCst),
    );
    let output = Command::new(systemd_run)
        .args([
            "--user",
            "--unit",
            &unit,
            "--property=Delegate=cpu memory",
            // As in amber.service, but quicker.
            "--property=Restart=on-failure",
            "--property=TimeoutStopSec=3",
            "--collect",
            "--quiet",
        ])
        .args(["/usr/bin/env", "-u", "HOME", "-u", "CODEX_HOME"])
        .arg(env!("CARGO_BIN_EXE_amber"))
        .args(["daemon", "--root"])
        .arg(root)
        .arg("--socket")
        .arg(socket)
        .args(root.join("meminfo").exists().then(|| root.join("meminfo")).iter().flat_map(
            |meminfo| [OsStr::new("--meminfo"), meminfo.as_os_str()],
        ))
        .output()
        .expect("systemd-run must be invokable for delegated cgroup proof");
    let daemon = PrivateSystemdDaemon {
        unit,
        root: root.to_path_buf(),
        systemctl: systemctl.to_os_string(),
    };
    if !output.status.success() || !wait_for_socket(socket, Duration::from_secs(5)) {
        panic!(
            "required delegated private daemon did not start: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    let control_group = Command::new(&daemon.systemctl)
        .args([
            "--user",
            "show",
            &daemon.unit,
            "--property=ControlGroup",
            "--value",
        ])
        .output()
        .expect("systemctl show must be invokable for delegated cgroup proof");
    assert!(
        control_group.status.success(),
        "could not inspect private unit cgroup: {}",
        String::from_utf8_lossy(&control_group.stderr),
    );
    let control_group = String::from_utf8(control_group.stdout).unwrap();
    let delegated_root =
        PathBuf::from("/sys/fs/cgroup").join(control_group.trim().trim_start_matches('/'));
    assert!(
        delegated_root.starts_with("/sys/fs/cgroup") && delegated_root.join("_daemon").is_dir(),
        "private daemon did not activate inside a delegated cgroup: {}",
        delegated_root.display(),
    );
    for (file, expected) in [
        ("cgroup.controllers", ["cpu", "memory"]),
        ("cgroup.subtree_control", ["cpu", "memory"]),
    ] {
        let body = fs::read_to_string(delegated_root.join(file)).unwrap();
        for controller in expected {
            assert!(
                body.split_whitespace().any(|token| token == controller),
                "{file} missing {controller}: {body:?}",
            );
        }
    }
    RunningDaemon {
        _handle: TestDaemon::PrivateSystemd(daemon),
        delegated_root: Some(delegated_root),
    }
}

fn send_control(socket: &Path, message: ControlMsg) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.write_all(&proto::encode(&Frame::Control(message))).unwrap();
    stream.flush().unwrap();
}

#[cfg(target_os = "linux")]
fn record_run_states_until_fallback(socket: &Path) -> std::thread::JoinHandle<Vec<String>> {
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let mut states = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut decoder = Decoder::new();
            let mut buf = [0u8; 4096];
            let (name, state, seq) = loop {
                if let Some(Frame::Control(ControlMsg::ReportRunState {
                    name,
                    state,
                    seq,
                })) = decoder.next_frame().unwrap()
                {
                    break (name, state, seq);
                }
                let read = stream.read(&mut buf).unwrap();
                assert!(read > 0, "reporter closed before sending a run-state frame");
                decoder.feed(&buf[..read]);
            };
            stream
                .write_all(&proto::encode(&Frame::Control(ControlMsg::RunStateAck {
                    name,
                    seq,
                })))
                .unwrap();
            let terminal = state == "shell-fallback";
            states.push(state);
            if terminal {
                return states;
            }
        }
    })
}

#[cfg(target_os = "linux")]
fn run_slotted_agent(root: &Path, agent_path: &Path) -> (std::process::Output, Vec<String>) {
    let store = StateStore::new(root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(agent_path.to_path_buf());
    store.save_config(&config).unwrap();

    let fallback = root.join("fallback-shell");
    fs::write(&fallback, "#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&fallback, fs::Permissions::from_mode(0o755)).unwrap();

    let socket = root.join("report.sock");
    let recorder = record_run_states_until_fallback(&socket);
    let output = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["run", "work", "--kind", "claude", "--slot", "7"])
        .current_dir(root)
        .env("AMBER_STATE_DIR", root)
        .env("AMBER_SOCK", &socket)
        .env("HOME", root)
        .env("SHELL", &fallback)
        .output()
        .unwrap();
    (output, recorder.join().unwrap())
}

fn detailed_sessions(socket: &Path) -> Vec<SessionInfo> {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream
        .write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))
        .unwrap();
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    loop {
        while let Some(frame) = decoder.next_frame().unwrap() {
            if let Frame::Control(ControlMsg::Sessions { sessions }) = frame {
                return sessions;
            }
        }
        let read = stream.read(&mut buf).unwrap();
        assert_ne!(read, 0, "daemon closed before detailed session reply");
        decoder.feed(&buf[..read]);
    }
}

fn wait_for_session(
    socket: &Path,
    name: &str,
    predicate: impl Fn(&SessionInfo) -> bool,
) -> SessionInfo {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let info = detailed_sessions(socket).into_iter().find(|info| info.name == name);
        if let Some(info) = info.clone().filter(|info| predicate(info)) {
            return info;
        }
        assert!(
            Instant::now() < deadline,
            "session {name} never reached expected state; last seen: {info:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn workload_populated(path: &Path) -> Option<bool> {
    fs::read_to_string(path.join("cgroup.events"))
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("populated")).then(|| fields.next() == Some("1"))
        })
}

#[cfg(target_os = "linux")]
fn wait_for_cgroup_populated(path: &Path, expected: bool, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while workload_populated(path) != Some(expected) {
        assert!(
            Instant::now() < deadline,
            "{label} cgroup did not reach populated={expected}: {}",
            path.display(),
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn wait_for_control_value(path: &Path, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fs::read_to_string(path)
            .map(|value| value.trim() == expected)
            .unwrap_or(false)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "control file {} did not become {expected:?}",
            path.display(),
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn assert_cgroup_has_pids(path: &Path, expected_suffix: &str) {
    let pids: Vec<i32> = fs::read_to_string(path.join("cgroup.procs"))
        .unwrap()
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    assert!(!pids.is_empty(), "{} had no placed pids", path.display());
    for pid in pids {
        let proc_cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        assert!(
            proc_cgroup.contains(expected_suffix),
            "pid {pid} was not in {expected_suffix}: {proc_cgroup}",
        );
    }
}

#[cfg(target_os = "linux")]
fn write_sleeping_fake_claude(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude_path = bin.join("claude");
    fs::write(
        &claude_path,
        "#!/bin/sh\necho \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\nsleep 30\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();
    claude_path
}

#[cfg(target_os = "linux")]
#[test]
fn delegated_daemon_inspection_failure_cleans_exact_private_unit_and_root() {
    let _exec_guard = exec_guard();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("private-state");
    fs::create_dir(&root).unwrap();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    let sibling = fixture.path().join("must-survive");
    fs::write(&sibling, "sentinel").unwrap();

    let fake_bin = fixture.path().join("fake-bin");
    fs::create_dir(&fake_bin).unwrap();
    let calls = fixture.path().join("systemctl.calls");
    let daemon_pid = fixture.path().join("daemon.pid");
    let systemd_run = fake_bin.join("systemd-run");
    fs::write(
        &systemd_run,
        format!(
            r#"#!/bin/sh
/usr/bin/python3 -c 'import socket,time; s=socket.socket(socket.AF_UNIX); s.bind({socket:?}); s.listen(); time.sleep(60)' </dev/null >/dev/null 2>&1 &
printf '%s\n' "$!" > {daemon_pid}
exit 0
"#,
            socket = socket.to_string_lossy(),
            daemon_pid = daemon_pid.display(),
        ),
    )
    .unwrap();
    let systemctl = fake_bin.join("systemctl");
    fs::write(
        &systemctl,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> {calls}
if [ "$2" = "show" ]; then
  exit 23
fi
if [ "$2" = "stop" ] && [ -f {daemon_pid} ]; then
  kill "$(/bin/cat {daemon_pid})" 2>/dev/null || true
fi
exit 0
"#,
            calls = calls.display(),
            daemon_pid = daemon_pid.display(),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    for executable in [&systemd_run, &systemctl] {
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let inspection = std::panic::catch_unwind(|| {
        start_required_delegated_daemon_with_programs(
            &root,
            &socket,
            systemd_run.as_os_str(),
            systemctl.as_os_str(),
        );
    });

    let actual_calls = fs::read_to_string(&calls).unwrap_or_default();
    let root_was_removed = !root.exists();
    let sibling_survived = sibling.exists();

    // Keep the RED phase hermetic even before the cleanup guard exists.
    if let Ok(pid) = fs::read_to_string(&daemon_pid).and_then(|pid| {
        pid.trim()
            .parse::<u32>()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }) {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    let _ = fs::remove_dir_all(&root);

    assert!(inspection.is_err(), "the fake cgroup inspection must fail");
    let call_lines = actual_calls.lines().collect::<Vec<_>>();
    let unit = call_lines
        .first()
        .and_then(|line| line.split_whitespace().nth(2))
        .expect("systemctl show must name the generated private unit");
    assert!(
        unit.starts_with(&format!("amber-task6-cgroup-{}-", std::process::id()))
            && unit.ends_with(".service"),
        "unexpected private unit name: {unit}",
    );
    assert_eq!(
        call_lines,
        [
            format!("--user show {unit} --property=ControlGroup --value"),
            format!("--user stop {unit}"),
            format!("--user reset-failed {unit}"),
        ],
        "inspection failure must clean only the exact generated unit",
    );
    assert!(root_was_removed, "inspection failure leaked the private state root");
    assert!(sibling_survived, "cleanup escaped the exact private state root");
}

#[test]
fn resume_after_first_run() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude_path = write_fake_claude(root, 0);
    let cwd = root;
    let settings = root.join("settings.json");

    // First run: no claude/<name>.json yet -> Fresh (a brand-new conversation).
    // NOT --continue: that would print "No conversation to continue" and fail.
    let phases = Mutex::new(Vec::<String>::new());
    let report = |s: &str| phases.lock().unwrap().push(s.to_string());
    let outcome =
        supervise_agent(&Agent::Claude { settings: settings.clone() }, &claude_path, root, "work", cwd, 3, report, &SuspendControl::new(), None).unwrap();
    assert!(matches!(outcome, SuperviseOutcome::CleanExit));
    // A clean first run reports exactly one "claude" (start), no retry.
    assert_eq!(phases.lock().unwrap().clone(), vec!["claude".to_string()]);

    let lines = log_lines(root);
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].contains("--continue"), "fresh session must not --continue");
    assert!(!lines[0].contains("--resume"));

    // Simulate the SessionStart hook recording a rotated session id.
    let store = StateStore::new(root);
    store
        .write_claude(
            "work",
            &ClaudeMeta { session_file: None, agent_kind: None,
                session_id: "sid-9".to_string(),
                cwd: cwd.to_path_buf(),
                updated: 1,
            },
        )
        .unwrap();

    // Second run: claude/<name>.json now present -> --resume sid-9.
    let report = |_s: &str| {};
    let outcome =
        supervise_agent(&Agent::Claude { settings: settings.clone() }, &claude_path, root, "work", cwd, 3, report, &SuspendControl::new(), None).unwrap();
    assert!(matches!(outcome, SuperviseOutcome::CleanExit));

    let lines = log_lines(root);
    assert_eq!(lines.len(), 2);
    assert!(lines[1].contains("--resume"));
    assert!(lines[1].contains("sid-9"));
}

/// Ended from the task manager, an agent isn't broken: it comes back with its
/// conversation as often as that happens, however it ends.
#[cfg(unix)]
#[test]
fn an_agent_ended_on_purpose_resumes_its_conversation() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    // Ends the way the test tells it to.
    let agent = write_fake_claude(&root, 0);
    fs::write(
        &agent,
        "#!/bin/sh\necho \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\n\
         how=\"$AMBER_STATE_DIR/end-$(wc -l < \"$AMBER_STATE_DIR/claude_argv.log\")\"\n\
         while [ ! -e \"$how\" ]; do sleep 0.02; done\n\
         [ \"$(cat \"$how\")\" = kill ] && kill -9 $$\nexit \"$(cat \"$how\")\"\n",
    )
    .unwrap();
    let conversation = ClaudeMeta {
        session_file: None,
        agent_kind: None,
        session_id: "the-conversation".into(),
        cwd: root.clone(),
        updated: 1,
    };
    StateStore::new(&root).write_claude("work", &conversation).unwrap();

    let ctl = SuspendControl::new();
    let supervisor = {
        let (root, ctl) = (root.clone(), ctl.clone());
        std::thread::spawn(move || {
            let kind = Agent::Claude { settings: root.join("settings.json") };
            supervise_agent(&kind, &agent, &root, "work", &root, 3, |_| {}, &ctl, None).unwrap()
        })
    };
    let end_run = |run: usize, how: &str, on_purpose: bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while log_lines(&root).len() < run {
            assert!(Instant::now() < deadline, "no start {run}: {:?}", log_lines(&root));
            std::thread::sleep(Duration::from_millis(10));
        }
        ctl.ending.store(on_purpose, Ordering::SeqCst);
        // Written elsewhere first, so that it's never seen empty.
        fs::write(root.join("how"), how).unwrap();
        fs::rename(root.join("how"), root.join(format!("end-{run}"))).unwrap();
    };
    // Some agents clean up and then report that all is well.
    for (index, how) in ["143", "kill", "0", "kill", "143"].into_iter().enumerate() {
        end_run(index + 1, how, true);
    }
    // One crash is a crash again: the next start is a new conversation.
    end_run(6, "143", false);
    end_run(7, "0", false);
    assert!(matches!(supervisor.join().unwrap(), SuperviseOutcome::CleanExit));
    let resumed: Vec<bool> =
        log_lines(&root).iter().map(|line| line.contains("--resume the-conversation")).collect();
    assert_eq!(resumed, [true, true, true, true, true, true, false]);
}

#[test]
fn crash_exhausts_to_outcome() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude_path = write_fake_claude(root, 1);
    let cwd = root;
    let settings = root.join("settings.json");

    let phases = Mutex::new(Vec::<String>::new());
    let report = |s: &str| phases.lock().unwrap().push(s.to_string());
    let outcome =
        supervise_agent(&Agent::Claude { settings: settings.clone() }, &claude_path, root, "work", cwd, 3, report, &SuspendControl::new(), None).unwrap();
    assert!(matches!(outcome, SuperviseOutcome::Exhausted));

    let lines = log_lines(root);
    assert_eq!(lines.len(), 3);

    // Three crashing runs with a max of 3: claude, (retry) claude-retrying,
    // claude, (retry) claude-retrying, claude — then the budget is exhausted
    // (no trailing retry). "shell-fallback" is reported by run_session, not
    // supervise_claude, so it does not appear here.
    assert_eq!(
        phases.lock().unwrap().clone(),
        vec![
            "claude".to_string(),
            "claude-retrying".to_string(),
            "claude".to_string(),
            "claude-retrying".to_string(),
            "claude".to_string(),
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn slotted_inner_exec_failure_never_reports_a_running_agent() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let unexecutable = dir.path().join("agent-is-a-directory");
    fs::create_dir(&unexecutable).unwrap();

    let (output, states) = run_slotted_agent(dir.path(), &unexecutable);

    assert!(
        output.status.success(),
        "fallback shell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        states,
        ["claude-retrying", "claude-retrying", "shell-fallback"],
        "the wrapper starting is not proof that the real agent reached exec"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn successful_slotted_inner_exec_reports_a_running_agent() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let agent = write_fake_claude(dir.path(), 0);

    let (output, states) = run_slotted_agent(dir.path(), &agent);

    assert!(
        output.status.success(),
        "fallback shell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(states, ["claude", "shell-fallback"]);
}

#[cfg(target_os = "linux")]
#[test]
fn ambient_exec_status_env_cannot_hijack_a_generic_cgroup_launcher() {
    // Participate in the same fork/write-fd exclusion as the fake-agent tests.
    // Otherwise this fork can inherit their open script and cause ETXTBSY.
    let _exec_guard = exec_guard();
    let output = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args([
            "__cgroup-exec",
            "--slot",
            "7",
            "--role",
            "workload",
            "--",
            "/bin/sh",
            "-c",
            "printf ambient-safe",
        ])
        .env("AMBER_CGROUP_EXEC_STATUS_FD", "1")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(output.stdout, b"ambient-safe");
}

#[test]
fn suspend_then_resume_parks_and_relaunches_claude() {
    let _exec_guard = exec_guard();
    // Slice 3: SIGUSR1 (suspend flag) mid-run must KILL the running claude,
    // report "suspended", idle, and — on the resume flag — relaunch it. The kill
    // must NOT count as a crash. Uses a fake claude that runs ~1s so suspend
    // fires while it is still alive.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude_path = bin.join("claude");
    fs::write(
        &claude_path,
        "#!/bin/sh\necho \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\nsleep 1\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let settings = root.join("settings.json");
    // The conversation the pane is in, as the SessionStart hook records it: the
    // relaunch after a suspend must resume THIS id, not start a fresh chat.
    StateStore::new(&root)
        .write_claude(
            "work",
            &ClaudeMeta { session_file: None, agent_kind: None, session_id: "sid-frozen".to_string(), cwd: root.clone(), updated: 1 },
        )
        .unwrap();
    let ctl = SuspendControl::new();
    let phases = Arc::new(Mutex::new(Vec::<String>::new()));

    let (root2, cp2, set2, ctl2, ph2) = (
        root.clone(),
        claude_path.clone(),
        settings.clone(),
        ctl.clone(),
        Arc::clone(&phases),
    );
    let handle = std::thread::spawn(move || {
        let report = |s: &str| ph2.lock().unwrap().push(s.to_string());
        supervise_agent(&Agent::Claude { settings: set2.clone() }, &cp2, &root2, "work", &root2, 3, report, &ctl2, None).unwrap()
    });

    // Run #1 is up.
    wait_until(&phases, |p| p.first().is_some_and(|s| s == "claude"), Duration::from_secs(3));
    // Park it (the wait loop polls the flag every 150 ms).
    ctl.suspend.store(true, Ordering::SeqCst);
    wait_until(&phases, |p| p.iter().any(|s| s == "suspended"), Duration::from_secs(3));
    // Resume → relaunch; run #2 sleeps 1s then exits 0 → CleanExit ends the loop.
    ctl.resume.store(true, Ordering::SeqCst);
    let outcome = handle.join().unwrap();

    assert!(matches!(outcome, SuperviseOutcome::CleanExit));
    assert_eq!(
        *phases.lock().unwrap(),
        vec!["claude".to_string(), "suspended".to_string(), "claude".to_string()],
        "expected start → suspended → relaunch, with the kill NOT counted as a crash"
    );
    let lines = log_lines(&root);
    assert_eq!(lines.len(), 2);
    assert!(
        lines[1].contains("--resume") && lines[1].contains("sid-frozen"),
        "unfreeze must resume the recorded conversation, got: {}",
        lines[1]
    );
}

#[test]
fn duplicate_suspend_while_parked_does_not_repark_after_resume() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude_path = bin.join("claude");
    fs::write(
        &claude_path,
        "#!/bin/sh\necho \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\nsleep 1\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    StateStore::new(&root)
        .write_claude(
            "work",
            &ClaudeMeta { session_file: None, agent_kind: None,
                session_id: "sid-double-suspend".to_string(),
                cwd: root.clone(),
                updated: 1,
            },
        )
        .unwrap();
    let settings = root.join("settings.json");
    let ctl = SuspendControl::new();
    let phases = Arc::new(Mutex::new(Vec::<String>::new()));
    let handle = {
        let root = root.clone();
        let claude_path = claude_path.clone();
        let settings = settings.clone();
        let ctl = ctl.clone();
        let phases = Arc::clone(&phases);
        std::thread::spawn(move || {
            supervise_agent(
                &Agent::Claude { settings },
                &claude_path,
                &root,
                "work",
                &root,
                3,
                |state| phases.lock().unwrap().push(state.to_string()),
                &ctl,
                None,
            )
            .unwrap()
        })
    };

    wait_until(&phases, |states| states == ["claude"], Duration::from_secs(3));
    ctl.suspend.store(true, Ordering::SeqCst);
    wait_until(
        &phases,
        |states| states.iter().any(|state| state == "suspended"),
        Duration::from_secs(3),
    );
    // A second SIGUSR1 can arrive after cleanup consumed the first request but
    // before Resume. It belongs to the already-parked transition, not the next
    // agent launch.
    ctl.suspend.store(true, Ordering::SeqCst);
    ctl.resume.store(true, Ordering::SeqCst);
    wait_until(
        &phases,
        |states| states.iter().filter(|state| state.as_str() == "claude").count() >= 2,
        Duration::from_secs(3),
    );
    std::thread::sleep(Duration::from_millis(500));
    let reparks = phases.lock().unwrap().iter().filter(|state| *state == "suspended").count();
    if reparks > 1 {
        ctl.resume.store(true, Ordering::SeqCst);
    }
    let outcome = handle.join().unwrap();

    assert!(matches!(outcome, SuperviseOutcome::CleanExit));
    assert_eq!(reparks, 1, "a duplicate suspend request leaked into the resumed launch");
    assert_eq!(log_lines(&root).len(), 2);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn isolated_delegated_cgroup_places_workloads_and_weights_sessions() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    assert_private_root_socket(&root, &socket);

    let claude_path = write_sleeping_fake_claude(&root);
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(claude_path);
    store.save_config(&config).unwrap();

    let daemon = start_required_delegated_daemon(&root, &socket);
    let service_root = daemon
        .delegated_root
        .as_ref()
        .expect("required delegated daemon must expose its cgroup root")
        .clone();
    eprintln!(
        "private cgroup proof: root={} socket={} cgroup={}",
        root.display(),
        socket.display(),
        service_root.display(),
    );

    create_private_session(&root, &socket, "foreground");
    create_private_session(&root, &socket, "background");
    wait_for_session(&socket, "foreground", |info| {
        info.run_state.as_deref() == Some("claude")
    });
    wait_for_session(&socket, "background", |info| {
        info.run_state.as_deref() == Some("claude")
    });

    send_control(&socket, ControlMsg::Focus { name: "foreground".into() });
    let foreground_slot = store.read_session("foreground").unwrap().unwrap().slot;
    let background_slot = store.read_session("background").unwrap().unwrap().slot;
    let foreground = service_root.join(format!("session-{foreground_slot}"));
    let background = service_root.join(format!("session-{background_slot}"));
    eprintln!(
        "private cgroup proof: foreground-slot={foreground_slot} background-slot={background_slot}",
    );

    for (label, slot, session) in [
        ("foreground", foreground_slot, foreground.as_path()),
        ("background", background_slot, background.as_path()),
    ] {
        wait_for_cgroup_populated(&session.join("supervisor"), true, label);
        wait_for_cgroup_populated(&session.join("workload"), true, label);
        assert_cgroup_has_pids(
            &session.join("supervisor"),
            &format!("session-{slot}/supervisor"),
        );
        assert_cgroup_has_pids(
            &session.join("workload"),
            &format!("session-{slot}/workload"),
        );
    }

    wait_for_control_value(&service_root.join("_daemon/cpu.weight"), "10000");
    wait_for_control_value(&foreground.join("cpu.weight"), "1000");
    wait_for_control_value(&background.join("cpu.weight"), "100");
    eprintln!(
        "private cgroup proof: weights daemon=10000 foreground=1000 background=100",
    );

    send_control(&socket, ControlMsg::Kill { name: "foreground".into() });
    send_control(&socket, ControlMsg::Kill { name: "background".into() });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !detailed_sessions(&socket).is_empty() {
        assert!(Instant::now() < deadline, "private sessions were not removed");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(daemon);
    let deadline = Instant::now() + Duration::from_secs(5);
    while service_root.exists() {
        assert!(Instant::now() < deadline, "private cgroup was not removed");
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!("private cgroup proof: cleanup removed {}", service_root.display());
}

#[cfg(target_os = "linux")]
fn type_line(socket: &Path, name: &str, line: &str) {
    let mut stream = UnixStream::connect(socket).unwrap();
    let frame = Frame::Data { session: name.into(), bytes: format!("{line}\r").into_bytes() };
    stream.write_all(&proto::encode(&frame)).unwrap();
    stream.flush().unwrap();
    // The daemon handles this connection's frames in order, so a reply to a
    // later one proves the line was taken before the socket closes.
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions))).unwrap();
    let mut buf = [0u8; 4096];
    assert!(stream.read(&mut buf).unwrap() > 0);
}

/// Files a job reads and writes count towards its pane, but the kernel can
/// drop them. Reading more than the limit must never get the job killed.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn a_job_that_streams_a_file_twice_its_limit_is_not_killed() {
    let _exec_guard = exec_guard();
    // The file goes on disk: the system temp dir is often tmpfs, where a file
    // IS memory and really can't be dropped.
    let disk = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.memory.pane_max_mb = Some(512);
    store.save_config(&config).unwrap();

    let daemon = start_required_delegated_daemon(&root, &socket);
    let service_root = daemon.delegated_root.as_ref().unwrap().clone();
    create_private_session_of_kind(&root, &socket, "stream", "shell");
    let info = wait_for_session(&socket, "stream", |info| info.alive);
    assert_eq!(info.memory_limit_kb, 512 * 1024);
    let workload = service_root.join(format!("session-{}/workload", info.slot));
    assert_eq!(fs::read_to_string(workload.join("memory.max")).unwrap().trim(), "536870912");
    assert_eq!(fs::read_to_string(workload.join("memory.swap.max")).unwrap().trim(), "67108864");

    type_line(
        &socket,
        "stream",
        // Fast writes are the hard part: unsaved data fills the limit before
        // the kernel starts saving it. That killed about half of single runs
        // before the slow-down zone existed, hence the rounds.
        &format!(
            "cd '{}'; dd if=/dev/zero of=big bs=1M count=1024 && cat big >/dev/null && \
             for round in 1 2 3 4 5; do dd if=/dev/zero of=big bs=1M count=640 || break; done; \
             echo done-$? > result",
            disk.path().display()
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let events = fs::read_to_string(workload.join("memory.events.local")).unwrap();
        assert!(events.lines().any(|line| line == "oom_kill 0"), "a job was killed: {events}");
        if let Ok(result) = fs::read_to_string(disk.path().join("result")) {
            if result.ends_with('\n') {
                assert_eq!(result.trim(), "done-0");
                break;
            }
        }
        assert!(Instant::now() < deadline, "the job never finished: {events}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let peak: u64 =
        fs::read_to_string(workload.join("memory.peak")).unwrap().trim().parse().unwrap();
    assert!(peak > 400 * 1024 * 1024, "the job never came near the limit: {peak}");
    send_control(&socket, ControlMsg::Kill { name: "stream".into() });
}

/// The next guard event on a connection that asked for them.
#[cfg(target_os = "linux")]
fn wait_for_guard_event(stream: &mut UnixStream, timeout: Duration) -> ControlMsg {
    let deadline = Instant::now() + timeout;
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    loop {
        while let Some(frame) = decoder.next_frame().unwrap() {
            if let Frame::Control(event @ ControlMsg::MemoryGuard { .. }) = frame {
                return event;
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "no memory guard event arrived");
        stream.set_read_timeout(Some(left)).unwrap();
        let read = stream.read(&mut buf).expect("no memory guard event arrived");
        decoder.feed(&buf[..read]);
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn a_runaway_job_is_killed_and_named_while_its_shell_lives() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.memory.pane_max_mb = Some(512);
    store.save_config(&config).unwrap();
    // About 100 MB/s, so that the daemon sees it grow, as with a real leak.
    fs::write(
        root.join("leak.py"),
        "import time\nkeep = []\nwhile True:\n    keep.append(bytearray(b'x') * (10 << 20))\n    time.sleep(0.1)\n",
    )
    .unwrap();

    let _daemon = start_required_delegated_daemon(&root, &socket);
    create_private_session_of_kind(&root, &socket, "leak", "shell");
    wait_for_session(&socket, "leak", |info| info.alive);
    let mut events = UnixStream::connect(&socket).unwrap();
    events
        .write_all(&proto::encode(&Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 })))
        .unwrap();

    type_line(&socket, "leak", "python3 -I leak.py; echo ended-$? > ended");
    let ControlMsg::MemoryGuard { kind, name, job, limit_kb, suggested_limit_kb, .. } =
        wait_for_guard_event(&mut events, Duration::from_secs(40))
    else {
        unreachable!()
    };
    assert_eq!(kind, proto::MemoryGuardKind::JobKilled);
    assert_eq!(name.as_deref(), Some("leak"));
    assert_eq!((limit_kb, suggested_limit_kb), (512 * 1024, 1024 * 1024));
    let job = job.unwrap();
    assert!(job.label.starts_with("python") && job.certain, "{job:?}");
    assert!(job.rss_kb > 256 * 1024, "{job:?}");

    // 137: killed. The shell itself carries on.
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(root.join("ended")).ok().as_deref() != Some("ended-137\n") {
        assert!(Instant::now() < deadline, "the shell did not go on after its job was killed");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_for_session(&socket, "leak", |_| true).alive);

    // The recorder runs in the same daemon and sees the real system.
    let history = fs::read_dir(root.join("memory-history")).unwrap().next().unwrap().unwrap();
    let body = fs::read_to_string(history.path()).unwrap();
    let record: amber::memory_history::HistoryRecord =
        serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert!(record.total_kb > record.available_kb && record.available_kb > 0, "{record:?}");
    assert!(!record.outside.is_empty(), "{record:?}");
    println!("recorded: {record:?}");
    send_control(&socket, ControlMsg::Kill { name: "leak".into() });
}

/// The agent grows past the pane's limit whenever the test says so.
#[cfg(target_os = "linux")]
fn write_growing_fake_claude(root: &Path) -> PathBuf {
    let claude_path = write_sleeping_fake_claude(root);
    fs::write(
        &claude_path,
        r#"#!/bin/sh
echo "$@" >> "$AMBER_STATE_DIR/claude_argv.log"
echo "agent-run-$(wc -l < "$AMBER_STATE_DIR/claude_argv.log")"
sleep 987 &
echo $! > "$AMBER_STATE_DIR/helper"
while [ ! -e "$AMBER_STATE_DIR/grow" ]; do sleep 0.05; done
rm "$AMBER_STATE_DIR/grow"
exec python3 -I -c 'import time
keep = []
for _ in range(80):
    keep.append(bytearray(b"x") * (10 << 20))
    time.sleep(0.02)
time.sleep(60)'
"#,
    )
    .unwrap();
    claude_path
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn an_agent_killed_by_its_limit_resumes_the_same_conversation() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(write_growing_fake_claude(&root));
    config.memory.pane_max_mb = Some(512);
    store.save_config(&config).unwrap();

    let _daemon = start_required_delegated_daemon(&root, &socket);
    create_private_session(&root, &socket, "grow");
    let mut events = UnixStream::connect(&socket).unwrap();
    events
        .write_all(&proto::encode(&Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 })))
        .unwrap();
    let wait_for_run = |run: usize| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while log_lines(&root).len() < run {
            assert!(Instant::now() < deadline, "the agent was not started a {run}. time");
            std::thread::sleep(Duration::from_millis(20));
        }
        wait_for_session(&socket, "grow", |info| info.run_state.as_deref() == Some("claude"));
    };
    let grow = || fs::write(root.join("grow"), "").unwrap();

    wait_for_run(1);
    store
        .write_claude(
            "grow",
            &ClaudeMeta {
                session_file: None,
                agent_kind: None,
                session_id: "the-conversation".into(),
                cwd: root.clone(),
                updated: 1,
            },
        )
        .unwrap();
    let helper = fs::read_to_string(root.join("helper")).unwrap();
    // The daemon looks once a second. It has to have seen this agent running.
    std::thread::sleep(Duration::from_millis(1_500));
    grow();
    let ControlMsg::MemoryGuard { kind, name, job, limit_kb, .. } =
        wait_for_guard_event(&mut events, Duration::from_secs(20))
    else {
        unreachable!()
    };
    assert_eq!(kind, proto::MemoryGuardKind::AgentKilled, "{job:?}");
    assert_eq!((name.as_deref(), limit_kb), (Some("grow"), 512 * 1024));

    wait_for_run(2);
    let second = log_lines(&root)[1].clone();
    assert!(second.contains("--resume the-conversation"), "{second}");
    assert!(
        !Path::new("/proc").join(helper.trim()).exists(),
        "what the dead agent had started is still running",
    );

    // Dying again so soon means it doesn't fit: the pane waits for the user.
    std::thread::sleep(Duration::from_millis(1_500));
    grow();
    let ControlMsg::MemoryGuard { kind, .. } =
        wait_for_guard_event(&mut events, Duration::from_secs(30))
    else {
        unreachable!()
    };
    assert_eq!(kind, proto::MemoryGuardKind::AgentParked);
    wait_for_session(&socket, "grow", |info| info.run_state.as_deref() == Some("resource-suspended"));

    let before = log_lines(&root).len();
    send_control(&socket, ControlMsg::Resume { name: "grow".into() });
    wait_for_run(before + 1);
    let last = log_lines(&root).pop().unwrap();
    assert!(last.contains("--resume the-conversation"), "{last}");

    // Nothing the pane showed was lost on the way.
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .write_all(&proto::encode(&Frame::Control(ControlMsg::DumpBacklog { name: "grow".into() })))
        .unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let shown = loop {
        match decoder.next_frame().unwrap() {
            Some(Frame::Backlog { bytes, .. }) => break String::from_utf8_lossy(&bytes).into_owned(),
            Some(_) => {}
            None => {
                let read = stream.read(&mut buf).unwrap();
                assert!(read > 0, "the daemon closed the connection");
                decoder.feed(&buf[..read]);
            }
        }
    };
    assert!(shown.contains("agent-run-1") && shown.contains("agent-run-2"), "{shown}");
    send_control(&socket, ControlMsg::Kill { name: "grow".into() });
}

/// Tell a daemon started after the first call how much memory is left on a
/// machine of 32 GiB. Always the same length and never empty, so the daemon
/// can't read half of it.
#[cfg(target_os = "linux")]
fn set_free_mib(root: &Path, mib: u64) {
    let body = format!("MemTotal: 33554432 kB\nMemAvailable: {:>9} kB\n", mib * 1024);
    let mut options = fs::OpenOptions::new();
    let options = options.create(true).truncate(false).write(true);
    let mut file = options.open(root.join("meminfo")).unwrap();
    file.write_all(body.as_bytes()).unwrap();
}

/// Let the machine run out of memory exactly as fast as the pane grows, until
/// the pane is paused.
#[cfg(target_os = "linux")]
fn run_low_until_paused(root: &Path, socket: &Path, workload: &Path, name: &str) -> SessionInfo {
    let used_mib = || {
        let bytes = fs::read_to_string(workload.join("memory.current")).unwrap();
        bytes.trim().parse::<u64>().unwrap() >> 20
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    // The pause line is at 2,621 MiB.
    let free_mib = 3_000 + used_mib();
    loop {
        set_free_mib(root, free_mib.saturating_sub(used_mib()));
        let sessions = detailed_sessions(socket);
        if let Some(info) = sessions.into_iter().find(|s| s.name == name && s.paused.is_some()) {
            return info;
        }
        assert!(Instant::now() < deadline, "the pane was never paused, at {} MiB", used_mib());
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[cfg(target_os = "linux")]
fn is_frozen(workload: &Path) -> bool {
    fs::read_to_string(workload.join("cgroup.freeze")).unwrap().trim() == "1"
}

/// Grows by about 200 MB/s to 900 MB and then stays there.
#[cfg(target_os = "linux")]
const GROW: &str = "import time\nkeep = []\nfor _ in range(90):\n    \
    keep.append(bytearray(b'x') * (10 << 20))\n    time.sleep(0.05)\ntime.sleep(60)\n";

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn a_runaway_pane_is_paused_and_goes_on_without_its_biggest_job() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    set_free_mib(&root, 16_000);
    fs::write(root.join("grow.py"), GROW).unwrap();

    let daemon = start_required_delegated_daemon(&root, &socket);
    let service_root = daemon.delegated_root.as_ref().unwrap();
    create_private_session_of_kind(&root, &socket, "grow", "shell");
    let info = wait_for_session(&socket, "grow", |info| info.alive);
    let workload = service_root.join(format!("session-{}/workload", info.slot));
    let mut events = UnixStream::connect(&socket).unwrap();
    events
        .write_all(&proto::encode(&Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 })))
        .unwrap();
    type_line(&socket, "grow", "python3 -I grow.py; echo ended-$? > ended");
    run_low_until_paused(&root, &socket, &workload, "grow");
    assert!(is_frozen(&workload));

    let ControlMsg::MemoryGuard { kind, name, job, .. } =
        wait_for_guard_event(&mut events, Duration::from_secs(5))
    else {
        unreachable!()
    };
    assert_eq!((kind, name.as_deref()), (proto::MemoryGuardKind::Paused, Some("grow")));
    assert!(job.unwrap().label.starts_with("python"));
    let info = wait_for_session(&socket, "grow", |_| true).paused.unwrap();
    println!("paused: {info:?}");
    assert!(info.grew_kb >= 256 * 1024 && info.auto_resume && !info.can_freeze, "{info:?}");
    assert!(info.biggest.unwrap().rss_kb >= 256 * 1024);
    let since = info.since;

    // Really stopped: it would have grown by 200 MB otherwise.
    let used_mib = || {
        let bytes = fs::read_to_string(workload.join("memory.current")).unwrap();
        bytes.trim().parse::<u64>().unwrap() >> 20
    };
    let before = used_mib();
    std::thread::sleep(Duration::from_secs(1));
    assert!(used_mib() < before + 10, "{before} -> {}", used_mib());
    assert!(!root.join("ended").exists());

    let action = proto::PauseAction::StopBiggestJob;
    send_control(&socket, ControlMsg::ResolvePause { name: "grow".into(), action, since });
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(root.join("ended")).ok().as_deref() != Some("ended-137\n") {
        assert!(Instant::now() < deadline, "the shell did not go on without its job");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!is_frozen(&workload));
    assert_eq!(wait_for_session(&socket, "grow", |_| true).paused, None);

    // A paused process can't act on being asked to stop, so the daemon has to
    // resume it first or systemd waits in vain.
    fs::write(workload.join("cgroup.freeze"), "1").unwrap();
    let TestDaemon::PrivateSystemd(unit) = &daemon._handle else { unreachable!() };
    let systemctl = |action| Command::new("systemctl").args(["--user", action, &unit.unit]).status();
    assert!(systemctl("stop").unwrap().success());
    let log = Command::new("journalctl")
        .args(["--user", "--no-pager", "--output=cat", "--user-unit", &unit.unit])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(log.contains("Stopped") && !log.contains("timed out"), "{log}");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn protecting_a_paused_pane_resumes_it_for_good() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    set_free_mib(&root, 16_000);
    fs::write(root.join("grow.py"), GROW).unwrap();

    let daemon = start_required_delegated_daemon(&root, &socket);
    let service_root = daemon.delegated_root.as_ref().unwrap();
    create_private_session_of_kind(&root, &socket, "grow", "shell");
    let info = wait_for_session(&socket, "grow", |info| info.alive);
    let workload = service_root.join(format!("session-{}/workload", info.slot));
    type_line(&socket, "grow", "python3 -I grow.py; echo ended-$? > ended");
    run_low_until_paused(&root, &socket, &workload, "grow");
    assert!(is_frozen(&workload));

    let protect = |protected| {
        send_control(&socket, ControlMsg::SetProtected { name: "grow".into(), protected });
    };
    protect(true);
    wait_for_session(&socket, "grow", |info| info.protected && info.paused.is_none());
    assert!(!is_frozen(&workload));
    // Memory keeps running out while the pane grows, and it is left alone.
    for step in 0..12 {
        set_free_mib(&root, 2_000 - 100 * step);
        std::thread::sleep(Duration::from_millis(250));
        assert!(!is_frozen(&workload), "paused again in step {step}");
    }
}

/// Other signals would take effect whenever the pane goes on, when nobody
/// expects them any more.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn a_process_in_a_paused_pane_can_only_be_ended() {
    use amber_core::tasks::TaskSignal;
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    set_free_mib(&root, 16_000);
    fs::write(root.join("grow.py"), GROW).unwrap();
    let daemon = start_required_delegated_daemon(&root, &socket);
    create_private_session_of_kind(&root, &socket, "grow", "shell");
    let info = wait_for_session(&socket, "grow", |info| info.alive);
    let workload = daemon.delegated_root.as_ref().unwrap();
    let workload = workload.join(format!("session-{}/workload", info.slot));
    type_line(&socket, "grow", "python3 -I grow.py");
    run_low_until_paused(&root, &socket, &workload, "grow");

    let pids = fs::read_to_string(workload.join("cgroup.procs")).unwrap();
    let mut pids = pids.lines().map(|pid| pid.parse::<u32>().unwrap());
    let is_python = |pid: &u32| {
        fs::read_to_string(format!("/proc/{pid}/comm")).unwrap().starts_with("python")
    };
    let pid = pids.find(is_python).unwrap();
    let start_time = amber::procinfo::process_start_time(pid).unwrap();
    let act = |action, whole_tree| {
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let pane = "grow".to_string();
        let request =
            ControlMsg::TaskAction { request_id: 1, pane, pid, start_time, whole_tree, action };
        stream.write_all(&proto::encode(&Frame::Control(request))).unwrap();
        let mut decoder = Decoder::new();
        let mut buf = [0u8; 8192];
        loop {
            match decoder.next_frame().unwrap() {
                Some(Frame::Control(ControlMsg::TaskActionDone { reached, error, .. })) => {
                    return error.map_or(Ok(reached), Err);
                }
                Some(_) => {}
                None => {
                    let read = stream.read(&mut buf).unwrap();
                    assert!(read > 0, "the daemon closed the connection");
                    decoder.feed(&buf[..read]);
                }
            }
        }
    };
    let refused = "This pane is paused because memory is low. Continue it first.";
    for action in [TaskSignal::Pause, TaskSignal::Continue, TaskSignal::Interrupt] {
        assert_eq!(act(action, false), Err(refused.into()));
    }
    assert!(is_frozen(&workload));
    assert_eq!(act(TaskSignal::ForceEnd, true), Ok(1));
    // Its shell is paused and can't clean up after it, but its memory is free.
    let used_mib = || {
        let bytes = fs::read_to_string(workload.join("memory.current")).unwrap();
        bytes.trim().parse::<u64>().unwrap() >> 20
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while used_mib() > 100 {
        assert!(Instant::now() < deadline, "{} MiB are still in use", used_mib());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(is_frozen(&workload), "ending one process doesn't continue the others");
    assert_eq!(act(TaskSignal::ForceEnd, false), Err("That process has already ended.".into()));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn freezing_a_paused_agent_then_unfreezing_starts_it_running() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(write_growing_fake_claude(&root));
    store.save_config(&config).unwrap();
    set_free_mib(&root, 16_000);

    let daemon = start_required_delegated_daemon(&root, &socket);
    let service_root = daemon.delegated_root.as_ref().unwrap();
    create_private_session(&root, &socket, "agent");
    let info =
        wait_for_session(&socket, "agent", |info| info.run_state.as_deref() == Some("claude"));
    let workload = service_root.join(format!("session-{}/workload", info.slot));
    store
        .write_claude(
            "agent",
            &ClaudeMeta {
                session_file: None,
                agent_kind: None,
                session_id: "the-conversation".into(),
                cwd: root.clone(),
                updated: 1,
            },
        )
        .unwrap();
    // The daemon looks once a second whether there is a conversation.
    std::thread::sleep(Duration::from_millis(1_500));
    fs::write(root.join("grow"), "").unwrap();
    let info = run_low_until_paused(&root, &socket, &workload, "agent");
    let pause = info.paused.unwrap();
    assert!(pause.can_freeze);

    let action = proto::PauseAction::Freeze;
    let since = pause.since;
    send_control(&socket, ControlMsg::ResolvePause { name: "agent".into(), action, since });
    let info =
        wait_for_session(&socket, "agent", |info| info.run_state.as_deref() == Some("suspended"));
    assert_eq!(info.paused, None);
    assert!(!is_frozen(&workload), "the next agent would never run");
    assert_eq!(workload_populated(&workload), Some(false));

    set_free_mib(&root, 16_000);
    let runs = log_lines(&root).len();
    send_control(&socket, ControlMsg::Resume { name: "agent".into() });
    let deadline = Instant::now() + Duration::from_secs(5);
    while log_lines(&root).len() == runs {
        assert!(Instant::now() < deadline, "the agent did not run again");
        std::thread::sleep(Duration::from_millis(20));
    }
    let last = log_lines(&root).pop().unwrap();
    assert!(last.contains("--resume the-conversation"), "{last}");
    assert!(!is_frozen(&workload));
    send_control(&socket, ControlMsg::Kill { name: "agent".into() });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn a_daemon_killed_while_a_pane_is_paused_restarts_clean() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    set_free_mib(&root, 16_000);
    fs::write(root.join("grow.py"), GROW).unwrap();

    let daemon = start_required_delegated_daemon(&root, &socket);
    let service_root = daemon.delegated_root.as_ref().unwrap();
    create_private_session_of_kind(&root, &socket, "pane", "shell");
    let info = wait_for_session(&socket, "pane", |info| info.alive);
    let workload = service_root.join(format!("session-{}/workload", info.slot));
    type_line(&socket, "pane", "python3 -I grow.py");
    run_low_until_paused(&root, &socket, &workload, "pane");
    set_free_mib(&root, 16_000);

    let TestDaemon::PrivateSystemd(unit) = &daemon._handle else { unreachable!() };
    let pid_of_daemon = || fs::read_to_string(service_root.join("_daemon/cgroup.procs"));
    let first = pid_of_daemon().unwrap();
    let killed = Command::new("systemctl")
        .args(["--user", "kill", "--signal=KILL", "--kill-whom=main", &unit.unit])
        .status()
        .unwrap();
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(20);
    while pid_of_daemon().ok().is_none_or(|pid| pid.is_empty() || pid == first)
        || UnixStream::connect(&socket).is_err()
    {
        assert!(Instant::now() < deadline, "the daemon did not come back");
        std::thread::sleep(Duration::from_millis(50));
    }

    let info = wait_for_session(&socket, "pane", |info| info.alive);
    assert_eq!(info.paused, None);
    let workload = service_root.join(format!("session-{}/workload", info.slot));
    assert!(!is_frozen(&workload));
    type_line(&socket, "pane", "echo back > back");
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(root.join("back")).ok().as_deref() != Some("back\n") {
        assert!(Instant::now() < deadline, "the restored pane does not run");
        std::thread::sleep(Duration::from_millis(20));
    }
    send_control(&socket, ControlMsg::Kill { name: "pane".into() });
}

/// Quitting an agent leaves a shell. What the user runs in that shell must be
/// limited like in any other pane.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires user systemd with delegated cgroup controllers; run explicitly for private Linux proof"]
fn the_shell_after_an_agent_is_under_the_pane_limit() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    mark_private_test_root(&root);
    let socket = root.join("amberd.sock");
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(write_fake_claude(&root, 0));
    store.save_config(&config).unwrap();

    let _daemon = start_required_delegated_daemon(&root, &socket);
    create_private_session(&root, &socket, "quit");
    let info = wait_for_session(&socket, "quit", |info| {
        info.run_state.as_deref() == Some("shell-fallback")
    });
    type_line(&socket, "quit", &format!("cat /proc/self/cgroup > '{}/where'", root.display()));
    let deadline = Instant::now() + Duration::from_secs(10);
    let place = loop {
        match fs::read_to_string(root.join("where")) {
            Ok(place) if place.ends_with('\n') => break place,
            _ => assert!(Instant::now() < deadline, "the shell never answered"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(place.trim().ends_with(&format!("session-{}/workload", info.slot)), "{place}");
    send_control(&socket, ControlMsg::Kill { name: "quit".into() });
}

#[test]
fn suspend_reclaims_a_stubborn_descendant_before_reporting_suspended() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let socket = root.join("amberd.sock");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude_path = bin.join("claude");
    fs::write(
        &claude_path,
        r#"#!/bin/sh
echo "$@" >> "$AMBER_STATE_DIR/claude_argv.log"
count=$(wc -l < "$AMBER_STATE_DIR/claude_argv.log")
if [ "$count" -eq 1 ]; then
  python3 -c 'import os,signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); open(os.environ["AMBER_STATE_DIR"]+"/stubborn.pid","w").write(str(os.getpid())); payload=bytearray(1024*1024); time.sleep(60)' &
  wait
else
  sleep 2
fi
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    StateStore::new(&root)
        .write_claude(
            "work",
            &ClaudeMeta { session_file: None, agent_kind: None,
                session_id: "conv-42".to_string(),
                cwd: root.clone(),
                updated: 1,
            },
        )
        .unwrap();
    let store = StateStore::new(&root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(claude_path);
    store.save_config(&config).unwrap();
    let daemon = start_test_daemon(&root, &socket);
    let create = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["create", "work", "--cwd"])
        .arg(&root)
        .args(["--kind", "claude", "--socket"])
        .arg(&socket)
        .output()
        .unwrap();
    assert!(
        create.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&create.stderr)
    );
    wait_for_session(&socket, "work", |info| info.run_state.as_deref() == Some("claude"));
    eprintln!(
        "amber task4 test: {}",
        if daemon.delegated_root.is_some() {
            "exercising delegated workload cgroup"
        } else {
            "delegated cgroup unavailable; exercising process-tree fallback"
        }
    );

    let pid_path = root.join("stubborn.pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    let stubborn_pid: i32 = loop {
        if let Ok(text) = fs::read_to_string(&pid_path) {
            if let Ok(pid) = text.trim().parse() {
                break pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "stubborn descendant never published its pid"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    #[cfg(target_os = "linux")]
    let delegated_workload = daemon.delegated_root.as_ref().map(|root| {
        let slot = store.read_session("work").unwrap().unwrap().slot;
        let workload = root.join(format!("session-{slot}/workload"));
        assert!(workload.is_dir(), "delegated workload leaf was not created");
        let deadline = Instant::now() + Duration::from_secs(5);
        while workload_populated(&workload) != Some(true) {
            assert!(Instant::now() < deadline, "agent never entered delegated workload");
            std::thread::sleep(Duration::from_millis(20));
        }
        workload
    });

    send_control(&socket, ControlMsg::Suspend { name: "work".into() });
    let suspended =
        wait_for_session(&socket, "work", |info| info.run_state.as_deref() == Some("suspended"));
    assert!(suspended.alive, "the supervisor exited instead of parking");

    #[cfg(target_os = "linux")]
    if let Some(workload) = &delegated_workload {
        let deadline = Instant::now() + Duration::from_secs(5);
        while workload_populated(workload) != Some(false) {
            assert!(Instant::now() < deadline, "delegated workload stayed recursively populated");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let reclaimed = loop {
        let alive = unsafe { libc::kill(stubborn_pid, 0) } == 0;
        if !alive || Instant::now() >= deadline {
            break !alive;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !reclaimed {
        unsafe { libc::kill(stubborn_pid, libc::SIGKILL) };
    }
    assert!(reclaimed, "suspend reported success while a descendant survived");

    send_control(&socket, ControlMsg::Resume { name: "work".into() });
    wait_for_session(&socket, "work", |info| info.run_state.as_deref() == Some("claude"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while log_lines(&root).len() < 2 {
        assert!(Instant::now() < deadline, "agent did not relaunch after resume");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(log_lines(&root)[1].contains("--resume conv-42"));

    send_control(&socket, ControlMsg::Kill { name: "work".into() });
    let deadline = Instant::now() + Duration::from_secs(5);
    while detailed_sessions(&socket).iter().any(|info| info.name == "work") {
        assert!(Instant::now() < deadline, "test session was not removed");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(daemon);
}

#[test]
fn shell_fallback_ignores_late_supervisor_signals() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let claude_path = write_fake_claude(root, 0);
    let fallback = root.join("fallback-shell");
    fs::write(
        &fallback,
        "#!/bin/sh\n: > \"$AMBER_STATE_DIR/fallback-ready\"\nwhile :; do sleep 1; done\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fallback, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let store = StateStore::new(root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(claude_path);
    store.save_config(&config).unwrap();

    // `amber run` now flushes ordered run-state reports before exec'ing the
    // shell. This focused signal test has no real daemon/session manager, so a
    // tiny protocol-faithful peer acknowledges the expected running + terminal
    // reports instead of accidentally testing an absent socket.
    let report_socket = root.join("report.sock");
    let listener = std::os::unix::net::UnixListener::bind(&report_socket).unwrap();
    let ack_server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut decoder = Decoder::new();
            let mut buf = [0u8; 4096];
            let (name, seq) = loop {
                if let Some(Frame::Control(ControlMsg::ReportRunState { name, seq, .. })) =
                    decoder.next_frame().unwrap()
                {
                    break (name, seq);
                }
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "reporter closed before sending a run-state frame");
                decoder.feed(&buf[..n]);
            };
            stream
                .write_all(&proto::encode(&Frame::Control(ControlMsg::RunStateAck {
                    name,
                    seq,
                })))
                .unwrap();
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["run", "work", "--kind", "claude"])
        .env("AMBER_STATE_DIR", root)
        .env("AMBER_SOCK", &report_socket)
        .env("SHELL", &fallback)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ready = root.join("fallback-ready");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "supervisor never entered shell fallback");
        std::thread::sleep(Duration::from_millis(20));
    }
    ack_server.join().unwrap();

    for signal in [libc::SIGUSR1, libc::SIGUSR2] {
        assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
        std::thread::sleep(Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none(), "fallback died from signal {signal}");
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

/// Ctrl-C during a not-yet-raw resume (Codex sits on "Resuming session…" with
/// ISIG still on) is delivered to the whole foreground process group. That
/// group includes `amber run`. The interrupt must stop the agent and leave the
/// supervisor in a shell; if the supervisor dies, the daemon reaps the session
/// and deletes the conversation recording with the pane.
#[test]
fn interrupt_during_resume_keeps_the_pane_and_recording() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let claude_path = bin_dir.join("claude");
    fs::write(
        &claude_path,
        "#!/bin/sh\necho \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\ntouch \"$AMBER_STATE_DIR/agent-ready\"\nexec sleep 300\n",
    )
    .unwrap();
    let fallback = root.join("fallback-shell");
    fs::write(
        &fallback,
        "#!/bin/sh\n: > \"$AMBER_STATE_DIR/fallback-ready\"\nwhile :; do sleep 1; done\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&fallback, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let store = StateStore::new(root);
    let mut config = store.load_config().unwrap();
    config.claude_path = Some(claude_path);
    store.save_config(&config).unwrap();
    let kept_id = "01a1kept-resume-id";
    store
        .write_claude(
            "work",
            &ClaudeMeta {
                session_id: kept_id.to_string(),
                cwd: root.to_path_buf(),
                updated: 1,
                session_file: None,
                agent_kind: None,
            },
        )
        .unwrap();

    let report_socket = root.join("report.sock");
    let listener = std::os::unix::net::UnixListener::bind(&report_socket).unwrap();
    let ack_server = std::thread::spawn(move || {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let mut decoder = Decoder::new();
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_secs(5);
            let acked = loop {
                if let Some(Frame::Control(ControlMsg::ReportRunState { name, seq, .. })) =
                    decoder.next_frame().unwrap()
                {
                    break Some((name, seq));
                }
                if Instant::now() >= deadline {
                    break None;
                }
                stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => decoder.feed(&buf[..n]),
                }
            };
            if let Some((name, seq)) = acked {
                let _ = stream.write_all(&proto::encode(&Frame::Control(ControlMsg::RunStateAck {
                    name,
                    seq,
                })));
            }
        }
    });

    let stderr_path = root.join("supervisor.err");
    let stderr = fs::File::create(&stderr_path).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_amber"));
    command
        .args(["run", "work", "--kind", "claude"])
        .env("AMBER_STATE_DIR", root)
        .env("AMBER_SOCK", &report_socket)
        .env("SHELL", &fallback)
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    // SAFETY: setpgid(0, 0) is async-signal-safe and runs before the
    // supervisor starts. It makes this process the group leader so the later
    // killpg matches a real pty session's foreground group.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();

    let ready = root.join("agent-ready");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "supervisor exited before the agent started"
        );
        assert!(Instant::now() < deadline, "agent never started");
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(
        unsafe { libc::killpg(child.id() as i32, libc::SIGINT) },
        0,
        "could not interrupt the session process group"
    );

    let fallback_ready = root.join("fallback-ready");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fallback_ready.exists() {
        let status = child.try_wait().unwrap();
        assert!(
            status.is_none(),
            "Ctrl-C killed the supervisor ({status:?}); the daemon would reap the pane and delete its recording"
        );
        assert!(Instant::now() < deadline, "interrupt did not drop the pane to a shell");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "pane process exited after reaching the shell"
    );
    let recording = store.read_claude("work").unwrap().expect("recording deleted");
    assert_eq!(recording.session_id, kept_id);
    let err = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        err.contains(kept_id),
        "interrupt message must name the saved conversation so it can be resumed: {err}"
    );

    // `exec` keeps SIG_IGN. A second interrupt must stop the fallback shell;
    // otherwise the pane that replaced the agent ignores Ctrl-C.
    assert_eq!(
        unsafe { libc::killpg(child.id() as i32, libc::SIGINT) },
        0,
        "could not interrupt the fallback shell"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "fallback shell ignored Ctrl-C"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !status.success(),
        "fallback shell exited cleanly after Ctrl-C ({status})"
    );
    // The ack thread blocks in accept; dropping the listener is not reachable
    // from here, so detach it. The process exits with the test.
    std::mem::forget(ack_server);
}

#[test]
fn hook_subcommand_records_id() {
    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let mut child = Command::new(env!("CARGO_BIN_EXE_amber"))
        .arg("hook")
        .env("AMBER_SESSION", "w")
        .env("AMBER_STATE_DIR", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"session_id":"H1","cwd":"/tmp"}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());

    let store = StateStore::new(root);
    let meta = store.read_claude("w").unwrap().unwrap();
    assert_eq!(meta.session_id, "H1");
}

/// A `codex exec` or `claude -p` that the pane's agent starts in its own folder
/// inherits `AMBER_SESSION` and fires the same global hook. Recording its id
/// would make the pane resume the wrong conversation after a reboot.
#[test]
fn an_agent_started_by_the_panes_agent_does_not_replace_its_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let hook = |id: &str| {
        format!(r#"echo '{{"session_id":"{id}","cwd":"/work"}}' | "$HOOK" hook"#)
    };
    // Shells under the names of the programs they stand for. `amber` is where
    // the pane ends; whatever runs this test is above it.
    for (name, body) in [
        ("amber", "claude \"$BIN/claude.sh\"; true".to_string()),
        ("claude", format!("{}; sh -c 'codex \"$BIN/codex.sh\"; true'; true", hook("outer"))),
        ("codex", format!("{}; true", hook("nested"))),
    ] {
        std::os::unix::fs::symlink("/bin/sh", bin.join(name)).unwrap();
        fs::write(bin.join(format!("{name}.sh")), body).unwrap();
    }
    let output = Command::new(bin.join("amber"))
        .arg(bin.join("amber.sh"))
        .env("BIN", &bin)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOOK", env!("CARGO_BIN_EXE_amber"))
        .env("AMBER_SESSION", "w")
        .env("AMBER_STATE_DIR", root)
        .env("AMBER_SOCK", root.join("none.sock"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let recorded = StateStore::new(root).read_claude("w").unwrap().unwrap();
    assert_eq!(recorded.session_id, "outer", "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stderr).contains("started by another agent"));
}

/// M2 private-fixture experiment: a fake `claude` CLI with counted mock
/// helper starters. A standard launch starts both mock helpers; a lean
/// launch (strict empty MCP config) starts none but resumes the exact
/// recorded id through the same `--settings` hook path. Policy guards
/// (unknown/incompatible CLI, required managed servers, MCP-backed
/// permission prompts, plugin overrides, and a policy that changes by
/// resume time) must leave lean unavailable WITHOUT launching anything —
/// no silent fallback to a different tool set. This proves argv driving
/// against a fake only; it does not establish native Claude support,
/// and the production supervisor still launches Standard exclusively.
#[test]
fn lean_fake_cli_starts_no_helpers_and_preserves_exact_resume() {
    use amber::claude::{
        assess_lean_policy, claude_argv, claude_argv_for_profile_checked, write_settings,
        ClaudeStart, LeanPolicyInputs, ToolProfile,
    };

    let _exec_guard = exec_guard();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Fake CLI: logs argv (one line per startup), starts two counted mock
    // helpers on a standard launch, and starts none when the strict flag
    // is present. Helpers are bounded (0.1s) and fully reaped by `wait`.
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("claude");
    fs::write(
        &fake,
        "#!/bin/sh\n\
         echo \"$@\" >> \"$AMBER_STATE_DIR/claude_argv.log\"\n\
         start_helper() { echo \"$1\" >> \"$AMBER_STATE_DIR/helpers.log\"; sleep 0.1; }\n\
         case \" $* \" in\n\
         *\" --strict-mcp-config \"*) ;;\n\
         *) start_helper mock-mcp-a; start_helper mock-mcp-b ;;\n\
         esac\n\
         exit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // The per-session settings file (SessionStart hook) the argv points at.
    // Building either profile must leave it byte-identical.
    let settings = write_settings(root, "work", "/fake/amber hook").unwrap();
    let settings_bytes = fs::read(&settings).unwrap();
    let settings_arg = settings.to_string_lossy().to_string();

    let resume_id = "11111111-2222-3333-4444-555555555555";
    let start = ClaudeStart::Resume(resume_id.to_string());
    let clean = |supports: Option<bool>| LeanPolicyInputs {
        cli_supports_strict_mcp_config: supports,
        required_managed_servers: &[],
        mcp_backed_permission_prompts: false,
        plugin_mcp_overrides: false,
    };
    let allowed = assess_lean_policy(&clean(Some(true)));
    assert!(allowed.lean_allowed());

    let run_fake = |argv: &[String]| {
        let output = Command::new(&fake)
            .args(argv)
            .env("AMBER_STATE_DIR", root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fake claude failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let helper_count = |name: &str| match fs::read_to_string(root.join(name)) {
        Ok(s) => s.lines().count(),
        Err(_) => 0,
    };

    // Lean resume first: exact startup line, zero helpers started.
    let lean = claude_argv_for_profile_checked(&start, &settings, ToolProfile::Lean, &allowed)
        .expect("verified-clean policy must allow lean");
    run_fake(&lean);
    assert_eq!(helper_count("helpers.log"), 0, "lean must start no mock helpers");
    assert_eq!(helper_count("claude_argv.log"), 1, "lean startup must be counted once");
    assert_eq!(
        log_lines(root),
        [format!(
            "--dangerously-skip-permissions --resume {resume_id} --settings {settings_arg} \
             --strict-mcp-config --mcp-config {{\"mcpServers\":{{}}}}"
        )],
        "lean fake-CLI argv must preserve the exact resume id and hook settings"
    );

    // Standard resume through the same settings file: unchanged argv, and
    // both counted mock helpers start.
    let standard = claude_argv(&start, &settings);
    run_fake(&standard);
    assert_eq!(helper_count("helpers.log"), 2, "standard must start both mock helpers");
    assert_eq!(helper_count("claude_argv.log"), 2);
    assert_eq!(
        log_lines(root)[1],
        format!("--dangerously-skip-permissions --resume {resume_id} --settings {settings_arg}"),
        "standard fake-CLI argv must be unchanged"
    );
    assert_eq!(fs::read(&settings).unwrap(), settings_bytes, "hook settings untouched");

    // Fresh lean startup also counts and starts no helpers.
    let fresh_lean = claude_argv_for_profile_checked(
        &ClaudeStart::Fresh,
        &settings,
        ToolProfile::Lean,
        &allowed,
    )
    .expect("verified-clean policy must allow fresh lean");
    run_fake(&fresh_lean);
    assert_eq!(helper_count("helpers.log"), 2, "fresh lean must start no new helpers");
    assert_eq!(helper_count("claude_argv.log"), 3);

    // Guards: unknown/incompatible CLI, required managed server,
    // MCP-backed permission prompts, and plugin overrides each leave
    // lean unavailable, and NOTHING is launched for them (no fallback).
    let blocked: Vec<amber::claude::LeanPolicyAssessment> = vec![
        assess_lean_policy(&clean(None)),
        assess_lean_policy(&clean(Some(false))),
        assess_lean_policy(&LeanPolicyInputs {
            required_managed_servers: &["managed-tools"],
            ..clean(Some(true))
        }),
        assess_lean_policy(&LeanPolicyInputs {
            mcp_backed_permission_prompts: true,
            ..clean(Some(true))
        }),
        assess_lean_policy(&LeanPolicyInputs {
            plugin_mcp_overrides: true,
            ..clean(Some(true))
        }),
    ];
    for policy in &blocked {
        assert!(!policy.lean_allowed(), "policy must block lean: {policy:?}");
        assert_eq!(
            claude_argv_for_profile_checked(&start, &settings, ToolProfile::Lean, policy),
            None,
            "lean must be unavailable without fallback when {policy:?}"
        );
    }
    // A policy that was Allowed at first launch but is Unknown by resume
    // time blocks the resume launch the same way.
    let changed = assess_lean_policy(&clean(None));
    assert_eq!(
        claude_argv_for_profile_checked(&start, &settings, ToolProfile::Lean, &changed),
        None,
        "policy change on resume must block the lean relaunch"
    );
    assert_eq!(
        helper_count("claude_argv.log"),
        3,
        "no guarded launch (or fallback) may reach the fake CLI"
    );
    assert_eq!(helper_count("helpers.log"), 2);
}
