//! Stands where the linked library's daemon stood: the same names, but the
//! daemon is the program under test and everything goes over its socket.
//! Copied next to the test files in the scratch tree by prepare.py.
#![allow(dead_code)]

use amber_core::proto::{self, ControlMsg, Decoder, Frame, SessionInfo};
use amber_core::state::SessionKind;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const BINARY: &str = "/tmp/amb/bin/amber";
static DAEMONS: AtomicU32 = AtomicU32::new(0);

std::thread_local! {
    static LAST: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn ask(socket: &Path, frame: Frame, done: impl Fn(&Frame) -> bool) -> Frame {
    let mut stream = UnixStream::connect(socket).expect("daemon under test");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(&proto::encode(&frame)).unwrap();
    let (mut decoder, mut buf) = (Decoder::new(), [0u8; 65536]);
    loop {
        while let Some(got) = decoder.next_frame().unwrap() {
            if done(&got) {
                return got;
            }
        }
        let n = stream.read(&mut buf).expect("reply from the daemon under test");
        assert!(n > 0, "the daemon under test closed the connection");
        decoder.feed(&buf[..n]);
    }
}

pub mod manager {
    use super::*;

    pub struct SessionManager {
        pub(crate) socket: PathBuf,
    }

    pub struct Session {
        socket: PathBuf,
        name: String,
    }

    impl SessionManager {
        /// Starts the daemon under test on `root`. It dies with this process.
        pub fn new(root: impl AsRef<Path>) -> anyhow::Result<Self> {
            let root = root.as_ref().to_path_buf();
            std::fs::create_dir_all(&root)?;
            let number = DAEMONS.fetch_add(1, Ordering::Relaxed);
            let socket = PathBuf::from(format!("/tmp/o{}-{number}.sock", std::process::id()));
            let log = std::fs::File::create(root.join("oracle-daemon.log"))?;
            let (tx, rx) = std::sync::mpsc::channel();
            let (r, s) = (root.clone(), socket.clone());
            // The thread that starts the child must outlive it: PDEATHSIG.
            std::thread::spawn(move || {
                let mut command = Command::new(BINARY);
                command.args(["daemon", "--root"]).arg(r).arg("--socket").arg(s);
                command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
                unsafe {
                    command.pre_exec(|| {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                        Ok(())
                    });
                }
                let mut child = command.spawn().expect("start the daemon under test");
                tx.send(()).unwrap();
                let _ = child.wait();
            });
            rx.recv()?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while UnixStream::connect(&socket).is_err() {
                assert!(Instant::now() < deadline, "the daemon under test did not start");
                std::thread::sleep(Duration::from_millis(20));
            }
            LAST.with(|last| *last.borrow_mut() = Some(socket.clone()));
            Ok(Self { socket })
        }

        pub fn with_watchers(self, _: Arc<super::watchers::Watchers>) -> Self {
            self
        }

        pub fn create(
            &self,
            name: &str,
            cwd: impl AsRef<Path>,
            kind: SessionKind,
        ) -> anyhow::Result<Session> {
            let msg = ControlMsg::Create {
                name: name.into(),
                cwd: cwd.as_ref().to_string_lossy().into_owned(),
                kind: kind.as_str().into(),
                title: None,
            };
            match ask(&self.socket, Frame::Control(msg), |f| {
                matches!(f, Frame::Control(ControlMsg::Created { .. } | ControlMsg::Error { .. }))
            }) {
                Frame::Control(ControlMsg::Error { msg }) => anyhow::bail!(msg),
                _ => Ok(self.session(name).expect("the session just created")),
            }
        }

        pub fn write(&self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
            let mut stream = UnixStream::connect(&self.socket)?;
            stream.write_all(&proto::encode(&Frame::Data { session: name.into(), bytes: bytes.to_vec() }))?;
            // A following request is answered only after the input was taken.
            stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions)))?;
            stream.read_exact(&mut [0u8; 4])?;
            Ok(())
        }

        pub fn names(&self) -> Vec<String> {
            match ask(&self.socket, Frame::Control(ControlMsg::ListSessions), |f| {
                matches!(f, Frame::Control(ControlMsg::SessionList { .. }))
            }) {
                Frame::Control(ControlMsg::SessionList { names }) => names,
                _ => unreachable!(),
            }
        }

        pub fn session_infos(&self) -> anyhow::Result<Vec<SessionInfo>> {
            match ask(&self.socket, Frame::Control(ControlMsg::ListSessionsDetailed), |f| {
                matches!(f, Frame::Control(ControlMsg::Sessions { .. }))
            }) {
                Frame::Control(ControlMsg::Sessions { sessions }) => Ok(sessions),
                _ => unreachable!(),
            }
        }

        pub fn session(&self, name: &str) -> Option<Session> {
            self.names().iter().any(|n| n == name).then(|| Session {
                socket: self.socket.clone(),
                name: name.into(),
            })
        }

        pub fn remove(&self, name: &str) -> anyhow::Result<()> {
            let mut stream = UnixStream::connect(&self.socket)?;
            stream.write_all(&proto::encode(&Frame::Control(ControlMsg::Kill { name: name.into() })))?;
            stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions)))?;
            stream.read_exact(&mut [0u8; 4])?;
            Ok(())
        }

        pub fn snapshot(&self) -> anyhow::Result<()> {
            ask(&self.socket, Frame::Control(ControlMsg::Snapshot), |f| {
                matches!(f, Frame::Control(ControlMsg::SnapshotOk))
            });
            Ok(())
        }
    }

    impl Session {
        pub fn scrollback(&self) -> Vec<u8> {
            let msg = ControlMsg::DumpBacklog { name: self.name.clone() };
            match ask(&self.socket, Frame::Control(msg), |f| matches!(f, Frame::Backlog { .. })) {
                Frame::Backlog { bytes, .. } => bytes,
                _ => unreachable!(),
            }
        }

        pub fn set_run_state(&self, state: Option<String>) {
            let mut stream = UnixStream::connect(&self.socket).expect("daemon under test");
            let msg = ControlMsg::ReportRunState {
                name: self.name.clone(),
                state: state.expect("a phase"),
                seq: 0,
            };
            stream.write_all(&proto::encode(&Frame::Control(msg))).unwrap();
            stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions))).unwrap();
            stream.read_exact(&mut [0u8; 4]).unwrap();
        }

        pub fn size(&self) -> Option<(u16, u16)> {
            let manager = SessionManager { socket: self.socket.clone() };
            let infos = manager.session_infos().ok()?;
            infos.iter().find(|i| i.name == self.name).map(|i| (i.rows, i.cols))
        }
    }
}

