//! Keeps one pane from taking the machine down: marks each pane's jobs so
//! that Linux kills them before the agent, says what was killed, records who
//! uses the memory, and follows changed settings.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use amber_core::proto::{ControlMsg, JobInfo, MemoryGuardKind};

use crate::manager::SessionManager;
use crate::memory_history::{self, HistoryRecord, HistoryThread, PaneRecord};
use crate::pane_jobs::{self, JobProcess};
use crate::pane_limit::{self, format_memory};
use crate::pause_guard::{
    Pane, PaneFiles, PauseEvent, PauseGuard, PauseSwitch, SharedTable, Table,
};
use crate::procinfo::parse_meminfo_kb;
use crate::pty::{PtySession, SuspendOrigin};
use crate::watchers::Watchers;

const WATCH_EVERY: Duration = Duration::from_secs(1);
const CONFIG_CHECK_MS: u64 = 5_000;
const MARK_EVERY_MS: u64 = 2_000;
/// An agent that dies twice within this time won't fit: stop restarting it.
const AGENT_DEATH_WINDOW_MS: u64 = 600_000;
/// Parking only works while an agent runs, and it is being restarted.
const PARK_PATIENCE_MS: u64 = 10_000;
/// How often to record who uses the memory while there is enough of it.
const HISTORY_EVERY_MS: u64 = 30_000;
/// How many apps outside Amber a record names.
const OUTSIDE_GROUPS: usize = 5;
/// How long a pane may say it is paused while it is running, as when its
/// supervisor just started a new agent.
const STALE_PAUSE_MS: u64 = 1_000;
/// How long a pane may be paused without saying so. Freezing an agent leaves it
/// like that until its supervisor has stopped everything.
const STRAY_FREEZE_MS: u64 = 5_000;

/// One live pane, as the guard threads see it.
pub struct PaneRef {
    pub slot: u32,
    pub name: String,
    pub session: Arc<PtySession>,
    /// The limit in force. `None` when the pane runs without one.
    pub limit_kb: Option<u64>,
    /// An agent whose conversation can be resumed later.
    pub can_freeze: bool,
    /// The user said to leave this pane alone.
    pub protected: bool,
    pub workload: Option<PathBuf>,
}

