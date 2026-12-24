#![cfg(target_os = "linux")]

//! The task manager against real processes. The ignored tests need a user
//! systemd that delegates control groups:
//! `cargo test -p amber --test task_manager -- --ignored --test-threads=1`

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use amber::daemon::{prepare_socket, Daemon};
use amber::manager::SessionManager;
use amber::watchers::Watchers;
use amber_core::proto::{self, ControlMsg, Decoder, Frame};
use amber_core::state::{ClaudeMeta, StateStore};
use amber_core::tasks::{PaneTasks, TaskProcess, TaskSignal, TasksReport};

const WAIT: Duration = Duration::from_secs(10);

struct Client {
    stream: UnixStream,
    decoder: Decoder,
    last_id: u64,
}

impl Client {
    fn connect(socket: &Path) -> Self {
        let end = Instant::now() + WAIT;
        let stream = loop {
            match UnixStream::connect(socket) {
                Ok(stream) => break stream,
                Err(error) => assert!(Instant::now() < end, "no daemon: {error}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        stream.set_read_timeout(Some(WAIT)).unwrap();
        Self { stream, decoder: Decoder::new(), last_id: 0 }
    }

    fn send(&mut self, frame: Frame) {
        self.stream.write_all(&proto::encode(&frame)).unwrap();
    }

    fn control(&mut self) -> ControlMsg {
        let mut buf = [0u8; 65536];
        loop {
            match self.decoder.next_frame().unwrap() {
                Some(Frame::Control(msg)) => return msg,
                Some(_) => continue,
                None => {}
            }
            let n = self.stream.read(&mut buf).expect("the daemon answers in time");
            assert!(n > 0, "the daemon closed the connection");
            self.decoder.feed(&buf[..n]);
        }
    }

    fn until<T>(&mut self, mut pick: impl FnMut(ControlMsg) -> Option<T>) -> T {
        loop {
            if let Some(found) = pick(self.control()) {
                return found;
            }
        }
    }

    fn create(&mut self, name: &str, cwd: &Path) {
        self.create_kind(name, cwd, "shell");
    }

    fn create_kind(&mut self, name: &str, cwd: &Path, kind: &str) {
        self.send(Frame::Control(ControlMsg::Create {
            name: name.into(),
            cwd: cwd.to_str().unwrap().into(),
            kind: kind.into(),
            title: None,
        }));
        self.until(|msg| match msg {
            ControlMsg::Created { .. } => Some(()),
            ControlMsg::Error { msg } => panic!("{msg}"),
            _ => None,
        });
    }

    fn type_line(&mut self, name: &str, line: &str) {
        let bytes = format!("{line}\n").into_bytes();
        self.send(Frame::Data { session: name.into(), bytes });
    }

    fn ask(&mut self, id: u64, open: &[&str], history: bool) {
        let open = open.iter().map(|name| name.to_string()).collect();
        self.send(Frame::Control(ControlMsg::GetTasks { request_id: id, open, history }));
    }

    fn tasks(&mut self, open: &[&str]) -> TasksReport {
        self.last_id += 1;
        let id = self.last_id;
        self.ask(id, open, false);
        self.until(|msg| match msg {
            ControlMsg::Tasks { request_id, report } if request_id == id => Some(report),
            _ => None,
        })
    }

    fn act(&mut self, pane: &str, id: (u32, u64), action: TaskSignal, tree: bool) -> Result<u32, String> {
        self.last_id += 1;
        let request = self.last_id;
        self.send(Frame::Control(ControlMsg::TaskAction {
            request_id: request,
            pane: pane.into(),
            pid: id.0,
            start_time: id.1,
            whole_tree: tree,
            action,
        }));
        self.until(|msg| match msg {
            ControlMsg::TaskActionDone { request_id, reached, error } if request_id == request => {
                Some(error.map_or(Ok(reached), Err))
            }
            _ => None,
        })
    }

    /// The pane once `ready` holds for it.
    fn pane_when(&mut self, name: &str, ready: impl Fn(&PaneTasks) -> bool) -> PaneTasks {
        let end = Instant::now() + WAIT;
        loop {
            let report = self.tasks(&[name]);
            let pane = report.panes.into_iter().find(|pane| pane.name == name);
            if let Some(pane) = pane.clone().filter(|pane| ready(pane)) {
                return pane;
            }
            assert!(Instant::now() < end, "never ready: {pane:?}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn named<'a>(pane: &'a PaneTasks, name: &str) -> Option<&'a TaskProcess> {
    pane.processes.as_ref()?.iter().find(|process| process.name == name)
}

/// Writes every signal it gets into the file named by its first argument, and
/// starts a copy of itself for each of the others.
const RECORDER: &str = r#"
import signal, subprocess, sys
def note(text):
    with open(sys.argv[1], "a") as out:
        out.write(text + "\n")
def got(number, _):
    note(signal.Signals(number).name)
    if number == signal.SIGTERM:
        sys.exit()
for number in (signal.SIGINT, signal.SIGTERM, signal.SIGCONT):
    signal.signal(number, got)
children = [subprocess.Popen([sys.executable, sys.argv[0], name]) for name in sys.argv[2:]]
note("ready")
while True:
    signal.pause()
"#;

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the recorder with this name got, in order.
fn wait_for_signals(dir: &Path, name: &str, wanted: &[&str]) {
    let read = || std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    let wanted: String = wanted.iter().map(|line| format!("{line}\n")).collect();
    eventually(&format!("{name}: {:?}, not {wanted:?}", read()), || read() == wanted);
}

/// The process that has `text` among its arguments. Only the test looks there.
fn with_argument(pane: &PaneTasks, text: &str) -> Option<(u32, u64)> {
    pane.processes.iter().flatten().find_map(|process| {
        let line = std::fs::read(format!("/proc/{}/cmdline", process.pid)).ok()?;
        let found = line.split(|byte| *byte == 0).nth(2)? == text.as_bytes();
        found.then_some((process.pid, process.start_time))
    })
}

fn is_running(id: (u32, u64)) -> bool {
    std::fs::read_to_string(format!("/proc/{}/stat", id.0)).is_ok_and(|stat| {
        let fields: Vec<&str> = stat.rsplit(')').next().unwrap().split_whitespace().collect();
        fields[0] != "Z" && fields[19] == id.1.to_string()
    })
}

const ENDED: &str = "That process has already ended.";
const NOT_IN_PANE: &str = "That process doesn't belong to this pane.";

fn check_that_actions_reach_only_what_was_chosen(client: &mut Client, dir: &Path) {
    use TaskSignal::*;
    let pane = "amber-1-1-0-act";
    std::fs::write(dir.join("rec.py"), RECORDER).unwrap();
    client.create(pane, dir);
    client.type_line(pane, "python3 rec.py other & python3 rec.py top left right");
    for name in ["top", "left", "right", "other"] {
        wait_for_signals(dir, name, &["ready"]);
    }
    let listed = client.pane_when(pane, |pane| pane.process_count == 5);
    let id = |name: &str| with_argument(&listed, name).unwrap();
    let (top, left, right, other) = (id("top"), id("left"), id("right"), id("other"));

    assert_eq!(client.act(pane, left, Pause, false), Ok(1));
    let paused = |pane: &PaneTasks| {
        let paused = pane.processes.iter().flatten().filter(|p| p.paused);
        paused.map(|p| p.pid).collect::<Vec<_>>()
    };
    client.pane_when(pane, |pane| paused(pane) == [left.0] && pane.paused_count == 1);
    assert_eq!(client.act(pane, left, Continue, false), Ok(1));
    client.pane_when(pane, |pane| paused(pane).is_empty());
    wait_for_signals(dir, "left", &["ready", "SIGCONT"]);

    // An interrupt that Ctrl-C would send to all of them reaches one.
    assert_eq!(client.act(pane, top, Interrupt, false), Ok(1));
    wait_for_signals(dir, "top", &["ready", "SIGINT", "SIGCONT"]);

    // A paused process has to be able to react to being ended.
    assert_eq!(client.act(pane, left, Pause, false), Ok(1));
    assert_eq!(client.act(pane, left, End, false), Ok(1));
    eventually("the paused process ends", || !is_running(left));
    let log = std::fs::read_to_string(dir.join("left")).unwrap();
    assert!(log.contains("SIGTERM"), "it could clean up: {log}");

    assert_eq!(client.act(pane, top, End, true), Ok(2));
    eventually("the tree ends", || !is_running(top) && !is_running(right));
    assert!(std::fs::read_to_string(dir.join("right")).unwrap().contains("SIGTERM"));
    wait_for_signals(dir, "other", &["ready"]);
    assert_eq!(client.act(pane, top, ForceEnd, false), Err(ENDED.into()));

    assert_eq!(client.act(pane, other, ForceEnd, false), Ok(1));
    eventually("it is gone", || !is_running(other));
    wait_for_signals(dir, "other", &["ready"]);
    client.pane_when(pane, |pane| pane.process_count == 1);
}

/// The shell took the terminal back when the program was paused.
fn check_that_a_program_waiting_for_the_terminal_is_reported(client: &mut Client, dir: &Path) {
    let pane = "amber-1-1-0-fg";
    client.create(pane, dir);
    client.type_line(pane, "cat");
    let listed = client.pane_when(pane, |pane| named(pane, "cat").is_some());
    let cat = named(&listed, "cat").map(|cat| (cat.pid, cat.start_time)).unwrap();
    assert_eq!(client.act(pane, cat, TaskSignal::Pause, false), Ok(1));
    std::thread::sleep(Duration::from_millis(300));
    for tree in [false, true] {
        let stopped = client.act(pane, cat, TaskSignal::Continue, tree).unwrap_err();
        assert_eq!(stopped, "It stopped again because it needs the terminal. Type fg in the pane.");
    }
    client.type_line(pane, "fg");
    client.pane_when(pane, |pane| pane.paused_count == 0);
    assert_eq!(client.act(pane, cat, TaskSignal::ForceEnd, false), Ok(1));

    // One that doesn't read goes on, but Ctrl-C no longer reaches it.
    client.type_line(pane, "sleep 300");
    let listed = client.pane_when(pane, |pane| named(pane, "sleep").is_some());
    let sleep = named(&listed, "sleep").map(|sleep| (sleep.pid, sleep.start_time)).unwrap();
    assert_eq!(client.act(pane, sleep, TaskSignal::Pause, false), Ok(1));
    std::thread::sleep(Duration::from_millis(300));
    let background = client.act(pane, sleep, TaskSignal::Continue, false).unwrap_err();
    assert_eq!(
        background,
        "It goes on in the background. Type fg in the pane to bring it back to the front."
    );
    client.type_line(pane, "fg");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(client.act(pane, sleep, TaskSignal::Continue, false), Ok(1), "it is in front");
}

fn check_that_nothing_outside_the_pane_is_reached(client: &mut Client, dir: &Path) {
    let (pane, neighbour) = ("amber-1-1-0-act", "amber-1-1-1-next");
    for name in [pane, neighbour] {
        client.create(name, dir);
    }
    let shell = |client: &mut Client, name: &str| {
        let listed = client.pane_when(name, |pane| pane.process_count == 1);
        let shell = &listed.processes.as_ref().unwrap()[0];
        (shell.pid, shell.start_time)
    };
    let (own, next) = (shell(client, pane), shell(client, neighbour));
    let this_test = std::process::id();
    let started = amber::procinfo::process_start_time(this_test).unwrap();
    for (name, id, text) in [
        (pane, next, NOT_IN_PANE),
        (pane, (this_test, started), NOT_IN_PANE),
        (pane, (1, amber::procinfo::process_start_time(1).unwrap()), NOT_IN_PANE),
        (pane, (own.0, own.1 + 1), ENDED),
        (pane, (0, 0), ENDED),
        (pane, (u32::MAX, 0), ENDED),
        ("amber-9-9-9-gone", own, "That pane is closed."),
    ] {
        for tree in [false, true] {
            assert_eq!(client.act(name, id, TaskSignal::ForceEnd, tree), Err(text.into()), "{id:?}");
        }
    }
    assert!(is_running(own) && is_running(next));
}

fn check_that_a_program_cannot_outrun_being_ended(client: &mut Client, dir: &Path) {
    let pane = "amber-1-1-0-act";
    let program = "import subprocess, time\nfor _ in range(2000):\n    \
        subprocess.Popen(['sleep', '300'])\n    time.sleep(0.01)\n";
    std::fs::write(dir.join("many.py"), program).unwrap();
    client.create(pane, dir);
    client.type_line(pane, "python3 many.py");
    // A shell that is starting runs other programs.
    let listed = client.pane_when(pane, |pane| {
        pane.process_count > 10 && named(pane, "python3").is_some()
    });
    let top = named(&listed, "python3").unwrap();
    let reached = client.act(pane, (top.pid, top.start_time), TaskSignal::ForceEnd, true).unwrap();
    assert!(reached >= listed.process_count - 1, "all but the shell: {reached}");
    let left = client.pane_when(pane, |pane| pane.process_count == 1);
    assert_eq!(left.processes.unwrap()[0].pid, left.main.unwrap().pid, "only the shell is left");
}

fn check_that_ending_the_shell_closes_the_pane(client: &mut Client, dir: &Path) {
    let pane = "amber-1-1-0-act";
    client.create(pane, dir);
    let listed = client.pane_when(pane, |pane| pane.process_count == 1);
    let shell = &listed.processes.as_ref().unwrap()[0];
    assert_eq!(client.act(pane, (shell.pid, shell.start_time), TaskSignal::End, false), Ok(1));
    eventually("the pane closes", || client.tasks(&[]).panes.is_empty());
}

#[test]
fn actions_reach_only_what_was_chosen() {
    let daemon = daemon_inside();
    check_that_actions_reach_only_what_was_chosen(&mut Client::connect(&daemon.socket), daemon.dir.path());
}

#[test]
fn a_program_waiting_for_the_terminal_is_reported() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    check_that_a_program_waiting_for_the_terminal_is_reported(&mut client, daemon.dir.path());
}

#[test]
fn nothing_outside_the_pane_is_reached() {
    let daemon = daemon_inside();
    check_that_nothing_outside_the_pane_is_reached(&mut Client::connect(&daemon.socket), daemon.dir.path());
}

#[test]
fn a_program_cannot_outrun_being_ended() {
    let daemon = daemon_inside();
    check_that_a_program_cannot_outrun_being_ended(&mut Client::connect(&daemon.socket), daemon.dir.path());
}

#[test]
fn ending_the_shell_closes_the_pane() {
    let daemon = daemon_inside();
    check_that_ending_the_shell_closes_the_pane(&mut Client::connect(&daemon.socket), daemon.dir.path());
}

#[test]
fn every_action_is_in_the_event_journal_and_refusals_are_not() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    let pane = "amber-1-1-0-act";
    client.create(pane, daemon.dir.path());
    client.type_line(pane, "bash -c 'sleep 301 & sleep 302 & wait'");
    let sleeps = |pane: &PaneTasks| pane.processes.iter().flatten().filter(|p| p.name == "sleep").count();
    let listed = client.pane_when(pane, |pane| sleeps(pane) == 2);
    let shell = listed.main.unwrap().pid;
    let job = listed.processes.iter().flatten().find(|p| p.parent == shell).unwrap();
    let id = (job.pid, job.start_time);
    client.act(pane, (id.0, id.1 + 1), TaskSignal::Pause, false).unwrap_err();
    assert_eq!(client.act(pane, id, TaskSignal::Pause, false), Ok(1));
    assert_eq!(client.act(pane, id, TaskSignal::ForceEnd, true), Ok(3));
    let journal = StateStore::new(daemon.dir.path().join("state")).list_recovery_events(100).unwrap();
    let written: Vec<_> = journal
        .iter()
        .filter(|event| event.event == "task.signal")
        .map(|event| (event.session.as_deref(), event.detail.as_str()))
        .collect();
    assert_eq!(written, [(Some(pane), "Pause: bash"), (Some(pane), "Force end: bash and 2 it started")]);
}

#[test]
fn the_daemon_announces_the_task_manager() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    client.send(Frame::Control(ControlMsg::GetCapabilities));
    let features = client.until(|msg| match msg {
        ControlMsg::Capabilities { features, .. } => Some(features),
        _ => None,
    });
    assert!(features.iter().any(|feature| feature == proto::FEATURE_TASK_MANAGER), "{features:?}");
}

fn amber_top(socket: &Path, argument: &str) -> std::process::Output {
    let amber = env!("CARGO_BIN_EXE_amber");
    Command::new(amber).args(["top", argument, "--socket"]).arg(socket).output().unwrap()
}

#[test]
fn amber_top_prints_one_table_or_report() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    client.create("amber-1-1-0-a", daemon.dir.path());
    client.type_line("amber-1-1-0-a", "sleep 300");
    client.pane_when("amber-1-1-0-a", |pane| named(pane, "sleep").is_some());

    let table = amber_top(&daemon.socket, "--once");
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.lines().last().unwrap().ends_with("+ #1 amber-1-1-0-a"), "{table}");
    let json = amber_top(&daemon.socket, "--json");
    let report: TasksReport = serde_json::from_slice(&json.stdout).unwrap();
    assert!(named(&report.panes[0], "sleep").is_some());
}

/// Answers each client in turn with what `answers` returns for a message.
fn played_daemon(
    socket: &Path,
    clients: usize,
    answers: impl Fn(&ControlMsg) -> Option<ControlMsg> + Send + 'static,
) {
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        for _ in 0..clients {
            let (mut stream, _) = listener.accept().unwrap();
            let (mut decoder, mut buf) = (Decoder::new(), [0u8; 4096]);
            while let Ok(count @ 1..) = stream.read(&mut buf) {
                decoder.feed(&buf[..count]);
                while let Some(frame) = decoder.next_frame().unwrap() {
                    let Frame::Control(msg) = frame else { continue };
                    if let Some(answer) = answers(&msg) {
                        stream.write_all(&proto::encode(&Frame::Control(answer))).unwrap();
                    }
                }
            }
        }
    });
}

