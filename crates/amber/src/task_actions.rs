//! Ends, pauses and continues single processes of a pane.
//!
//! The daemon decides whether that's allowed. It holds on to a process before
//! checking it, so that a signal can't reach another process that got the same
//! number in the meantime.

use std::collections::HashSet;
use std::io;
use std::thread;
use std::time::Duration;

use amber_core::tasks::{MainProcess, TaskSignal};

use crate::manager::SessionManager;
use crate::proc_facts::ProcSample;
use crate::procinfo;
use crate::pty::PtySession;
use crate::task_model;
use crate::tasks;

/// How often to look for processes that were started in the meantime.
const ROUNDS: usize = 5;
const BETWEEN_ROUNDS: Duration = Duration::from_millis(50);

const CLOSED: &str = "That pane is closed.";
const PAUSED: &str = "This pane is paused because memory is low. Continue it first.";
const ENDED: &str = "That process has already ended.";
const NOT_IN_PANE: &str = "That process doesn't belong to this pane.";
const NOT_ALLOWED: &str = "Amber isn't allowed to do that to this process.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub pane: String,
    pub pid: u32,
    pub start_time: u64,
    pub whole_tree: bool,
    pub action: TaskSignal,
}

/// The number of processes reached, or why there were none.
pub fn act(manager: &SessionManager, request: &Request) -> Result<u32, String> {
    let session = manager.session(&request.pane).filter(|session| session.is_alive());
    let session = session.ok_or(CLOSED)?;
    let slot = manager.session_slot(&request.pane, &session).ok_or(CLOSED)?;
    let session_pid = session.pid().ok_or(CLOSED)?;
    let ends = matches!(request.action, TaskSignal::End | TaskSignal::ForceEnd);
    if session.is_paused() && !ends {
        return Err(PAUSED.into());
    }
    let pane = Pane { manager, session: &session, slot, session_pid };
    let chosen = (request.pid, request.start_time);
    let handle = Handle::open(chosen).ok_or(ENDED)?;
    let members = pane.members();
    let process = members.iter().find(|m| id(m) == chosen).ok_or(NOT_IN_PANE)?;
    let main = task_model::main_process(session_pid, &members);

    let reached = if !request.whole_tree {
        pane.announce(request.action, main, process);
        for signal in signals(request.action, main, process) {
            handle.send(*signal).map_err(explain)?;
        }
        1
    } else {
        if request.action == TaskSignal::ForceEnd {
            // Paused, it can't start anything more while it's being ended.
            pane.reach_tree(chosen, TaskSignal::Pause, main);
        }
        pane.reach_tree(chosen, request.action, main)
    };
    if reached == 0 {
        // Signal 0 does nothing but tell why.
        return Err(handle.send(0).err().map_or_else(|| ENDED.into(), explain));
    }

    let action = match request.action {
        TaskSignal::Interrupt => "Interrupt",
        TaskSignal::Pause => "Pause",
        TaskSignal::Continue => "Continue",
        TaskSignal::End => "End",
        TaskSignal::ForceEnd => "Force end",
    };
    let others = match reached {
        1 => String::new(),
        _ => format!(" and {} it started", reached - 1),
    };
    let detail = format!("{action}: {}{others}", process.name);
    manager.record_recovery_event("info", "task.signal", Some(&request.pane), detail, None);
    Ok(reached)
}

fn id(process: &ProcSample) -> (u32, u64) {
    (process.pid, process.start_time)
}

struct Pane<'a> {
    manager: &'a SessionManager,
    session: &'a PtySession,
    slot: u32,
    session_pid: u32,
}

impl Pane<'_> {
    fn members(&self) -> Vec<ProcSample> {
        tasks::members(self.manager, self.slot, self.session_pid)
    }

    /// Signal a process and everything it started, until nothing new appears.
    fn reach_tree(&self, root: (u32, u64), action: TaskSignal, main: Option<MainProcess>) -> u32 {
        let mut seen = HashSet::new();
        let mut reached = 0;
        for round in 0..ROUNDS {
            if round > 0 {
                thread::sleep(BETWEEN_ROUNDS);
            }
            let members = self.members();
            let known = members.iter().map(id).filter(|id| *id == root || seen.contains(id));
            let found: Vec<_> = known.flat_map(|id| task_model::tree(id, &members)).collect();
            let new: Vec<_> = found.into_iter().filter(|id| seen.insert(*id)).collect();
            if new.is_empty() {
                break;
            }
            for new in new {
                let Some(handle) = Handle::open(new) else { continue };
                let Some(process) = members.iter().find(|m| id(m) == new) else { continue };
                self.announce(action, main, process);
                let sent = signals(action, main, process).iter().all(|s| handle.send(*s).is_ok());
                reached += u32::from(sent);
            }
        }
        reached
    }

    /// Tell `amber run` that its agent is about to be ended on purpose.
    fn announce(&self, action: TaskSignal, main: Option<MainProcess>, process: &ProcSample) {
        let ends = matches!(action, TaskSignal::End | TaskSignal::ForceEnd);
        let is_agent = main.is_some_and(|main| {
            main.is_agent && (process.pid == main.pid || process.ppid == self.session_pid)
        });
        if ends && is_agent {
            self.manager.announce_agent_end(self.session);
        }
    }
}

