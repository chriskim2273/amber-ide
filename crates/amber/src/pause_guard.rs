//! The thread that pauses a pane before the machine runs out of memory.
//!
//! It has to work when everything else is stuck waiting for memory. So it
//! takes no manager lock, looks nothing up and writes nothing to disk: the pane
//! watcher (`memory_guard`) hands it open files once a second, and does the
//! explaining afterwards.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use amber_core::proto::PauseInfo;

use crate::headroom::{parse_meminfo, GuardAction, HeadroomGuard, HostMemory, PaneSample};
use crate::pty::PtySession;

const IDLE: Duration = Duration::from_secs(1);
/// How much of its stack the guard keeps in memory. It uses far less.
#[cfg(target_os = "linux")]
const STACK_BYTES: usize = 256 * 1024;

/// The control files of one pane, opened while there was memory to do so.
pub struct PaneFiles {
    stat: File,
    /// Missing when the kernel doesn't account swap.
    swap: Option<File>,
    freeze: File,
}

impl PaneFiles {
    pub fn open(workload: &Path) -> io::Result<Self> {
        Ok(Self {
            stat: File::open(workload.join("memory.stat"))?,
            swap: File::open(workload.join("memory.swap.current")).ok(),
            freeze: OpenOptions::new().write(true).open(workload.join("cgroup.freeze"))?,
        })
    }

    /// What only goes away when the pane gives it up. Cached files don't count.
    fn private_kb(&self, buf: &mut Vec<u8>) -> Option<u64> {
        let stat = read_again(&self.stat, buf)?;
        let value = |key: &str| {
            let line = stat.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix(' '));
            line?.trim().parse::<u64>().ok()
        };
        let in_ram = value("anon")? + value("shmem").unwrap_or(0);
        let swap = self.swap.as_ref().and_then(|file| read_again(file, buf)?.trim().parse().ok());
        Some((in_ram + swap.unwrap_or(0)) / 1024)
    }

    fn set_frozen(&self, frozen: bool) -> io::Result<()> {
        let mut file = &self.freeze;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(if frozen { b"1" } else { b"0" })
    }
}

/// Read a file that changes in place, reusing the buffer.
fn read_again<'b>(mut file: &File, buf: &'b mut Vec<u8>) -> Option<&'b str> {
    buf.clear();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_end(buf).ok()?;
    std::str::from_utf8(buf).ok()
}

pub struct Pane {
    pub slot: u32,
    /// Tells a pane apart from an earlier one in the same slot.
    pub epoch: u64,
    pub session: Arc<PtySession>,
    pub files: Arc<PaneFiles>,
    pub can_freeze: bool,
    pub protected: bool,
}

#[derive(Default)]
pub struct Table {
    /// Pause below, and resume above, these percentages of free memory. `None`
    /// when pausing is switched off.
    pub lines: Option<(u8, u8)>,
    pub panes: Vec<Pane>,
}

/// Replaced as a whole once a second, so the lock is only ever held briefly.
pub type SharedTable = Arc<Mutex<Arc<Table>>>;

/// How many events may wait for the pane watcher. Room for them is set aside
/// up front: a channel that grows needs memory just when a pane is paused.
pub const EVENTS_WAITING: usize = 256;

/// What the pane watcher has to tell the user about.
pub enum PauseEvent {
    Paused { slot: u32, epoch: u64 },
    Resumed { slot: u32, epoch: u64 },
    Outside,
    Failed { slot: u32, epoch: u64, error: io::Error },
}

/// Stops the guard for good, so that a daemon on its way out can resume every
/// pane without one being paused again behind its back.
#[derive(Clone, Default)]
pub struct PauseSwitch(Arc<AtomicBool>);

impl PauseSwitch {
    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct PauseGuard {
    table: SharedTable,
    meminfo_path: PathBuf,
    meminfo: Option<File>,
    policy: Option<HeadroomGuard>,
    lines: (u8, u8),
    /// The panes the policy knows, by slot.
    epochs: HashMap<u32, u64>,
    samples: Vec<PaneSample>,
    buf: Vec<u8>,
    events: SyncSender<PauseEvent>,
    switch: PauseSwitch,
}

impl PauseGuard {
    pub fn new(
        table: SharedTable,
        meminfo_path: PathBuf,
        events: SyncSender<PauseEvent>,
        switch: PauseSwitch,
    ) -> Self {
        Self {
            table,
            meminfo_path,
            meminfo: None,
            policy: None,
            lines: (0, 0),
            epochs: HashMap::new(),
            samples: Vec::new(),
            buf: Vec::with_capacity(16 * 1024),
            events,
            switch,
        }
    }