#[test]
fn amber_top_says_that_the_daemon_is_too_old() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = |msg: &ControlMsg| {
        matches!(msg, ControlMsg::ListSessionsDetailed).then(|| ControlMsg::Sessions { sessions: vec![] })
    };
    let (new, old) = (dir.path().join("new"), dir.path().join("old"));
    played_daemon(&new, 1, |msg| {
        let features = vec!["capabilities".to_string()];
        matches!(msg, ControlMsg::GetCapabilities).then_some(ControlMsg::Capabilities { features })
    });
    // One from before capabilities ignores the question.
    played_daemon(&old, 1, sessions);
    for socket in [new, old] {
        let output = amber_top(&socket, "--once");
        assert_eq!(output.status.code(), Some(1));
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(error.contains("this daemon has no task manager yet. Restart amber to use it"), "{error}");
    }
}

#[test]
fn amber_top_does_not_advise_a_restart_when_the_daemon_is_only_slow() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    played_daemon(&socket, 1, |_| None);
    let output = amber_top(&socket, "--once");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(error.contains("doesn't answer right now") && !error.contains("restart"), "{error}");
}

/// `amber top` in a terminal of its own, and everything it has printed.
struct Window {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    keys: Box<dyn Write + Send>,
    printed: Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Window {
    fn open(socket: &Path) -> Self {
        let size = portable_pty::PtySize { rows: 20, cols: 100, ..Default::default() };
        let pair = portable_pty::native_pty_system().openpty(size).unwrap();
        let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_amber"));
        command.args(["top", "--socket", socket.to_str().unwrap()]);
        let child = pair.slave.spawn_command(command).unwrap();
        let printed: Arc<std::sync::Mutex<Vec<u8>>> = Arc::default();
        let (mut output, seen) = (pair.master.try_clone_reader().unwrap(), Arc::clone(&printed));
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(count @ 1..) = output.read(&mut buf) {
                seen.lock().unwrap().extend_from_slice(&buf[..count]);
            }
        });
        let keys = pair.master.take_writer().unwrap();
        Self { child, master: pair.master, keys, printed }
    }

    fn press(&mut self, keys: &[u8]) {
        self.keys.write_all(keys).unwrap();
    }

    fn wait_for(&self, text: &str) {
        let shown = || String::from_utf8_lossy(&self.printed.lock().unwrap()).into_owned();
        eventually(&format!("{text:?} in the window"), || shown().contains(text));
        self.printed.lock().unwrap().clear();
    }

    /// It has ended and put the terminal back.
    fn check_closed(mut self) -> u32 {
        eventually("it ends", || self.child.try_wait().unwrap().is_some());
        eventually("the old screen is back", || {
            self.printed.lock().unwrap().windows(14).any(|part| part == b"\x1b[?25h\x1b[?1049l")
        });
        let settings = self.master.get_termios().unwrap();
        let line_mode = settings.local_flags.bits() & nix::libc::ICANON;
        assert_ne!(line_mode, 0, "the terminal is usable again");
        self.child.wait().unwrap().exit_code()
    }
}