#[cfg(unix)]
fn signals(
    action: TaskSignal,
    main: Option<MainProcess>,
    process: &ProcSample,
) -> &'static [libc::c_int] {
    // A paused process has to go on to react.
    match action {
        TaskSignal::Interrupt => &[libc::SIGINT, libc::SIGCONT],
        TaskSignal::Pause => &[libc::SIGSTOP],
        TaskSignal::Continue => &[libc::SIGCONT],
        // As when a terminal closes. An interactive shell ignores `SIGTERM`.
        TaskSignal::End if main.is_some_and(|m| !m.is_agent && m.pid == process.pid) => {
            &[libc::SIGHUP, libc::SIGCONT]
        }
        TaskSignal::End => &[libc::SIGTERM, libc::SIGCONT],
        TaskSignal::ForceEnd => &[libc::SIGKILL],
    }
}

#[cfg(not(unix))]
fn signals(_: TaskSignal, _: Option<MainProcess>, _: &ProcSample) -> &'static [i32] {
    &[]
}

fn explain(error: io::Error) -> String {
    match error.raw_os_error() {
        #[cfg(unix)]
        Some(libc::ESRCH) => ENDED.into(),
        _ if error.kind() == io::ErrorKind::PermissionDenied => NOT_ALLOWED.into(),
        _ => format!("That didn't work: {error}"),
    }
}

/// One process for good, even if its number is given to another one.
#[cfg(target_os = "linux")]
struct Handle(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl Handle {
    /// `None` when that process has ended.
    fn open((pid, start_time): (u32, u64)) -> Option<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let number = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0)?;
        // Safety: pidfd_open(2) returns a new descriptor that nobody else has.
        let fd = unsafe {
            let fd = libc::syscall(libc::SYS_pidfd_open, number, 0);
            (fd >= 0).then(|| OwnedFd::from_raw_fd(fd as libc::c_int))?
        };
        // The number belonged to this process before and still does, so the
        // handle opened in between is for the same one.
        (procinfo::process_start_time(pid) == Some(start_time)
            && !crate::proc_facts::sample(&[pid]).is_empty())
        .then_some(Self(fd))
    }

    fn send(&self, signal: libc::c_int) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let info = std::ptr::null::<libc::siginfo_t>();
        // Safety: pidfd_send_signal(2) with a descriptor this value owns.
        let result = unsafe {
            libc::syscall(libc::SYS_pidfd_send_signal, self.0.as_raw_fd(), signal, info, 0)
        };
        if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

/// Without a handle, checking right before every signal is the best there is.
#[cfg(not(target_os = "linux"))]
struct Handle((u32, u64));

#[cfg(not(target_os = "linux"))]
impl Handle {
    fn open((pid, start_time): (u32, u64)) -> Option<Self> {
        (pid > 0 && procinfo::process_start_time(pid) == Some(start_time))
            .then_some(Self((pid, start_time)))
    }

    #[cfg(unix)]
    fn send(&self, signal: libc::c_int) -> io::Result<()> {
        let (pid, start_time) = self.0;
        if procinfo::process_start_time(pid) != Some(start_time) {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        // Safety: kill(2) with the id of a process that exists.
        let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
        if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(not(unix))]
    fn send(&self, _signal: i32) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn refusals_by_the_system_are_explained() {
        let explained = |number| explain(io::Error::from_raw_os_error(number));
        assert_eq!(explained(libc::ESRCH), ENDED);
        assert_eq!(explained(libc::EPERM), NOT_ALLOWED);
        assert!(explained(libc::ENOSYS).starts_with("That didn't work: "));
    }
}