    /// Run for as long as the daemon lives, on a thread that `lock` keeps in
    /// memory. Without that it still works, only slower when memory is short.
    pub fn spawn(
        mut self,
        lock: impl FnOnce() -> io::Result<u64> + Send + 'static,
    ) -> io::Result<()> {
        let body = move || {
            if let Err(error) = lock() {
                eprintln!("amber daemon: could not keep the memory guard in memory: {error}");
            }
            loop {
                let wait = self.tick(crate::pty::monotonic_ms());
                std::thread::sleep(wait);
            }
        };
        std::thread::Builder::new().name("guard".into()).spawn(body).map(|_| ())
    }

    /// Look once and act. Returns how long to wait before looking again.
    pub fn tick(&mut self, now_ms: u64) -> Duration {
        let table = Arc::clone(&self.table.lock().unwrap_or_else(PoisonError::into_inner));
        let Some(lines) = table.lines.filter(|_| !self.switch.is_stopped()) else {
            self.policy = None;
            for pane in &table.panes {
                self.resume(pane);
            }
            return IDLE;
        };
        let Some(host) = self.host_memory() else { return IDLE };
        if self.policy.is_none() || self.lines != lines {
            self.policy = Some(HeadroomGuard::new(lines.0, lines.1));
            self.lines = lines;
            self.epochs.clear();
        }
        let Some(policy) = &mut self.policy else { return IDLE };

        self.epochs.retain(|slot, epoch| {
            let same = table.panes.iter().any(|pane| (pane.slot, pane.epoch) == (*slot, *epoch));
            if !same {
                policy.forget(*slot);
            }
            same
        });
        self.samples.clear();
        for pane in &table.panes {
            // Unreadable: the pane is being closed.
            let Some(private_kb) = pane.files.private_kb(&mut self.buf) else { continue };
            self.epochs.insert(pane.slot, pane.epoch);
            if pane.session.take_continued() {
                policy.user_continued(pane.slot, now_ms);
            }
            let paused = pane.session.is_paused();
            let protected = pane.protected;
            self.samples.push(PaneSample { slot: pane.slot, private_kb, paused, protected });
        }

        let action = policy.tick(now_ms, host, &self.samples);
        let wait = policy.poll_interval(host);
        let pane_in = |slot: u32| table.panes.iter().find(|pane| pane.slot == slot);
        match action {
            GuardAction::None => {}
            GuardAction::Outside => self.tell(PauseEvent::Outside),
            GuardAction::Resume { slot } => {
                if let Some(pane) = pane_in(slot) {
                    self.resume(pane);
                }
            }
            GuardAction::Pause { slot, grew_kb, over_ms } => {
                let sample = self.samples.iter().find(|sample| sample.slot == slot);
                let info = PauseInfo {
                    since: crate::memory_guard::unix_now(),
                    grew_kb,
                    over_ms,
                    current_kb: sample.map_or(0, |sample| sample.private_kb),
                    biggest: None,
                    can_freeze: false,
                    auto_resume: policy.will_auto_resume(slot),
                };
                if let Some(pane) = pane_in(slot) {
                    self.pause(pane, PauseInfo { can_freeze: pane.can_freeze, ..info });
                }
            }
        }
        wait
    }

    fn host_memory(&mut self) -> Option<HostMemory> {
        if self.meminfo.is_none() {
            self.meminfo = File::open(&self.meminfo_path).ok();
        }
        parse_meminfo(read_again(self.meminfo.as_ref()?, &mut self.buf)?)
    }

    fn pause(&self, pane: &Pane, info: PauseInfo) {
        let (slot, epoch) = (pane.slot, pane.epoch);
        let result = pane.session.pause_with(info, || {
            // Under the pane's lock: whoever stops the guard resumes the panes
            // after this, so nothing can slip through in between.
            if self.switch.is_stopped() {
                return Err(io::Error::other("the daemon is stopping"));
            }
            pane.files.set_frozen(true)
        });
        self.tell(match result {
            Ok(()) => PauseEvent::Paused { slot, epoch },
            Err(error) => PauseEvent::Failed { slot, epoch, error },
        });
    }

    fn resume(&self, pane: &Pane) {
        let (slot, epoch) = (pane.slot, pane.epoch);
        match pane.session.resume_with(|| pane.files.set_frozen(false)) {
            Ok(true) => self.tell(PauseEvent::Resumed { slot, epoch }),
            Ok(false) => {}
            Err(error) => self.tell(PauseEvent::Failed { slot, epoch, error }),
        }
    }