#[test]
fn amber_top_ends_a_process_after_a_question() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    client.create("amber-1-1-0-a", daemon.dir.path());
    client.type_line("amber-1-1-0-a", "sleep 300");
    let pane = client.pane_when("amber-1-1-0-a", |pane| named(pane, "sleep").is_some());
    let sleep = named(&pane, "sleep").map(|p| (p.pid, p.start_time)).unwrap();

    let mut window = Window::open(&daemon.socket);
    window.wait_for("+ #1 amber-1-1-0-a");
    window.press(b"\r");
    window.wait_for("sleep");
    window.press(b"s\x1b[B\x1b[B");
    window.press(b"e");
    window.wait_for("End sleep? sleep in amber-1-1-0-a is asked to finish.");
    assert!(is_running(sleep));
    window.press(b"y");
    window.wait_for("Done.");
    eventually("it ends", || !is_running(sleep));
    window.press(b"q");
    assert_eq!(window.check_closed(), 0);
}

#[test]
fn amber_top_puts_the_terminal_back_when_it_is_stopped() {
    let daemon = daemon_inside();
    let window = Window::open(&daemon.socket);
    window.wait_for("No panes.");
    let pid = nix::unistd::Pid::from_raw(window.child.process_id().unwrap() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    assert_eq!(window.check_closed(), 0);

    let mut window = Window::open(&daemon.socket);
    window.wait_for("No panes.");
    window.press(b"\x03");
    assert_eq!(window.check_closed(), 0);
}

/// A daemon inside the test, without control groups.
struct Inside {
    dir: tempfile::TempDir,
    socket: PathBuf,
}

fn daemon_inside() -> Inside {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let manager = Arc::new(SessionManager::new(dir.path().join("state")).unwrap());
    let daemon = Daemon::new(manager, Arc::new(Watchers::new()));
    let listener = prepare_socket(&socket).unwrap();
    std::thread::spawn(move || daemon.serve(listener));
    Inside { dir, socket }
}

#[test]
fn a_shell_pane_lists_the_shell_and_what_it_runs() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    client.create("amber-1-1-0-a", daemon.dir.path());
    client.type_line("amber-1-1-0-a", "sleep 300");
    let pane = client.pane_when("amber-1-1-0-a", |pane| named(pane, "sleep").is_some());

    let sleep = named(&pane, "sleep").unwrap();
    let main = pane.main.unwrap();
    assert!(!main.is_agent);
    assert_eq!(sleep.parent, main.pid);
    assert_eq!(pane.process_count, 2);
    assert!(sleep.memory_kb > 0 && !sleep.paused && !sleep.left_behind);
    assert_eq!(sleep.folder.as_deref(), daemon.dir.path().canonicalize().unwrap().to_str());
    assert!(sleep.cpu.is_some(), "the first list already has CPU");
    assert!(pane.cpu.is_some() && pane.memory_kb.unwrap() > 0);
    assert_eq!(pane.swap_kb, None, "can't be measured without control groups");
}