/// Start the guard threads. Does nothing where panes can't be contained.
pub fn start(
    manager: Arc<SessionManager>,
    watchers: Arc<Watchers>,
    meminfo: PathBuf,
) -> PauseSwitch {
    if !manager.cgroup_memory_enabled() {
        return PauseSwitch::default();
    }
    let (mut watch, guard, switch) = connect(manager, watchers, meminfo);
    let watching = thread::Builder::new().name("pane-watch".into()).spawn(move || {
        let mut next = Instant::now() + WATCH_EVERY;
        loop {
            let wait = next.saturating_duration_since(Instant::now());
            match watch.events.recv_timeout(wait) {
                Ok(event) => {
                    watch.explain(event);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => thread::sleep(wait),
            }
            next = Instant::now() + WATCH_EVERY;
            watch.tick(crate::pty::monotonic_ms());
        }
    });
    let guarding = guard.spawn(crate::pause_guard::lock_guard_memory);
    for error in [watching.err(), guarding.err()].into_iter().flatten() {
        eprintln!("amber daemon: could not start a memory guard thread: {error}");
    }
    switch
}

/// The two halves: one that acts, and one that prepares and explains.
fn connect(
    manager: Arc<SessionManager>,
    watchers: Arc<Watchers>,
    meminfo: PathBuf,
) -> (PaneWatch, PauseGuard, PauseSwitch) {
    let table = SharedTable::default();
    let switch = PauseSwitch::default();
    let (tell, events) = mpsc::sync_channel(crate::pause_guard::EVENTS_WAITING);
    let guard = PauseGuard::new(Arc::clone(&table), meminfo.clone(), tell, switch.clone());
    (PaneWatch::new(manager, watchers, meminfo, table, events), guard, switch)
}

/// What the watcher remembers about one pane between looks.
#[derive(Default)]
struct Seen {
    /// Tells a pane apart from an earlier one in the same slot.
    epoch: u64,
    /// `None` until the first look: earlier kills are old news.
    kills: Option<(u64, u64)>,
    /// The pane's processes a second ago, kept only while it is getting full.
    members: Vec<JobProcess>,
    /// So that a refusal is logged once.
    mark_failed: bool,
    /// The agent that `amber run` started, while it is running.
    agent: Option<JobProcess>,
    last_agent_death_ms: Option<u64>,
    /// The agent died again. Give up parking its pane at this time.
    park: Option<(u64, Kill)>,
    /// Handed to the guard thread, which can't open files when it matters.
    files: Option<Arc<PaneFiles>>,
    /// Since when the pane has been saying "paused" (`true`) or "running"
    /// while the opposite was true.
    contradiction: Option<(bool, u64)>,
    pause_failed: bool,
}

/// What was killed, and the limit it was killed for (0: the whole machine).
struct Kill {
    job: JobInfo,
    limit_kb: u64,
}

struct PaneWatch {
    manager: Arc<SessionManager>,
    watchers: Arc<Watchers>,
    table: SharedTable,
    events: Receiver<PauseEvent>,
    next_config_check_ms: u64,
    next_mark_ms: u64,
    seen: HashMap<u32, Seen>,
    meminfo: PathBuf,
    history: HistoryThread,
    next_history_ms: u64,
}

impl PaneWatch {
    fn new(
        manager: Arc<SessionManager>,
        watchers: Arc<Watchers>,
        meminfo: PathBuf,
        table: SharedTable,
        events: Receiver<PauseEvent>,
    ) -> Self {
        let history = HistoryThread::start(manager.root().join("memory-history"));
        Self {
            manager,
            watchers,
            table,
            events,
            next_config_check_ms: 0,
            next_mark_ms: 0,
            seen: HashMap::new(),
            meminfo,
            history,
            next_history_ms: 0,
        }
    }

    fn tick(&mut self, now_ms: u64) {
        if now_ms >= self.next_config_check_ms {
            self.next_config_check_ms = now_ms + CONFIG_CHECK_MS;
            self.manager.reload_memory_settings();
        }
        let mark_due = now_ms >= self.next_mark_ms;
        if mark_due {
            self.next_mark_ms = now_ms + MARK_EVERY_MS;
        }
        let panes = self.manager.guard_panes();
        self.seen.retain(|slot, _| panes.iter().any(|pane| pane.slot == *slot));
        while let Ok(event) = self.events.try_recv() {
            self.explain(event);
        }
        for pane in &panes {
            self.look_at(pane, mark_due, now_ms);
            self.settle_contradiction(pane, now_ms);
        }
        self.prepare_guard(&panes);
        self.record_history(&panes, now_ms);
    }

    /// Give the guard thread what it needs for the next second.
    fn prepare_guard(&mut self, panes: &[PaneRef]) {
        let settings = self.manager.memory_settings().normalized();
        let lines = (settings.pause_below_pct, settings.clear_above_pct);
        let mut table =
            Table { lines: settings.emergency_pause.then_some(lines), panes: Vec::new() };
        for pane in panes {
            let Some(seen) = self.seen.get_mut(&pane.slot) else { continue };
            if seen.files.is_none() {
                let opened = pane.workload.as_ref().map(|workload| PaneFiles::open(workload));
                seen.files = opened.and_then(Result::ok).map(Arc::new);
            }
            let Some(files) = &seen.files else { continue };
            table.panes.push(Pane {
                slot: pane.slot,
                epoch: seen.epoch,
                session: Arc::clone(&pane.session),
                files: Arc::clone(files),
                can_freeze: pane.can_freeze,
                protected: pane.protected,
            });
        }
        // The old table is dropped, and its files closed, outside the lock.
        let old = std::mem::replace(&mut *self.table.lock().unwrap(), Arc::new(table));
        drop(old);
    }

    /// Whatever goes wrong, no pane may stay paused without the user knowing,
    /// or say that it is paused when it isn't.
    fn settle_contradiction(&mut self, pane: &PaneRef, now_ms: u64) {
        let Some(seen) = self.seen.get_mut(&pane.slot) else { return };
        let says_paused = pane.session.is_paused();
        if says_paused == self.manager.pane_frozen(pane.slot) {
            seen.contradiction = None;
            return;
        }
        let since = match seen.contradiction {
            Some((said, since)) if said == says_paused => since,
            _ => now_ms,
        };
        seen.contradiction = Some((says_paused, since));
        let patience = if says_paused { STALE_PAUSE_MS } else { STRAY_FREEZE_MS };
        if now_ms - since < patience {
            return;
        }
        seen.contradiction = None;
        if says_paused {
            if let Ok(true) = pane.session.resume_with(|| Ok(())) {
                self.tell_resumed(&pane.name, "continued: it was resumed from outside");
            }
        } else {
            let result = self.manager.thaw_stray(pane.slot);
            eprintln!("amber daemon: resumed {}, paused for no known reason: {result:?}", pane.name);
        }
    }

    /// Tell the user what the guard thread did.
    fn explain(&mut self, event: PauseEvent) {
        let (slot, epoch) = match event {
            PauseEvent::Outside => return self.tell_outside_pressure(),
            PauseEvent::Paused { slot, epoch }
            | PauseEvent::Resumed { slot, epoch }
            | PauseEvent::Failed { slot, epoch, .. } => (slot, epoch),
        };
        let panes = self.manager.guard_panes();
        let is_it = |pane: &&PaneRef| {
            pane.slot == slot && pane.session.scrollback_epoch() == epoch
        };
        // Closed in the meantime: nothing left to explain.
        let Some(pane) = panes.iter().find(is_it) else { return };
        match event {
            PauseEvent::Paused { .. } => self.tell_paused(pane),
            PauseEvent::Resumed { .. } => {
                let why = match pane.protected {
                    true => "continued: the pane is protected",
                    false => "continued: there is enough memory again",
                };
                self.tell_resumed(&pane.name, why);
            }
            PauseEvent::Failed { error, .. } => {
                let seen = self.seen.entry(slot).or_default();
                if !std::mem::replace(&mut seen.pause_failed, true) {
                    eprintln!("amber daemon: could not pause or resume {}: {error}", pane.name);
                }
            }
            PauseEvent::Outside => {}
        }
    }

    fn tell_paused(&self, pane: &PaneRef) {
        let members = pane_jobs::sample(&self.manager.pane_pids(pane.slot));
        let principal =
            pane.session.pid().and_then(|pid| pane_jobs::principal_pid(pid, &members));
        if let Some(job) = principal.and_then(|pid| pane_jobs::biggest_job(pid, &members)) {
            pane.session.set_pause_job(job);
        }
        // Already going again.
        let Some(info) = pane.session.pause_info() else { return };
        let mut detail = format!(
            "paused because the machine is almost out of memory: it grew {} in {} s and holds {}",
            format_memory(info.grew_kb),
            info.over_ms.div_ceil(1_000),
            format_memory(info.current_kb),
        );
        if let Some(job) = &info.biggest {
            detail += &format!("; biggest job {}, {}", job.label, format_memory(job.rss_kb));
        }
        let name = Some(pane.name.as_str());
        self.manager.record_recovery_event("warning", "memory.paused", name, detail, None);
        self.publish(&pane.name, MemoryGuardKind::Paused, info.biggest);
    }

    fn tell_resumed(&self, name: &str, detail: &str) {
        self.manager.record_recovery_event("info", "memory.resumed", Some(name), detail, None);
        self.publish(name, MemoryGuardKind::Resumed, None);
    }

    fn publish(&self, name: &str, kind: MemoryGuardKind, job: Option<JobInfo>) {
        publish_pause_change(&self.manager, &self.watchers, name, Some(kind), job);
    }

    fn tell_outside_pressure(&self) {
        let largest = self.manager.cgroup_location().and_then(|(mount, own)| {
            memory_history::outside_groups(mount, own, current_uid(), 1).pop()
        });
        // The largest is only the most likely cause.
        let job =
            largest.map(|app| JobInfo { label: app.label, rss_kb: app.kb, certain: false });
        let mut detail =
            "the machine is almost out of memory because of something outside Amber".to_string();
        if let Some(job) = &job {
            detail += &format!("; the largest is {}, {}", job.label, format_memory(job.rss_kb));
        }
        self.manager.record_recovery_event("warning", "memory.outside_pressure", None, detail, None);
        let event = guard_event(MemoryGuardKind::OutsidePressure, None, job);
        self.watchers.broadcast_guard(&event);
    }

    /// Every 30 s, and every second while less than a fifth of the memory is
    /// free: that is when it matters who took it.
    fn record_history(&mut self, panes: &[PaneRef], now_ms: u64) {
        if !self.manager.memory_settings().history {
            return;
        }
        let Ok(meminfo) = std::fs::read_to_string(&self.meminfo) else { return };
        let read = |key| parse_meminfo_kb(&meminfo, key);
        let (Some(total_kb), Some(available_kb)) = (read("MemTotal"), read("MemAvailable")) else {
            return;
        };
        let low = available_kb < total_kb / 5;
        if !low && now_ms < self.next_history_ms {
            return;
        }
        self.next_history_ms = now_ms + HISTORY_EVERY_MS;

        let running = panes.iter().filter(|p| p.session.run_state().as_deref() != Some("suspended"));
        let record = HistoryRecord {
            at: unix_now(),
            total_kb,
            available_kb,
            swap_free_kb: read("SwapFree").unwrap_or(0),
            memory_full_avg10: crate::host_pressure::memory_full_avg10(),
            panes: running
                .filter_map(|pane| {
                    let (kb, swap_kb) = self.manager.pane_usage_kb(pane.slot)?;
                    Some(PaneRecord { slot: pane.slot, name: pane.name.clone(), kb, swap_kb })
                })
                .collect(),
            outside: self.manager.cgroup_location().map_or_else(Vec::new, |(mount, own)| {
                memory_history::outside_groups(mount, own, current_uid(), OUTSIDE_GROUPS)
            }),
        };
        self.history.append(record, low);
    }

    fn look_at(&mut self, pane: &PaneRef, mark_due: bool, now_ms: u64) {
        let manager = &self.manager;
        let epoch = pane.session.scrollback_epoch();
        let seen = self.seen.entry(pane.slot).or_default();
        if seen.epoch != epoch {
            *seen = Seen { epoch, ..Seen::default() };
        }
        let sample = || pane_jobs::sample(&manager.pane_pids(pane.slot));

        let kills = manager.pane_kills(pane.slot);
        if let (Some((before, hits_before)), Some((now, hits))) = (seen.kills, kills) {
            if now > before {
                let limit_kb = pane.limit_kb.filter(|_| hits > hits_before).unwrap_or(0);
                let after = sample();
                if let Some(agent) = seen.agent.take_if(|agent| !is_among(agent, &after)) {
                    // The last sample knows best how large it had become.
                    let last = seen.members.iter().find(|m| m.pid == agent.pid);
                    let rss_kb = last.map_or(agent.rss_kb, |m| m.rss_kb);
                    let job = JobInfo { label: agent.comm, rss_kb, certain: true };
                    let kill = Kill { job, limit_kb };
                    let before = seen.last_agent_death_ms.replace(now_ms);
                    if before.is_some_and(|at| now_ms - at < AGENT_DEATH_WINDOW_MS) {
                        seen.park = Some((now_ms + PARK_PATIENCE_MS, kill));
                    } else {
                        report(manager, &self.watchers, pane, MemoryGuardKind::AgentKilled, kill);
                    }
                } else {
                    let job = pane_jobs::killed_job(&seen.members, &after, now - before);
                    let kill = Kill { job, limit_kb };
                    report(manager, &self.watchers, pane, MemoryGuardKind::JobKilled, kill);
                }
            }
        }
        seen.kills = kills;
        if let Some((deadline_ms, kill)) = seen.park.take() {
            match manager.suspend(&pane.name, SuspendOrigin::Pressure) {
                Ok(()) => {
                    report(manager, &self.watchers, pane, MemoryGuardKind::AgentParked, kill);
                }
                Err(_) if now_ms < deadline_ms => seen.park = Some((deadline_ms, kill)),
                Err(error) => {
                    // `amber run` stops restarting it after a few more tries.
                    let detail = format!("could not freeze the pane: {error}");
                    let name = Some(pane.name.as_str());
                    manager.record_recovery_event("warning", "memory.park_failed", name, detail, None);
                    report(manager, &self.watchers, pane, MemoryGuardKind::AgentKilled, kill);
                }
            }
        }
        if pane.session.run_state().as_deref() == Some("claude") {
            let running = |agent: &JobProcess| is_among(agent, &pane_jobs::sample(&[agent.pid]));
            if !seen.agent.as_ref().is_some_and(running) {
                let pid = pane.session.pid();
                let members = sample();
                seen.agent = pid.and_then(|p| pane_jobs::supervised_agent(p, &members)).cloned();
            }
        }

        // Processes are only worth reading in a pane that is getting full.
        let Some(limit_kb) = pane.limit_kb else {
            seen.members.clear();
            return;
        };
        let held_kb = manager.pane_held_kb(pane.slot).unwrap_or(0);
        let mark = mark_due && held_kb >= limit_kb / 4;
        let remember = held_kb >= limit_kb / 2;
        let members = if mark || remember { sample() } else { Vec::new() };
        if mark {
            let pid = pane.session.pid();
            let principal = pid.and_then(|pid| pane_jobs::principal_pid(pid, &members));
            if let Some(Err(error)) = principal.map(|pid| apply_marks(pid, &members, limit_kb)) {
                if !std::mem::replace(&mut seen.mark_failed, true) {
                    eprintln!("amber daemon: could not mark jobs in {}: {error}", pane.name);
                }
            }
        }
        seen.members = if remember { members } else { Vec::new() };
    }
}

fn is_among(process: &JobProcess, others: &[JobProcess]) -> bool {
    others.iter().any(|o| (o.pid, o.start_time) == (process.pid, process.start_time))
}

/// A guard event that has nothing to do with a pane's own limit.
fn guard_event(kind: MemoryGuardKind, name: Option<&str>, job: Option<JobInfo>) -> ControlMsg {
    ControlMsg::MemoryGuard {
        kind,
        name: name.map(str::to_string),
        job,
        limit_kb: 0,
        suggested_limit_kb: 0,
        at: unix_now(),
    }
}

/// Send every client the pane as it is now, and what just happened to it.
pub(crate) fn publish_pause_change(
    manager: &SessionManager,
    watchers: &Watchers,
    name: &str,
    kind: Option<MemoryGuardKind>,
    job: Option<JobInfo>,
) {
    if let Ok(info) = manager.session_info(name) {
        watchers.broadcast(&ControlMsg::SessionsChanged { added: vec![info], removed: vec![] });
    }
    if let Some(kind) = kind {
        watchers.broadcast_guard(&guard_event(kind, Some(name), job));
    }
}

/// Tell the user what was stopped and why.
fn report(
    manager: &SessionManager,
    watchers: &Watchers,
    pane: &PaneRef,
    kind: MemoryGuardKind,
    Kill { job, limit_kb }: Kill,
) {
    let suggested_limit_kb = crate::procinfo::total_memory_kb()
        .filter(|_| limit_kb > 0)
        .and_then(|physical_kb| pane_limit::suggested_limit_kb(limit_kb, physical_kb))
        .unwrap_or(0);
    let size = match job.rss_kb {
        0 => String::new(),
        kb => format!(" (about {})", pane_limit::format_memory(kb)),
    };
    let reason = match limit_kb {
        0 => "the machine ran out of memory".to_string(),
        kb => format!("this pane reached its {} limit", pane_limit::format_memory(kb)),
    };
    let label = &job.label;
    let (event, detail) = match kind {
        MemoryGuardKind::AgentKilled => (
            "memory.agent_killed",
            format!("{label}{size} was stopped and is being resumed: {reason}"),
        ),
        MemoryGuardKind::AgentParked => (
            "memory.agent_parked",
            format!("froze the pane because {label}{size} keeps being stopped: {reason}"),
        ),
        _ => {
            let likely = if job.certain || job.rss_kb == 0 { "" } else { "likely " };
            ("memory.job_killed", format!("stopped {likely}{label}{size}: {reason}"))
        }
    };
    manager.record_recovery_event("warning", event, Some(&pane.name), detail, None);
    watchers.broadcast_guard(&ControlMsg::MemoryGuard {
        kind,
        name: Some(pane.name.clone()),
        job: Some(job),
        limit_kb,
        suggested_limit_kb,
        at: unix_now(),
    });
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(crate) fn current_uid() -> u32 {
    #[cfg(unix)]
    // Safety: getuid has no preconditions and can't fail.
    return unsafe { nix::libc::getuid() };
    #[cfg(not(unix))]
    0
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::cgroup::CgroupManager;
    use crate::pty::SuspendOrigin;
    use amber_core::proto::PauseAction;
    use amber_core::state::{Config, MemoryConfig, SessionKind, StateStore};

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

    struct Bench {
        dir: tempfile::TempDir,
        cgroups: tempfile::TempDir,
        manager: Arc<SessionManager>,
        watch: PaneWatch,
        guard: PauseGuard,
        stop: PauseSwitch,
        now: u64,
        client: crate::transport::LocalStream,
        decoder: amber_core::proto::Decoder,
        _writer: Arc<std::sync::Mutex<crate::transport::LocalWriter>>,
    }

    /// One shell pane in fake control groups, and a client that asked for
    /// guard events.
    impl Bench {
        fn new() -> Self {
            Self::with(|manager, dir| {
                manager.create("amber-1-1-0-pane", dir, SessionKind::Shell).unwrap();
            })
        }

        /// A supervised agent pane. Its supervisor has two children, to stand
        /// for the agent before and after a relaunch.
        fn with_agent() -> (Self, [u32; 2]) {
            let bench = Self::with(|manager, _| {
                crate::manager::tests::fake_supervisor(
                    manager,
                    "amber-1-1-0-pane",
                    1,
                    "sleep 301 & sleep 302 &",
                );
            });
            std::fs::create_dir_all(bench.workload()).unwrap();
            std::fs::write(bench.workload().join("cgroup.freeze"), "0").unwrap();
            let supervisor = bench.pane().session.pid().unwrap();
            let path = format!("/proc/{supervisor}/task/{supervisor}/children");
            let children = std::fs::read_to_string(path).unwrap();
            let mut pids = children.split_whitespace().map(|pid| pid.parse().unwrap());
            let agents = [pids.next().unwrap(), pids.next().unwrap()];
            bench.set_kills(0, 0);
            bench.set_members(&agents[..1]);
            (bench, agents)
        }

        fn pane(&self) -> PaneRef {
            self.manager.guard_panes().remove(0)
        }

        fn set_members(&self, pids: &[u32]) {
            let body: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
            std::fs::write(self.workload().join("cgroup.procs"), body).unwrap();
        }

        fn kill(&self, pid: u32) {
            let status = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
            assert!(status.unwrap().success());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !pane_jobs::sample(&[pid]).is_empty() {
                assert!(std::time::Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn with(fill: impl FnOnce(&SessionManager, &std::path::Path)) -> Self {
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
            fill(&manager, dir.path());
            let watchers = Arc::new(Watchers::new());
            let (client, server) = crate::transport::test_pair().unwrap();
            let writer = Arc::new(std::sync::Mutex::new(server.into_split().unwrap().1));
            watchers.register_guard(&writer, 1);
            let meminfo = dir.path().join("meminfo");
            std::fs::write(&meminfo, "MemTotal: 33554432 kB\nMemAvailable: 16777216 kB\n").unwrap();
            let (watch, guard, stop) = connect(Arc::clone(&manager), watchers, meminfo);
            let decoder = amber_core::proto::Decoder::new();
            let now = 1_000_000;
            Bench {
                dir,
                cgroups,
                manager,
                watch,
                guard,
                stop,
                now,
                client,
                decoder,
                _writer: writer,
            }
        }

        fn set_free_mib(&self, mib: u64) {
            let body = format!("MemTotal: 33554432 kB\nMemAvailable: {} kB\n", mib * 1024);
            std::fs::write(self.dir.path().join("meminfo"), body).unwrap();
        }

        fn set_private_mib(&self, mib: u64) {
            let body = format!("anon {}\nfile 99999999999\nshmem 0\n", mib << 20);
            std::fs::write(self.workload().join("memory.stat"), body).unwrap();
        }

        /// The pane grows by 256 MiB four times a second, until it is paused
        /// or little is left.
        fn fill_up(&mut self) {
            for step in 0..10 {
                if self.frozen() {
                    return;
                }
                self.set_free_mib(3_600 - 256 * step);
                self.set_private_mib(1_024 + 256 * step);
                self.now += 250;
                self.guard.tick(self.now);
            }
        }

        /// A pane that the guard has just paused.
        fn pause(&mut self) -> Arc<PtySession> {
            let session = self.pane().session;
            self.set_private_mib(1_024);
            self.watch.tick(self.now);
            self.fill_up();
            assert!(session.pause_info().is_some(), "not paused");
            session
        }

        fn frozen(&self) -> bool {
            self.manager.pane_frozen(1)
        }

        fn resolve(&self, action: PauseAction) -> Result<(), String> {
            let since = self.pane().session.pause_info().map_or(0, |info| info.since);
            self.resolve_shown(action, since)
        }

        /// What a click does on a screen that shows the pause of `since`.
        fn resolve_shown(&self, action: PauseAction, since: u64) -> Result<(), String> {
            let name = "amber-1-1-0-pane";
            self.manager.resolve_pause(name, action, since).map_err(|e| e.to_string())
        }

        fn resume(&mut self) {
            self.resolve(PauseAction::Continue).unwrap();
            self.now += 250;
            self.guard.tick(self.now);
        }

        fn workload(&self) -> std::path::PathBuf {
            self.cgroups.path().join("session-1/workload")
        }

        fn set_kills(&self, limit_hits: u64, kills: u64) {
            let body = format!("oom {limit_hits}\noom_kill {kills}\n");
            std::fs::write(self.workload().join("memory.events.local"), body).unwrap();
        }

        /// The next guard event, or `None` when nothing arrives.
        fn event(&mut self) -> Option<ControlMsg> {
            use std::io::Read;
            self.client.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            let mut buf = [0u8; 4096];
            loop {
                if let Some(amber_core::proto::Frame::Control(msg)) =
                    self.decoder.next_frame().unwrap()
                {
                    return Some(msg);
                }
                match self.client.read(&mut buf) {
                    Ok(n) if n > 0 => self.decoder.feed(&buf[..n]),
                    _ => return None,
                }
            }
        }

        fn recorded(&self, event: &str) -> Vec<String> {
            let events = self.manager.recovery_events(100).unwrap();
            let matching = events.into_iter().filter(|e| e.event == event);
            matching
                .map(|e| {
                    assert_eq!(e.level == "warning", event != "memory.resumed", "{e:?}");
                    e.detail
                })
                .collect()
        }
    }

    #[test]
    fn a_rising_kill_count_reports_once() {
        let mut bench = Bench::new();
        bench.set_kills(5, 5);
        bench.watch.tick(0);
        assert_eq!(bench.event(), None, "kills from before the daemon looked are old news");

        // Two real processes in the pane, using most of a small limit.
        let mut job = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let shell = bench.manager.guard_panes()[0].session.pid().unwrap();
        let procs = format!("{shell}\n{}\n", job.id());
        std::fs::write(bench.workload().join("cgroup.procs"), procs).unwrap();
        let limit_kb = bench.manager.guard_panes()[0].limit_kb.unwrap();
        let held = (limit_kb * 1024 * 3 / 4).to_string();
        std::fs::write(bench.workload().join("memory.current"), held).unwrap();
        bench.watch.tick(1_000);

        job.kill().unwrap();
        job.wait().unwrap();
        std::fs::write(bench.workload().join("cgroup.procs"), format!("{shell}\n")).unwrap();
        bench.set_kills(6, 7);
        bench.watch.tick(2_000);
        let Some(ControlMsg::MemoryGuard { kind, name, job, limit_kb: limit, suggested_limit_kb, at }) =
            bench.event()
        else {
            panic!("no guard event");
        };
        assert_eq!(kind, MemoryGuardKind::JobKilled);
        assert_eq!(name.as_deref(), Some("amber-1-1-0-pane"));
        assert_eq!(job.unwrap().label, "sleep");
        assert_eq!(limit, limit_kb);
        assert!(suggested_limit_kb > limit_kb);
        assert!(at > 1_700_000_000);
        let details = bench.recorded("memory.job_killed");
        assert_eq!(details.len(), 1);
        assert!(details[0].contains("sleep") && details[0].contains("limit"), "{details:?}");

        bench.watch.tick(3_000);
        assert_eq!(bench.event(), None);
        assert_eq!(bench.recorded("memory.job_killed").len(), 1);
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn a_kill_for_the_whole_machine_does_not_blame_the_pane_limit() {
        let mut bench = Bench::new();
        bench.watch.tick(0);
        bench.set_kills(0, 1);
        bench.watch.tick(1_000);
        let Some(ControlMsg::MemoryGuard { kind, job, limit_kb, suggested_limit_kb, .. }) =
            bench.event()
        else {
            panic!("no guard event");
        };
        assert_eq!(kind, MemoryGuardKind::JobKilled);
        assert_eq!(job.unwrap().label, "a job");
        assert_eq!((limit_kb, suggested_limit_kb), (0, 0), "raising the limit would not help");
        assert!(bench.recorded("memory.job_killed")[0].contains("machine"));
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    fn kind_of(event: Option<ControlMsg>) -> Option<MemoryGuardKind> {
        event.map(|event| match event {
            ControlMsg::MemoryGuard { kind, .. } => kind,
            other => panic!("not a guard event: {other:?}"),
        })
    }

    #[test]
    fn a_second_agent_death_in_ten_minutes_parks_the_pane() {
        let (mut bench, [first, second]) = Bench::with_agent();
        let session = bench.pane().session;
        bench.watch.tick(0);

        bench.kill(first);
        bench.set_kills(1, 1);
        bench.watch.tick(1_000);
        let Some(ControlMsg::MemoryGuard { kind, job, .. }) = bench.event() else {
            panic!("no guard event");
        };
        assert_eq!(kind, MemoryGuardKind::AgentKilled);
        assert_eq!(job.unwrap().label, "sleep");
        assert_eq!(bench.recorded("memory.agent_killed").len(), 1);
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        bench.set_members(&[second]);
        bench.watch.tick(2_000);
        assert_eq!(bench.event(), None);

        // The supervisor is between two launches: too early to park.
        bench.kill(second);
        bench.set_kills(2, 2);
        session.set_run_state(Some("claude-retrying".into()));
        bench.watch.tick(3_000);
        assert_eq!(bench.event(), None);
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        session.set_run_state(Some("claude".into()));
        bench.watch.tick(4_000);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::AgentParked));
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
        assert_eq!(bench.recorded("memory.agent_parked").len(), 1);
        bench.watch.tick(5_000);
        assert_eq!(bench.event(), None);
        session.kill().unwrap();
    }

    #[test]
    fn agent_deaths_far_apart_do_not_park_the_pane() {
        let (mut bench, [first, second]) = Bench::with_agent();
        let session = bench.pane().session;
        bench.watch.tick(0);
        bench.kill(first);
        bench.set_kills(1, 1);
        bench.watch.tick(1_000);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::AgentKilled));
        bench.set_members(&[second]);
        bench.watch.tick(2_000);
        bench.kill(second);
        bench.set_kills(2, 2);
        bench.watch.tick(601_001);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::AgentKilled));
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        session.kill().unwrap();
    }

    #[test]
    fn a_pane_that_cannot_be_parked_is_left_to_its_supervisor() {
        let (mut bench, [first, second]) = Bench::with_agent();
        let session = bench.pane().session;
        bench.watch.tick(0);
        bench.kill(first);
        bench.set_kills(1, 1);
        bench.watch.tick(1_000);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::AgentKilled));
        bench.set_members(&[second]);
        bench.watch.tick(2_000);
        bench.kill(second);
        bench.set_kills(2, 2);
        session.set_run_state(Some("shell-fallback".into()));
        bench.watch.tick(3_000);
        assert_eq!(bench.event(), None);
        bench.watch.tick(13_001);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::AgentKilled));
        assert_eq!(bench.recorded("memory.park_failed").len(), 1);
        bench.watch.tick(14_000);
        assert_eq!(bench.event(), None);
        session.kill().unwrap();
    }

    fn history(bench: &Bench) -> Vec<crate::memory_history::HistoryRecord> {
        bench.watch.history.flush();
        let dir = bench.dir.path().join("memory-history");
        let Ok(files) = std::fs::read_dir(dir) else { return Vec::new() };
        let bodies = files.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap());
        let body: String = bodies.collect();
        body.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    #[test]
    fn history_is_recorded_twice_a_minute_and_every_second_when_low() {
        let mut bench = Bench::new();
        let meminfo = bench.dir.path().join("meminfo");
        let free = |percent: u64| {
            let body = format!(
                "MemTotal: 1000 kB\nMemAvailable: {} kB\nSwapFree: 7 kB\n",
                percent * 10
            );
            std::fs::write(&meminfo, body).unwrap();
        };
        std::fs::write(bench.workload().join("memory.current"), "2048000\n").unwrap();
        std::fs::write(bench.workload().join("memory.swap.current"), "1024\n").unwrap();

        free(50);
        for second in 0..60 {
            bench.watch.tick(second * 1_000);
        }
        let records = history(&bench);
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].total_kb, records[0].available_kb), (1000, 500));
        assert_eq!(records[0].swap_free_kb, 7);
        let pane = &records[0].panes[0];
        assert_eq!((pane.slot, pane.name.as_str()), (1, "amber-1-1-0-pane"));
        assert_eq!((pane.kb, pane.swap_kb), (2000, 1));

        free(19);
        for second in 60..65 {
            bench.watch.tick(second * 1_000);
        }
        assert_eq!(history(&bench).len(), 7);

        // Switched off in the settings.
        let memory = MemoryConfig { history: false, ..Default::default() };
        let config = Config { memory, ..Default::default() };
        StateStore::new(bench.dir.path()).save_config(&config).unwrap();
        bench.watch.tick(65_000);
        bench.watch.tick(66_000);
        assert_eq!(history(&bench).len(), 7);
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn the_guard_pauses_the_growing_pane_and_says_why() {
        let mut bench = Bench::new();
        let session = bench.pause();
        assert!(bench.frozen());
        let info = session.pause_info().unwrap();
        assert!(info.grew_kb >= 256 * 1024 && info.over_ms <= 3_000, "{info:?}");
        assert!(info.current_kb >= 1_280 * 1024, "{info:?}");
        assert!(info.auto_resume && !info.can_freeze && info.since > 1_700_000_000, "{info:?}");
        assert_eq!(bench.manager.session_infos().unwrap()[0].paused, Some(info));

        assert_eq!(bench.event(), None, "the guard thread itself tells nobody");
        bench.watch.tick(bench.now);
        let Some(ControlMsg::MemoryGuard { kind, name, limit_kb, .. }) = bench.event() else {
            panic!("no guard event");
        };
        assert_eq!((kind, limit_kb), (MemoryGuardKind::Paused, 0));
        assert_eq!(name.as_deref(), Some("amber-1-1-0-pane"));
        let details = bench.recorded("memory.paused");
        assert!(details.len() == 1 && details[0].contains("grew"), "{details:?}");
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn the_guard_works_while_the_manager_is_locked() {
        let mut bench = Bench::new();
        let session = bench.pane().session;
        bench.set_private_mib(1_024);
        bench.watch.tick(bench.now);
        let manager = Arc::clone(&bench.manager);
        let (locked, is_locked) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            crate::manager::tests::while_sessions_are_locked(&manager, || {
                locked.send(()).unwrap();
                // Dropping the sender lets go, so a failure can't hang here.
                let _ = released.recv_timeout(Duration::from_secs(2));
            })
        });
        is_locked.recv().unwrap();
        let started = std::time::Instant::now();
        bench.fill_up();
        assert!(session.pause_info().is_some() && bench.frozen());
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert!(!holder.is_finished());
        drop(release);
        holder.join().unwrap();
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn typing_into_a_paused_pane_is_refused() {
        let mut bench = Bench::new();
        bench.pause();
        let type_x = |bench: &Bench| bench.manager.admit_input("amber-1-1-0-pane", b"x");
        let error = type_x(&bench).err().unwrap().to_string();
        assert_eq!(error, "session is paused: the machine is low on memory");
        bench.resolve(PauseAction::Continue).unwrap();
        assert!(type_x(&bench).is_ok());
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn continue_thaws_and_tells_the_policy() {
        let mut bench = Bench::new();
        let session = bench.pause();
        bench.resume();
        assert!(!bench.frozen() && session.pause_info().is_none());
        assert_eq!(bench.recorded("memory.resumed").len(), 1);

        bench.now += 40_000;
        bench.fill_up();
        assert!(!bench.frozen(), "left alone for a minute");
        bench.now += 30_000;
        bench.fill_up();
        assert!(bench.frozen());
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn a_paused_pane_goes_on_by_itself_once_there_is_memory() {
        let mut bench = Bench::new();
        let session = bench.pause();
        bench.watch.tick(bench.now);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::Paused));
        bench.set_free_mib(9_000);
        for _ in 0..11 {
            bench.now += 1_000;
            bench.guard.tick(bench.now);
        }
        assert!(!bench.frozen() && session.pause_info().is_none());
        bench.watch.tick(bench.now);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::Resumed));
        assert_eq!(bench.recorded("memory.resumed").len(), 1);
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn a_protected_pane_goes_on_and_is_not_paused_again() {
        let mut bench = Bench::new();
        let session = bench.pause();
        bench.manager.set_protected("amber-1-1-0-pane", true).unwrap();
        bench.watch.tick(bench.now);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::Paused));
        bench.now += 250;
        bench.guard.tick(bench.now);
        assert!(!bench.frozen() && session.pause_info().is_none());
        bench.watch.tick(bench.now);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::Resumed));
        assert_eq!(bench.recorded("memory.resumed"), ["continued: the pane is protected"]);

        // For good, not just for the minute that Continue gives.
        bench.now += 120_000;
        bench.fill_up();
        assert!(!bench.frozen() && session.pause_info().is_none());

        bench.manager.set_protected("amber-1-1-0-pane", false).unwrap();
        bench.watch.tick(bench.now);
        bench.now += 120_000;
        bench.fill_up();
        assert!(bench.frozen());
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    fn sleeping() -> std::process::Child {
        std::process::Command::new("sleep").arg("30").spawn().unwrap()
    }

    fn job_of(pids: Vec<(u32, u64)>) -> pane_jobs::JobTree {
        pane_jobs::JobTree { label: "vitest".into(), rss_kb: 5 << 20, pids }
    }

    #[test]
    fn stop_biggest_job_kills_only_the_job_that_was_shown() {
        let mut bench = Bench::new();
        let session = bench.pause();
        assert_eq!(bench.resolve(PauseAction::StopBiggestJob).unwrap_err(), "there is no job to stop");
        assert!(bench.frozen());

        let (mut shown, mut other) = (sleeping(), sleeping());
        let started = |child: &std::process::Child| {
            crate::procinfo::process_start_time(child.id()).unwrap()
        };
        // The second pid now belongs to another process than the one shown.
        let pids = vec![(shown.id(), started(&shown)), (other.id(), started(&other) - 1)];
        session.set_pause_job(job_of(pids));
        let biggest = session.pause_info().unwrap().biggest.unwrap();
        assert_eq!((biggest.label.as_str(), biggest.rss_kb), ("vitest", 5 << 20));

        bench.resolve(PauseAction::StopBiggestJob).unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(shown.wait().unwrap().signal(), Some(9));
        assert!(other.try_wait().unwrap().is_none(), "killed a process nobody asked to stop");
        assert!(!bench.frozen() && session.pause_info().is_none());
        assert!(bench.recorded("memory.resumed")[0].contains("vitest"));
        other.kill().unwrap();
        other.wait().unwrap();
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    /// A tap on a slow connection can arrive when the pane went on by itself and
    /// was paused again, for another job.
    #[test]
    fn a_choice_made_for_an_earlier_pause_is_refused() {
        let mut bench = Bench::new();
        let session = bench.pause();
        let mut job = sleeping();
        let started = crate::procinfo::process_start_time(job.id()).unwrap();
        session.set_pause_job(job_of(vec![(job.id(), started)]));
        let earlier = session.pause_info().unwrap().since - 1;
        for action in [PauseAction::Continue, PauseAction::StopBiggestJob, PauseAction::Freeze] {
            let error = bench.resolve_shown(action, earlier).unwrap_err();
            assert_eq!(error, "session was paused again in the meantime: amber-1-1-0-pane");
        }
        assert!(job.try_wait().unwrap().is_none());
        assert!(bench.frozen() && session.is_paused());
        job.kill().unwrap();
        job.wait().unwrap();
        bench.resume();
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn stop_biggest_job_when_it_already_ended_just_resumes() {
        let mut bench = Bench::new();
        let session = bench.pause();
        let mut job = sleeping();
        let started = crate::procinfo::process_start_time(job.id()).unwrap();
        session.set_pause_job(job_of(vec![(job.id(), started)]));
        job.kill().unwrap();
        job.wait().unwrap();
        bench.resolve(PauseAction::StopBiggestJob).unwrap();
        assert!(!bench.frozen() && session.pause_info().is_none());
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn freeze_is_refused_for_shells_and_agents_without_a_conversation() {
        let refusal = "only an agent with a recorded conversation can be frozen";
        let mut shell = Bench::new();
        shell.pause();
        assert_eq!(shell.resolve(PauseAction::Freeze).unwrap_err(), refusal);
        assert!(shell.frozen());
        shell.manager.remove("amber-1-1-0-pane").unwrap();

        let (mut bench, _) = Bench::with_agent();
        let session = bench.pause();
        assert!(!session.pause_info().unwrap().can_freeze);
        assert_eq!(bench.resolve(PauseAction::Freeze).unwrap_err(), refusal);
        bench.resume();

        StateStore::new(bench.dir.path())
            .write_claude(
                "amber-1-1-0-pane",
                &amber_core::state::ClaudeMeta {
                    session_file: None,
                    agent_kind: None,
                    session_id: "a-conversation".into(),
                    cwd: bench.dir.path().into(),
                    updated: 1,
                },
            )
            .unwrap();
        bench.now += 61_000;
        bench.pause();
        assert!(session.pause_info().unwrap().can_freeze);
        bench.resolve(PauseAction::Freeze).unwrap();
        assert_eq!(session.pause_info(), None);
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
        assert!(bench.frozen(), "the supervisor thaws it once nothing is left to grow");
        session.kill().unwrap();
    }

    #[test]
    fn resolving_a_pane_that_is_not_paused_is_a_clear_error() {
        let bench = Bench::new();
        for action in [PauseAction::Continue, PauseAction::StopBiggestJob, PauseAction::Freeze] {
            let error = bench.resolve(action).unwrap_err();
            assert_eq!(error, "session is not paused: amber-1-1-0-pane");
        }
        let error = bench.manager.resolve_pause("nobody", PauseAction::Continue, 0).unwrap_err();
        assert_eq!(error.to_string(), "no such session: nobody");
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn closing_or_renaming_a_paused_pane_leaves_nothing_frozen() {
        let mut bench = Bench::new();
        bench.pause();
        let renamed = bench.manager.rename("amber-1-1-0-pane", "amber-1-2-0-pane").unwrap();
        assert_eq!(renamed.paused, None);
        assert!(!bench.frozen());
        bench.manager.remove("amber-1-2-0-pane").unwrap();

        let mut bench = Bench::new();
        bench.pause();
        bench.manager.remove("amber-1-1-0-pane").unwrap();
        assert!(!bench.workload().exists());
        // The guard still has the old pane in its table for a moment.
        bench.set_free_mib(9_000);
        for _ in 0..12 {
            bench.now += 1_000;
            bench.guard.tick(bench.now);
        }
        bench.watch.tick(bench.now);
        assert!(!bench.workload().exists());
    }

    #[test]
    fn turning_emergency_pause_off_resumes_every_pane() {
        let mut bench = Bench::new();
        let session = bench.pause();
        let memory = MemoryConfig { emergency_pause: false, ..Default::default() };
        let config = Config { memory, ..Default::default() };
        StateStore::new(bench.dir.path()).save_config(&config).unwrap();
        bench.now += 5_000;
        bench.watch.tick(bench.now);
        bench.guard.tick(bench.now);
        assert!(!bench.frozen() && session.pause_info().is_none());
        bench.fill_up();
        assert!(!bench.frozen());
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn daemon_start_and_shutdown_thaw_everything() {
        // Left behind by a daemon that was killed.
        let mut bench = Bench::new();
        std::fs::write(bench.workload().join("cgroup.freeze"), "1").unwrap();
        bench.manager.thaw_all_workloads();
        assert!(!bench.frozen());

        let session = bench.pause();
        bench.stop.stop();
        bench.manager.thaw_all_workloads();
        assert!(!bench.frozen() && session.pause_info().is_none());
        bench.now += 5_000;
        bench.fill_up();
        assert!(!bench.frozen(), "paused again on the way out");
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn a_freeze_nobody_accounts_for_is_undone() {
        let mut bench = Bench::new();
        std::fs::write(bench.workload().join("cgroup.freeze"), "1").unwrap();
        // Freezing an agent leaves its group paused until that is emptied.
        for second in 0..5 {
            bench.watch.tick(second * 1_000);
            assert!(bench.frozen(), "after {second} s");
        }
        bench.watch.tick(5_000);
        assert!(!bench.frozen());
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn a_pane_resumed_behind_our_back_is_not_shown_as_paused() {
        // By `amber ctl thaw-all`, or by a supervisor that started a new agent.
        let mut bench = Bench::new();
        let session = bench.pause();
        bench.watch.tick(bench.now);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::Paused));
        std::fs::write(bench.workload().join("cgroup.freeze"), "0").unwrap();
        bench.watch.tick(bench.now + 1_000);
        bench.watch.tick(bench.now + 2_000);
        assert_eq!(session.pause_info(), None);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::Resumed));
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn pressure_from_outside_is_reported_without_pausing_anyone() {
        let mut bench = Bench::new();
        bench.set_private_mib(1_024);
        bench.watch.tick(bench.now);
        for step in 0..10 {
            bench.set_free_mib(3_600 - 256 * step);
            bench.now += 250;
            bench.guard.tick(bench.now);
        }
        assert!(!bench.frozen());
        bench.watch.tick(bench.now);
        let Some(ControlMsg::MemoryGuard { kind, name, .. }) = bench.event() else {
            panic!("no guard event");
        };
        assert_eq!((kind, name), (MemoryGuardKind::OutsidePressure, None));
        assert_eq!(bench.recorded("memory.outside_pressure").len(), 1);
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn a_parked_pane_is_left_out_of_the_history() {
        let (mut bench, _) = Bench::with_agent();
        std::fs::write(bench.workload().join("memory.current"), "2048000\n").unwrap();
        let session = bench.pane().session;
        session.set_run_state(Some("suspended".into()));
        bench.watch.tick(0);
        assert!(history(&bench)[0].panes.is_empty());
        session.set_run_state(Some("claude".into()));
        bench.watch.tick(30_000);
        assert_eq!(history(&bench)[1].panes.len(), 1);
        session.kill().unwrap();
    }

    #[test]
    fn a_full_disk_never_stops_the_watch_thread() {
        let mut bench = Bench::new();
        // A file where the folder should be fails the same way for everyone.
        let blocked = bench.dir.path().join("memory-history");
        std::fs::write(&blocked, "").unwrap();
        bench.watch.tick(0);
        assert!(bench.watch.history.flush());
        bench.set_kills(0, 1);
        bench.watch.tick(30_000);
        assert_eq!(kind_of(bench.event()), Some(MemoryGuardKind::JobKilled));

        assert!(bench.watch.history.flush());
        std::fs::remove_file(&blocked).unwrap();
        bench.watch.tick(60_000);
        assert!(!bench.watch.history.flush());
        assert_eq!(history(&bench).len(), 1);
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    #[test]
    fn records_carry_no_command_lines() {
        let mut bench = Bench::new();
        let mut job = std::process::Command::new("sh")
            .args(["-c", "sleep 30; :", "secret-looking-argument"])
            .env("SECRET_LOOKING_VARIABLE", "secret-looking-value")
            .spawn()
            .unwrap();
        bench.set_members(&[job.id()]);
        let limit_kb = bench.pane().limit_kb.unwrap();
        let held = (limit_kb * 1024 * 3 / 4).to_string();
        std::fs::write(bench.workload().join("memory.current"), held).unwrap();
        bench.watch.tick(0);
        job.kill().unwrap();
        job.wait().unwrap();
        bench.set_members(&[]);
        bench.set_kills(1, 1);
        bench.watch.tick(30_000);
        assert_eq!(history(&bench).len(), 2);
        assert_eq!(bench.recorded("memory.job_killed").len(), 1);
        for entry in walk(bench.dir.path()) {
            let body = String::from_utf8_lossy(&std::fs::read(&entry).unwrap()).to_lowercase();
            assert!(!body.contains("secret"), "{} has it", entry.display());
        }
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }

    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                found.extend(walk(&entry.path()));
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
        found
    }

    #[test]
    fn config_edits_take_effect_without_a_restart() {
        let mut bench = Bench::new();
        let limit = |bench: &Bench| bench.manager.session_infos().unwrap()[0].memory_limit_kb;
        let write = |bench: &Bench, mb: u64| {
            let memory = MemoryConfig { pane_max_mb: Some(mb), ..Default::default() };
            let config = Config { memory, ..Default::default() };
            StateStore::new(bench.dir.path()).save_config(&config).unwrap();
        };
        let default = limit(&bench);

        bench.watch.tick(0);
        assert_eq!(limit(&bench), default);
        write(&bench, 1024);
        bench.watch.tick(1_000);
        assert_eq!(limit(&bench), default, "the file is checked at most every 5 s");
        bench.watch.tick(5_000);
        assert_eq!(limit(&bench), 1024 * 1024);
        // A half-saved or broken file keeps the last good settings.
        std::fs::write(bench.dir.path().join("config.toml"), "[memory\n").unwrap();
        bench.watch.tick(10_000);
        assert_eq!(limit(&bench), 1024 * 1024);
        write(&bench, 2048);
        bench.watch.tick(15_000);
        assert_eq!(limit(&bench), 2048 * 1024);
        bench.manager.remove("amber-1-1-0-pane").unwrap();
    }
}