pub mod watchers {
    pub struct Watchers;

    impl Watchers {
        pub fn new() -> Self {
            Watchers
        }
    }
}

pub mod daemon {
    use super::*;
    pub use amber::daemon::CLIENT_WRITE_TIMEOUT;

    pub struct Daemon;

    impl Daemon {
        pub fn new(_: Arc<manager::SessionManager>, _: Arc<watchers::Watchers>) -> Self {
            Daemon
        }

        /// The daemon under test is already serving.
        pub fn serve<L>(self, _listener: L) -> anyhow::Result<()> {
            loop {
                std::thread::park();
            }
        }
    }

    /// Makes `path` lead to the daemon under test of this test.
    pub fn prepare_socket(path: &Path) -> anyhow::Result<()> {
        let socket = LAST.with(|last| last.borrow().clone()).expect("SessionManager::new first");
        std::os::unix::fs::symlink(socket, path)?;
        Ok(())
    }
}

pub use daemon::prepare_socket as bind;

/// Stands where `amber::web` stood: `serve` runs `<binary> web`.
pub mod web {
    use super::*;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    pub use amber::web::AUTH_MAX_FAILS;

    pub fn load_or_create_token(root: &Path, new_token: bool) -> anyhow::Result<String> {
        let mut command = Command::new(BINARY);
        command.args(["web", "--print-url", "--root"]).arg(root);
        if new_token {
            command.arg("--new-token");
        }
        let out = command.stdin(Stdio::null()).output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let token = text.trim().split_once("#t=").map(|(_, token)| token.to_string());
        token.filter(|_| out.status.success()).ok_or_else(|| {
            anyhow::anyhow!("web --print-url: {}", String::from_utf8_lossy(&out.stderr))
        })
    }

    /// Holds a free port until `serve` gives it to the program under test.
    pub fn bind(port: u16) -> anyhow::Result<TcpListener> {
        Ok(TcpListener::bind(("127.0.0.1", port))?)
    }

    /// The token is not passed on: the program reads it from `root`.
    pub fn serve(listener: TcpListener, socket: PathBuf, root: PathBuf, _token: String) -> anyhow::Result<()> {
        let port = listener.local_addr()?.port().to_string();
        drop(listener);
        let log = std::fs::File::create(root.join("oracle-web.log"))?;
        let mut command = Command::new(BINARY);
        command.args(["web", "--port", &port, "--root"]).arg(&root).arg("--socket").arg(socket);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        // This thread lives as long as the test does, so PDEATHSIG is safe.
        let status = command.spawn()?.wait()?;
        anyhow::bail!("amber web ended: {status}")
    }

    pub fn ready(addr: SocketAddr) {
        let deadline = Instant::now() + Duration::from_secs(10);
        // A connect alone would succeed on the port holder: ask for an answer.
        let answers = || -> std::io::Result<bool> {
            let mut stream = TcpStream::connect(addr)?;
            stream.set_read_timeout(Some(Duration::from_millis(200)))?;
            stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")?;
            Ok(stream.read(&mut [0u8; 1])? == 1)
        };
        while !matches!(answers(), Ok(true)) {
            assert!(Instant::now() < deadline, "the web server under test did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