#[test]
fn processes_are_only_listed_for_live_panes_that_are_open() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    for name in ["amber-1-1-0-a", "amber-1-1-1-b"] {
        client.create(name, daemon.dir.path());
        // A shell that is starting runs other programs.
        client.type_line(name, "exec sleep 300");
        client.pane_when(name, |pane| pane.process_count == 1 && named(pane, "sleep").is_some());
    }
    let report = client.tasks(&["amber-1-1-1-b", "amber-9-9-9-closed"]);
    let mut names: Vec<_> = report.panes.iter().map(|p| p.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["amber-1-1-0-a", "amber-1-1-1-b"]);
    for pane in &report.panes {
        assert_eq!(pane.processes.is_some(), pane.name == "amber-1-1-1-b");
        assert_eq!(pane.process_count, 1);
        assert_eq!(pane.history, None, "nobody asked for it");
    }
    let machine = &report.machine;
    assert!(machine.cores > 0 && machine.available_kb.unwrap() < machine.total_kb.unwrap());
    assert!(machine.swap_free_kb.unwrap() <= machine.swap_total_kb.unwrap());
    assert!(report.machine.cpu.is_some_and(|cpu| cpu <= 1000));
}

#[test]
fn clients_with_the_same_request_number_get_their_own_panes() {
    let daemon = daemon_inside();
    let mut first = Client::connect(&daemon.socket);
    let mut second = Client::connect(&daemon.socket);
    first.create("amber-1-1-0-a", daemon.dir.path());
    first.create("amber-1-1-1-b", daemon.dir.path());
    first.ask(7, &["amber-1-1-0-a"], false);
    second.ask(7, &["amber-1-1-1-b"], false);
    for (client, open) in [(&mut first, "amber-1-1-0-a"), (&mut second, "amber-1-1-1-b")] {
        let report = client.until(|msg| match msg {
            ControlMsg::Tasks { request_id: 7, report } => Some(report),
            _ => None,
        });
        let listed: Vec<_> =
            report.panes.iter().filter(|p| p.processes.is_some()).map(|p| p.name.as_str()).collect();
        assert_eq!(listed, [open]);
    }
}

