//! Keeps one pane from taking the machine down: marks each pane's jobs so
//! that Linux kills them before the agent, and follows changed settings.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::manager::SessionManager;
use crate::pane_jobs::{self, JobProcess};
use crate::pane_limit;
use crate::pty::PtySession;

const CONFIG_CHECK_MS: u64 = 5_000;
const MARK_EVERY_MS: u64 = 2_000;

/// One live pane, as the guard threads see it.
pub struct PaneRef {
    pub slot: u32,
    pub name: String,
    pub session: Arc<PtySession>,
    /// The limit in force. `None` when the pane runs without one.
    pub limit_kb: Option<u64>,
}

/// Start the pane watcher. Does nothing where panes can't be contained.
pub fn start(manager: Arc<SessionManager>) {
    if !manager.cgroup_memory_enabled() {
        return;
    }
    let spawned = thread::Builder::new().name("pane-watch".into()).spawn(move || {
        let mut watch = PaneWatch::new(manager);
        loop {
            thread::sleep(Duration::from_secs(1));
            watch.tick(crate::pty::monotonic_ms());
        }
    });
    if let Err(error) = spawned {
        eprintln!("amber daemon: could not start the pane watcher: {error}");
    }
}

struct PaneWatch {
    manager: Arc<SessionManager>,
    next_config_check_ms: u64,
    next_mark_ms: u64,
    /// Slots whose jobs couldn't be marked, so each is logged once.
    mark_failed: HashSet<u32>,
}

impl PaneWatch {
    fn new(manager: Arc<SessionManager>) -> Self {
        Self { manager, next_config_check_ms: 0, next_mark_ms: 0, mark_failed: HashSet::new() }
    }

    fn tick(&mut self, now_ms: u64) {
        if now_ms >= self.next_config_check_ms {
            self.next_config_check_ms = now_ms + CONFIG_CHECK_MS;
            self.manager.reload_memory_settings();
        }
        if now_ms < self.next_mark_ms {
            return;
        }
        self.next_mark_ms = now_ms + MARK_EVERY_MS;
        let panes = self.manager.guard_panes();
        self.mark_failed.retain(|slot| panes.iter().any(|pane| pane.slot == *slot));
        for pane in &panes {
            self.mark(pane);
        }
    }

    /// Only panes that are getting anywhere near their limit need marks.
    fn mark(&mut self, pane: &PaneRef) {
        let Some(limit_kb) = pane.limit_kb else { return };
        let held_kb = self.manager.pane_held_kb(pane.slot).unwrap_or(0);
        if held_kb < limit_kb / 4 {
            return;
        }
        let members = pane_jobs::sample(&self.manager.pane_pids(pane.slot));
        let principal = pane.session.pid().and_then(|pid| pane_jobs::principal_pid(pid, &members));
        let Some(principal) = principal else { return };
        if let Err(error) = apply_marks(principal, &members, limit_kb) {
            if self.mark_failed.insert(pane.slot) {
                eprintln!("amber daemon: could not mark jobs in {}: {error}", pane.name);
            }
        }
    }
}

/// Raise the kill priority of every job above the principal's. Never lowers
/// one: that needs privileges, and a job may have raised its own.
fn apply_marks(principal: u32, members: &[JobProcess], limit_kb: u64) -> io::Result<()> {
    let path = |pid: u32| format!("/proc/{pid}/oom_score_adj");
    let read = |pid: u32| -> Option<i32> {
        std::fs::read_to_string(path(pid)).ok()?.trim().parse().ok()
    };
    let Some(principal_adj) = read(principal) else { return Ok(()) };
    let rss_kb = members.iter().find(|m| m.pid == principal).map_or(0, |m| m.rss_kb);
    let target = pane_limit::job_oom_score_adj(principal_adj, rss_kb, limit_kb);
    let mut refused = None;
    for job in pane_jobs::jobs(principal, members) {
        if read(job.pid).is_none_or(|current| current >= target) {
            continue;
        }
        match std::fs::write(path(job.pid), target.to_string()) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => refused = Some(error),
            // Anything else means the job has just ended.
            _ => {}
        }
    }
    refused.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroup::CgroupManager;
    use amber_core::state::{Config, MemoryConfig, SessionKind, StateStore};

    #[cfg(target_os = "linux")]
    #[test]
    fn marks_jobs_but_never_the_agent() {
        let mut agent = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let mut job = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let adj = |pid: u32| -> i32 {
            let path = format!("/proc/{pid}/oom_score_adj");
            std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
        };
        let before = adj(agent.id());
        let mut members = crate::pane_jobs::sample(&[agent.id(), job.id()]);
        members.push(crate::pane_jobs::JobProcess {
            pid: u32::MAX - 1,
            ppid: 1,
            start_time: 1,
            comm: "gone".into(),
            rss_kb: 0,
        });

        apply_marks(agent.id(), &members, 1024 * 1024).unwrap();
        assert_eq!(adj(agent.id()), before);
        let marked = adj(job.id());
        assert!(marked >= before + 100 || marked == 1000, "{before} -> {marked}");
        // A second pass changes nothing: the priority must not creep up.
        apply_marks(agent.id(), &members, 1024 * 1024).unwrap();
        assert_eq!(adj(job.id()), marked);

        for child in [&mut agent, &mut job] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn config_edits_take_effect_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let cgroups = tempfile::tempdir().unwrap();
        let manager = Arc::new(
            SessionManager::new_with_cgroups(
                dir.path(),
                Config::default(),
                CgroupManager::test_root(cgroups.path()),
            )
            .unwrap(),
        );
        manager.create("amber-1-1-0-cfg", dir.path(), SessionKind::Shell).unwrap();
        let limit = || manager.session_infos().unwrap()[0].memory_limit_kb;
        let write = |mb: u64| {
            let memory = MemoryConfig { pane_max_mb: Some(mb), ..Default::default() };
            let config = Config { memory, ..Default::default() };
            StateStore::new(dir.path()).save_config(&config).unwrap();
        };
        let mut watch = PaneWatch::new(Arc::clone(&manager));
        let default = limit();

        watch.tick(0);
        assert_eq!(limit(), default);
        write(1024);
        watch.tick(1_000);
        assert_eq!(limit(), default, "the file is checked at most every 5 s");
        watch.tick(5_000);
        assert_eq!(limit(), 1024 * 1024);
        // A half-saved or broken file keeps the last good settings.
        std::fs::write(dir.path().join("config.toml"), "[memory\n").unwrap();
        watch.tick(10_000);
        assert_eq!(limit(), 1024 * 1024);
        write(2048);
        watch.tick(15_000);
        assert_eq!(limit(), 2048 * 1024);
        manager.remove("amber-1-1-0-cfg").unwrap();
    }
}
