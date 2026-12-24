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
use amber_core::tasks::{PaneTasks, TaskProcess, TasksReport};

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
        self.send(Frame::Control(ControlMsg::Create {
            name: name.into(),
            cwd: cwd.to_str().unwrap().into(),
            kind: "shell".into(),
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
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let unit = format!("amber-tasks-test-{}-{number}.service", std::process::id());
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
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