#[test]
fn a_client_that_never_reads_does_not_hold_up_another() {
    let daemon = daemon_inside();
    let mut client = Client::connect(&daemon.socket);
    client.create("amber-1-1-0-a", daemon.dir.path());
    let mut stuck = Client::connect(&daemon.socket);
    // Far more answers than a socket buffer holds.
    for id in 0..2_000 {
        stuck.ask(id, &["amber-1-1-0-a"], true);
    }
    let started = Instant::now();
    for _ in 0..3 {
        assert_eq!(client.tasks(&[]).panes.len(), 1);
    }
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

/// How many threads this user may have before that process gets no new ones.
/// Its limit alone is changed, and programs run by root aren't limited.
fn limit_threads(pid: u32, limit: Option<u64>) {
    let mut now = libc::rlimit64 { rlim_cur: 0, rlim_max: 0 };
    let pid = pid as libc::pid_t;
    // Safety: both pointers are to values that live long enough.
    unsafe {
        assert_eq!(libc::prlimit64(pid, libc::RLIMIT_NPROC, std::ptr::null(), &mut now), 0);
        now.rlim_cur = limit.unwrap_or(now.rlim_max);
        assert_eq!(libc::prlimit64(pid, libc::RLIMIT_NPROC, &now, std::ptr::null_mut()), 0);
    }
}

#[test]
fn the_daemon_stays_when_no_more_threads_can_be_started() {
    // Safety: geteuid(2) can't fail and touches nothing.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    struct Ended(std::process::Child);
    impl Drop for Ended {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let mut daemon = Ended(
        Command::new(env!("CARGO_BIN_EXE_amber"))
            .args(["daemon", "--root"])
            .arg(dir.path().join("state"))
            .arg("--socket")
            .arg(&socket)
            .env("HOME", dir.path())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pane = "amber-1-1-0-a";
    let mut client = Client::connect(&socket);
    client.create(pane, dir.path());
    client.type_line(pane, "sleep 300");
    let listed = client.pane_when(pane, |pane| named(pane, "sleep").is_some());
    let sleep = named(&listed, "sleep").map(|sleep| (sleep.pid, sleep.start_time)).unwrap();

    limit_threads(daemon.0.id(), Some(0));
    client.ask(1_000, &[pane], true);
    let refused = client.act(pane, sleep, TaskSignal::End, false).unwrap_err();
    assert!(refused.contains("Nothing was done"), "{refused}");
    assert!(is_running(sleep));
    let mut turned_away = UnixStream::connect(&socket).unwrap();
    turned_away.set_read_timeout(Some(WAIT)).unwrap();
    assert!(!matches!(turned_away.read(&mut [0u8; 16]), Ok(1..)));
    assert!(daemon.0.try_wait().unwrap().is_none(), "the daemon ended");

    limit_threads(daemon.0.id(), None);
    assert_eq!(client.act(pane, sleep, TaskSignal::End, false), Ok(1));
    assert_eq!(Client::connect(&socket).tasks(&[]).panes.len(), 1);
}

#[test]
fn an_action_is_answered_even_if_there_is_too_much_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let manager = Arc::new(SessionManager::new(dir.path().join("state")).unwrap());
    let tasks = amber::tasks::Tasks::new(Arc::clone(&manager), "/proc/meminfo".into());
    let daemon = Daemon::new(manager, Arc::new(Watchers::new())).with_tasks(Arc::clone(&tasks));
    let listener = prepare_socket(&socket).unwrap();
    std::thread::spawn(move || daemon.serve(listener));
    let mut client = Client::connect(&socket);
    client.create("amber-1-1-0-a", dir.path());

    let busy: Vec<_> = (0..1_000).map_while(|n| tasks.admit(n)).collect();
    let refused = client.act("amber-1-1-0-a", (1, 1), TaskSignal::End, false).unwrap_err();
    assert!(refused.contains("Nothing was done"), "{refused}");
    drop(busy);
    let refused = client.act("amber-1-1-0-a", (1, 1), TaskSignal::End, false).unwrap_err();
    assert_eq!(refused, ENDED);
}

/// A daemon of its own, in a control group systemd delegates to it.
struct Delegated {
    unit: String,
    dir: tempfile::TempDir,
    socket: PathBuf,
}

impl Drop for Delegated {
    fn drop(&mut self) {
        let _ = Command::new("systemctl").args(["--user", "stop", &self.unit]).output();
    }
}

fn delegated_daemon() -> Delegated {
    delegated_daemon_with(|_| {})
}

/// `prepare` gets the state folder before the daemon starts.
fn delegated_daemon_with(prepare: impl FnOnce(&Path)) -> Delegated {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let unit = format!("amber-tasks-test-{}-{number}.service", std::process::id());
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    prepare(&dir.path().join("state"));
    let started = Command::new("systemd-run")
        .args(["--user", "--unit", &unit, "--property=Delegate=yes", "--collect", "--quiet"])
        .args(["/usr/bin/env", "-u", "CODEX_HOME", "-u", "AMBER_SESSION", "-u", "AMBER_STATE_DIR"])
        .arg(format!("HOME={}", dir.path().display()))
        .arg("SHELL=/bin/bash")
        .arg(env!("CARGO_BIN_EXE_amber"))
        .arg("daemon")
        .arg("--root")
        .arg(dir.path().join("state"))
        .arg("--socket")
        .arg(&socket)
        .output()
        .expect("systemd-run");
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    Delegated { unit, dir, socket }
}

const PANE: &str = "amber-1-1-0-a";

#[test]
#[ignore = "requires user systemd with delegated cgroup controllers"]
fn a_process_that_lost_its_parent_is_left_behind() {
    let daemon = delegated_daemon();
    let mut client = Client::connect(&daemon.socket);
    client.create(PANE, daemon.dir.path());
    client.type_line(PANE, "(setsid sleep 301 &) ; sleep 302");
    let sleeps = |pane: &PaneTasks| {
        pane.processes.iter().flatten().filter(|p| p.name == "sleep").cloned().collect::<Vec<_>>()
    };
    let pane = client.pane_when(PANE, |pane| sleeps(pane).len() == 2);
    assert_eq!(pane.left_behind_count, 1);
    let shell = pane.main.unwrap().pid;
    for sleep in sleeps(&pane) {
        assert_eq!(sleep.left_behind, sleep.parent != shell, "{sleep:?}");
    }
}

#[test]
#[ignore = "requires user systemd with delegated cgroup controllers"]
fn a_busy_loop_uses_one_core() {
    let daemon = delegated_daemon();
    let mut client = Client::connect(&daemon.socket);
    client.create(PANE, daemon.dir.path());
    client.type_line(PANE, "bash -c 'while :; do :; done'");
    // Two seconds of it: a shorter look is coarse.
    client.pane_when(PANE, |pane| pane.process_count == 2);
    std::thread::sleep(Duration::from_millis(2_100));
    client.tasks(&[]);
    std::thread::sleep(Duration::from_millis(2_100));
    let pane = client.pane_when(PANE, |pane| pane.process_count == 2);
    let busiest = pane.processes.as_ref().unwrap().iter().filter_map(|p| p.cpu).max().unwrap();
    for share in [pane.cpu.unwrap(), busiest] {
        assert!((800..=1200).contains(&share), "{share}: {pane:?}");
    }
    assert!(pane.swap_kb.is_some());
}

/// Every file below `dir`, however deep.
fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.extend(files_below(&entry.path()));
        } else {
            found.push(entry.path());
        }
    }
    found
}