    fn tell(&self, event: PauseEvent) {
        // Nobody listens any more when the watcher has died or hangs. Panes
        // still have to be paused and resumed.
        let _ = self.events.try_send(event);
    }
}

/// Keep Amber's own program and this thread's stack from being dropped or
/// swapped out: reading them back could take minutes when it matters. Returns
/// how many bytes that is. Not the whole daemon, whose hundreds of threads
/// would go over what a user may lock.
#[cfg(target_os = "linux")]
pub fn lock_guard_memory() -> io::Result<u64> {
    let maps = std::fs::read_to_string("/proc/self/maps")?;
    // Address range and file of each part of this process.
    let parts: Vec<(usize, usize, &str)> = maps
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (start, end) = fields.next()?.split_once('-')?;
            let parse = |hex| usize::from_str_radix(hex, 16).ok();
            Some((parse(start)?, parse(end)?, fields.nth(4).unwrap_or("")))
        })
        .collect();
    let part_with = |address: usize| {
        let found = parts.iter().find(|(start, end, _)| (*start..*end).contains(&address));
        found.copied().ok_or_else(|| io::Error::other("unknown memory layout"))
    };

    let on_stack = 0u8;
    let (start, end, _) = part_with(&raw const on_stack as usize)?;
    // The stack grows down from here, past a little that is in use already.
    let end = end.min((&raw const on_stack as usize).next_multiple_of(64 * 1024));
    let mut ranges = vec![(start.max(end.saturating_sub(STACK_BYTES)), end)];
    let (_, _, program) = part_with(lock_guard_memory as fn() -> io::Result<u64> as usize)?;
    if program.is_empty() {
        return Err(io::Error::other("unknown memory layout"));
    }
    ranges.extend(parts.iter().filter(|(_, _, file)| *file == program).map(|(a, b, _)| (*a, *b)));

    let mut locked = 0;
    for (start, end) in ranges {
        // Safety: the range is mapped, and locking doesn't change its contents.
        if unsafe { libc::mlock(start as *const libc::c_void, end - start) } != 0 {
            return Err(io::Error::last_os_error());
        }
        locked += (end - start) as u64;
    }
    Ok(locked)
}

#[cfg(not(target_os = "linux"))]
pub fn lock_guard_memory() -> io::Result<u64> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn guard_locks_its_code_but_not_the_whole_daemon() {
        let locked_kb = || {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find_map(|line| line.strip_prefix("VmLck:")).unwrap();
            line.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
        };
        let before = locked_kb();
        let result = std::thread::spawn(lock_guard_memory).join().unwrap();
        let after = locked_kb();
        assert!(after > before, "{before} -> {after}");
        assert!(after < 64 * 1024, "{after} kB");
        match result {
            Ok(bytes) => assert!(bytes > STACK_BYTES as u64 * 2, "{bytes}"),
            // A debug build can be larger than an ordinary user may lock.
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::ENOMEM), "{error}"),
        }
    }

    #[test]
    fn a_refused_lock_is_logged_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["memory.stat", "cgroup.freeze"] {
            std::fs::write(dir.path().join(file), "1").unwrap();
        }
        let command = portable_pty::CommandBuilder::new("cat");
        let session = Arc::new(PtySession::spawn(command, 24, 80, 4096).unwrap());
        let info = PauseInfo {
            since: 1,
            grew_kb: 1,
            over_ms: 1,
            current_kb: 1,
            biggest: None,
            can_freeze: false,
            auto_resume: true,
        };
        session.pause_with(info, || Ok(())).unwrap();
        let pane = Pane {
            slot: 1,
            epoch: 1,
            session: Arc::clone(&session),
            files: Arc::new(PaneFiles::open(dir.path()).unwrap()),
            can_freeze: false,
            protected: false,
        };
        // Pausing is switched off, so a working guard resumes the pane at once.
        let table = SharedTable::default();
        *table.lock().unwrap() = Arc::new(Table { lines: None, panes: vec![pane] });
        let (tell, events) = std::sync::mpsc::sync_channel(EVENTS_WAITING);
        let guard = PauseGuard::new(table, "/nonexistent".into(), tell, PauseSwitch::default());
        guard.spawn(|| Err(io::ErrorKind::PermissionDenied.into())).unwrap();
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(event, PauseEvent::Resumed { slot: 1, epoch: 1 }));
        session.kill().unwrap();
    }
}