#[test]
#[ignore = "requires user systemd with delegated cgroup controllers"]
fn an_argument_that_looks_like_a_password_goes_nowhere() {
    let daemon = delegated_daemon();
    let mut client = Client::connect(&daemon.socket);
    // The pane's screen is saved, so the secret can't be typed into it.
    let secret = format!("hunter2-{}", std::process::id());
    std::fs::write(daemon.dir.path().join("secret"), &secret).unwrap();
    std::fs::write(daemon.dir.path().join("job.sh"), "read line\n").unwrap();
    client.create(PANE, daemon.dir.path());
    client.type_line(PANE, "TOKEN=$(cat secret) bash job.sh --password \"$(cat secret)\"");
    let pane = client.pane_when(PANE, |pane| {
        pane.processes.iter().flatten().any(|p| p.script.as_deref() == Some("job.sh"))
    });
    let job = pane.processes.iter().flatten().find(|p| p.script.is_some()).unwrap();
    let argv = std::fs::read_to_string(format!("/proc/{}/cmdline", job.pid)).unwrap();
    assert!(argv.contains(&secret), "the test must really pass it");

    assert!(!format!("{:?}", client.tasks(&[PANE])).contains(&secret));
    client.send(Frame::Control(ControlMsg::Snapshot));
    client.until(|msg| matches!(msg, ControlMsg::SnapshotOk).then_some(()));
    for file in files_below(&daemon.dir.path().join("state")) {
        let content = std::fs::read(&file).unwrap_or_default();
        let found = content.windows(secret.len()).any(|part| part == secret.as_bytes());
        assert!(!found, "{}", file.display());
    }
    let log = Command::new("journalctl")
        .args(["--user", "--no-pager", "-o", "cat", "-u", &daemon.unit])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&log.stdout).contains(&secret));
}

#[test]
#[ignore = "requires user systemd with delegated cgroup controllers"]
fn actions_are_the_same_with_control_groups() {
    for check in [
        check_that_actions_reach_only_what_was_chosen,
        check_that_nothing_outside_the_pane_is_reached,
        check_that_a_program_cannot_outrun_being_ended,
        check_that_ending_the_shell_closes_the_pane,
    ] {
        let daemon = delegated_daemon();
        check(&mut Client::connect(&daemon.socket), daemon.dir.path());
    }
}

#[test]
#[ignore = "requires user systemd with delegated cgroup controllers"]
fn an_agent_ended_here_comes_back_with_its_conversation() {
    let daemon = delegated_daemon_with(|state| {
        let agent = state.parent().unwrap().join("claude");
        let log = "import sys, os\nopen(os.environ['HOME'] + '/starts', 'a').write(' '.join(sys.argv[1:]) + '\\n')";
        let body = format!("#!/usr/bin/env python3\n{log}\nsys.argv[1:] = ['/dev/null']\n{RECORDER}");
        std::fs::write(&agent, body).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = StateStore::new(state);
        let mut config = store.load_config().unwrap();
        config.claude_path = Some(agent);
        store.save_config(&config).unwrap();
    });
    let dir = daemon.dir.path();
    let starts = || {
        let log = std::fs::read_to_string(dir.join("starts")).unwrap_or_default();
        log.lines().map(str::to_string).collect::<Vec<_>>()
    };
    let mut client = Client::connect(&daemon.socket);
    client.create_kind(PANE, dir, "claude");
    eventually("the agent starts", || starts().len() == 1);
    let conversation = ClaudeMeta {
        session_file: None,
        agent_kind: None,
        session_id: "the-conversation".into(),
        cwd: dir.into(),
        updated: 1,
    };
    StateStore::new(dir.join("state")).write_claude(PANE, &conversation).unwrap();

    let mut last = 0;
    // More often than an agent may crash.
    for run in 2..=6 {
        let pane = client.pane_when(PANE, |pane| {
            pane.main.is_some_and(|main| main.is_agent && main.pid != last)
        });
        last = pane.main.unwrap().pid;
        let agent = pane.processes.iter().flatten().find(|p| p.pid == last).unwrap();
        let supervisor = agent.parent;
        let started = amber::procinfo::process_start_time(supervisor).unwrap();
        let refused = client.act(PANE, (supervisor, started), TaskSignal::End, false);
        assert_eq!(refused, Err(NOT_IN_PANE.into()));

        let action = if run % 2 == 0 { TaskSignal::End } else { TaskSignal::ForceEnd };
        assert_eq!(client.act(PANE, (last, agent.start_time), action, false), Ok(1));
        eventually("the agent starts again", || starts().len() == run);
        let line = starts().pop().unwrap();
        assert!(line.contains("--resume the-conversation"), "start {run}: {line}");
    }
}
