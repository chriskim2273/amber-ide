//! Collects what the task manager shows.
//!
//! All the time: every five seconds, two small files per pane for its history.
//! Only while someone is watching: every process of every pane, at most every
//! two seconds and shared by all clients.
//!
//! None of this may run on a connection's read thread, and reading `/proc`
//! never happens while the manager's session table is locked. A script can be
//! on a drive that doesn't answer, so looking there holds no lock at all.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use amber_core::tasks::{
    MachineLoad, OutsideLoad, PaneTasks, TaskProcess, TasksReport, TASKS_SOURCE_CGROUP2,
    TASKS_SOURCE_PROCESS_TREE, TASKS_SOURCE_UNAVAILABLE,
};

use crate::manager::SessionManager;
use crate::memory_history::{self, OutsideUsage};
use crate::proc_facts::{self, Details, ProcSample};
use crate::procinfo::{self, ProcEntry, ProcessIndex};
use crate::task_model::{self, History};

/// One point of a pane's history.
const RECORD_EVERY: Duration = Duration::from_secs(5);
const LIST_MAX_AGE: Duration = Duration::from_secs(2);
/// Nobody is watching once this has passed since the last request.
const WATCH_FOR: Duration = Duration::from_secs(10);
/// CPU use needs two looks. The first list doesn't make anyone wait for long.
const SECOND_LOOK_AFTER: Duration = Duration::from_millis(250);
const MAX_LISTED: usize = 500;
const MAX_FOLDER_CHARS: usize = 512;
const LARGEST_APPS: usize = 8;
const BUSIEST_APPS: usize = 4;
const MAX_REQUESTS: usize = 64;
/// One connection can serve several browsers, but not take all places.
const MAX_PER_CONNECTION: usize = 16;
/// How long a list waits for the scripts, folders and ports of its processes.
const LOOKUP_TIME: Duration = Duration::from_secs(1);
/// More are only needed when some of them are stuck.
const MAX_LOOKUPS: usize = 4;

const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

pub struct Tasks {
    manager: Arc<SessionManager>,
    meminfo: PathBuf,
    /// Whether each pane has a control group. Otherwise a pane is its own
    /// process and everything below it.
    grouped: bool,
    /// By slot, so that it follows a rename.
    histories: Mutex<HashMap<u32, History>>,
    /// Last CPU reading of each pane, for its history.
    readings: Mutex<HashMap<u32, Reading>>,
    list: Mutex<Option<List>>,
    /// How many times something was done to a process.
    actions: AtomicU64,
    lookups: Arc<Lookups>,
    /// Requests being worked on, by connection.
    requests: Mutex<HashMap<usize, usize>>,
}

struct Reading {
    epoch: u64,
    cpu_usec: u64,
    at: Instant,
}

/// Two looks at the same things. The difference is what was used in between.
struct List {
    before: Look,
    now: Look,
    asked_at: Instant,
    /// Value of [`Tasks::actions`] before looking.
    actions: u64,
}

struct Look {
    at: Instant,
    at_ms: u64,
    machine: Option<MachineCpu>,
    panes: Vec<PaneLook>,
    outside: Vec<OutsideUsage>,
}

struct PaneLook {
    name: String,
    slot: u32,
    epoch: u64,
    session_pid: Option<u32>,
    members: Vec<ProcSample>,
    cpu: PaneCpu,
    memory_kb: Option<u64>,
    swap_kb: Option<u64>,
}

enum PaneCpu {
    /// Microseconds used so far. `None` when the system doesn't count them.
    Counted(Option<u64>),
    /// Without control groups: whatever its processes use.
    SumOfProcesses,
}

/// A place among the requests being worked on.
pub struct Permit {
    tasks: Arc<Tasks>,
    connection: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut requests = lock(&self.tasks.requests);
        if let Some(count) = requests.get_mut(&self.connection) {
            *count -= 1;
            if *count == 0 {
                requests.remove(&self.connection);
            }
        }
    }
}

/// Nothing behind these locks is left half changed by a panic.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Tasks {
    pub fn new(manager: Arc<SessionManager>, meminfo: PathBuf) -> Arc<Self> {
        let grouped = manager.cgroup_memory_enabled();
        Self::with(manager, meminfo, grouped)
    }

    fn with(manager: Arc<SessionManager>, meminfo: PathBuf, grouped: bool) -> Arc<Self> {
        Arc::new(Self {
            manager,
            meminfo,
            grouped,
            histories: Mutex::default(),
            readings: Mutex::default(),
            list: Mutex::default(),
            actions: AtomicU64::default(),
            lookups: Lookups::new(proc_facts::details),
            requests: Mutex::default(),
        })
    }

    /// Like [`Tasks::new`], and records the history of every pane from now on.
    pub fn start(manager: Arc<SessionManager>, meminfo: PathBuf) -> Arc<Self> {
        let tasks = Self::new(manager, meminfo);
        if SUPPORTED {
            let recording = Arc::clone(&tasks);
            let started = thread::Builder::new().name("pane-tasks".into()).spawn(move || loop {
                thread::sleep(RECORD_EVERY);
                recording.forget_unwatched(Instant::now());
                recording.record_history();
            });
            if let Err(error) = started {
                eprintln!("amber daemon: could not start recording pane history: {error}");
            }
        }
        tasks
    }

    /// `None` when too many requests are being worked on already.
    /// `connection` is any number that stays the same for one connection.
    pub fn admit(self: &Arc<Self>, connection: usize) -> Option<Permit> {
        let mut requests = lock(&self.requests);
        let own = requests.get(&connection).copied().unwrap_or(0);
        if own >= MAX_PER_CONNECTION || requests.values().sum::<usize>() >= MAX_REQUESTS {
            return None;
        }
        requests.insert(connection, own + 1);
        Some(Permit { tasks: Arc::clone(self), connection })
    }

    /// All panes, with the processes of those in `open`.
    pub fn answer(&self, open: &[String], history: bool) -> TasksReport {
        if !SUPPORTED {
            let source = TASKS_SOURCE_UNAVAILABLE.into();
            return TasksReport { sampled_at_ms: unix_ms(), source, ..TasksReport::default() };
        }
        let mut locked = lock(&self.list);
        let list = self.refresh(&mut locked);
        list.asked_at = Instant::now();
        let open: HashSet<&str> = open.iter().map(String::as_str).collect();
        let mut report = self.report(list, &open);
        if history {
            let histories = lock(&self.histories);
            for (pane, look) in report.panes.iter_mut().zip(&list.now.panes) {
                let own = histories.get(&look.slot).filter(|history| history.epoch() == look.epoch);
                pane.history = Some(own.map(History::points).unwrap_or_default());
            }
        }
        let sampled_at = list.now.at;
        drop(locked);
        self.lookups.add_details(&mut report, sampled_at);
        report
    }

    /// A list that isn't older than [`LIST_MAX_AGE`] or the last action.
    fn refresh<'a>(&self, slot: &'a mut Option<List>) -> &'a mut List {
        let recent = slot.take().filter(|list| list.now.at.elapsed() < WATCH_FOR);
        let list = match recent {
            Some(list) if self.is_current(&list) => list,
            recent => {
                let actions = self.actions.load(Ordering::SeqCst);
                let asked_at = recent.as_ref().map(|list| list.asked_at);
                let before = match recent {
                    // Too short ago to measure CPU use from there.
                    Some(list) if list.now.at.elapsed() < SECOND_LOOK_AFTER => list.before,
                    Some(list) => list.now,
                    None => {
                        let first = self.look();
                        thread::sleep(SECOND_LOOK_AFTER);
                        first
                    }
                };
                let now = self.look();
                let asked_at = asked_at.unwrap_or(now.at);
                List { before, now, asked_at, actions }
            }
        };
        slot.insert(list)
    }

    fn is_current(&self, list: &List) -> bool {
        list.actions == self.actions.load(Ordering::SeqCst) && list.now.at.elapsed() < LIST_MAX_AGE
    }

    /// Something was done to a process: the next list has to show it.
    pub fn look_again(&self) {
        self.actions.fetch_add(1, Ordering::SeqCst);
    }

    fn forget_unwatched(&self, now: Instant) {
        let mut list = lock(&self.list);
        if list.as_ref().is_some_and(|l| now.saturating_duration_since(l.asked_at) >= WATCH_FOR) {
            *list = None;
        }
    }

    /// Add one point to the history of every pane.
    fn record_history(&self) {
        let points = if self.grouped {
            self.read_counters()
        } else {
            self.points_from_list()
        };
        let mut histories = lock(&self.histories);
        histories.retain(|slot, _| points.iter().any(|point| point.slot == *slot));
        for point in points {
            if let Some((cpu, memory_kb)) = point.measured {
                let memory_mb = u32::try_from(memory_kb / 1024).unwrap_or(u32::MAX);
                histories.entry(point.slot).or_default().push(point.epoch, cpu, memory_mb);
            }
        }
    }

    /// From each pane's control group.
    fn read_counters(&self) -> Vec<Point> {
        let mut readings = lock(&self.readings);
        let panes = self.manager.guard_panes();
        readings.retain(|slot, _| panes.iter().any(|pane| pane.slot == *slot));
        panes
            .iter()
            .map(|pane| {
                let (slot, epoch) = (pane.slot, pane.session.scrollback_epoch());
                let at = Instant::now();
                let cpu_usec = self.manager.pane_cpu_usec(slot);
                let memory_kb = self.manager.pane_held_kb(slot);
                let last = match cpu_usec {
                    Some(cpu_usec) => readings.insert(slot, Reading { epoch, cpu_usec, at }),
                    None => readings.remove(&slot),
                };
                let cpu = last.filter(|last| last.epoch == epoch).and_then(|last| {
                    let elapsed = at.duration_since(last.at);
                    task_model::cpu_share(last.cpu_usec, cpu_usec?, 1_000_000, elapsed)
                });
                Point { slot, epoch, measured: cpu.zip(memory_kb) }
            })
            .collect()
    }

    /// Without control groups this means reading every process on the machine,
    /// so only while someone is watching anyway.
    fn points_from_list(&self) -> Vec<Point> {
        let mut list = lock(&self.list);
        if list.is_none() {
            return Vec::new();
        }
        let list = self.refresh(&mut list);
        let elapsed = list.now.at.duration_since(list.before.at);
        list.now
            .panes
            .iter()
            .map(|pane| {
                let before = list.before.pane(pane);
                let cpu = before.and_then(|before| pane_cpu(before, pane, elapsed));
                Point { slot: pane.slot, epoch: pane.epoch, measured: cpu.zip(pane.memory_kb) }
            })
            .collect()
    }

    fn look(&self) -> Look {
        let table: Vec<ProcEntry> =
            if self.grouped { Vec::new() } else { procinfo::process_table_lite() };
        let index = ProcessIndex::new(&table);
        let mut panes: Vec<PaneLook> = self
            .manager
            .guard_panes()
            .into_iter()
            .map(|pane| {
                let session_pid = pane.session.pid();
                let members = if self.grouped {
                    members_of_group(&self.manager, pane.slot)
                } else {
                    session_pid.map(|pid| members_below(pid, &index)).unwrap_or_default()
                };
                let memory_kb = if self.grouped {
                    self.manager.pane_held_kb(pane.slot)
                } else {
                    Some(members.iter().map(|m| m.rss_kb).sum())
                };
                PaneLook {
                    epoch: pane.session.scrollback_epoch(),
                    name: pane.name,
                    slot: pane.slot,
                    session_pid,
                    members,
                    cpu: if self.grouped {
                        PaneCpu::Counted(self.manager.pane_cpu_usec(pane.slot))
                    } else {
                        PaneCpu::SumOfProcesses
                    },
                    memory_kb,
                    swap_kb: self.manager.pane_usage_kb(pane.slot).map(|(_, swap)| swap),
                }
            })
            .collect();
        panes.sort_by(|a, b| (a.slot, &a.name).cmp(&(b.slot, &b.name)));
        let outside = self.manager.cgroup_location().map(|(mount, own)| {
            memory_history::outside_usage(mount, own, crate::memory_guard::current_uid())
        });
        Look {
            at: Instant::now(),
            at_ms: unix_ms(),
            machine: machine_cpu(),
            panes,
            outside: outside.unwrap_or_default(),
        }
    }

    fn report(&self, list: &List, open: &HashSet<&str>) -> TasksReport {
        let List { before, now, .. } = list;
        let elapsed = now.at.duration_since(before.at);
        let source = if self.grouped { TASKS_SOURCE_CGROUP2 } else { TASKS_SOURCE_PROCESS_TREE };
        let cpu_before: HashMap<_, _> =
            before.outside.iter().map(|app| (&app.path, app.cpu_usec)).collect();
        let apps = now.outside.iter().map(|app| OutsideLoad {
            label: proc_facts::printable(&app.label),
            cpu: cpu_before.get(&app.path).copied().flatten().and_then(|before| {
                task_model::cpu_share(before, app.cpu_usec?, 1_000_000, elapsed)
            }),
            memory_kb: app.kb,
        });
        let outside = largest_and_busiest(apps.collect());
        let panes = now
            .panes
            .iter()
            .map(|pane| {
                let earlier = before.pane(pane);
                describe(pane, earlier, elapsed, open.contains(pane.name.as_str()))
            })
            .collect();
        TasksReport {
            sampled_at_ms: now.at_ms,
            source: source.into(),
            machine: self.machine_load(before.machine, now.machine),
            panes,
            outside,
        }
    }

    fn machine_load(&self, before: Option<MachineCpu>, now: Option<MachineCpu>) -> MachineLoad {
        let meminfo = std::fs::read_to_string(&self.meminfo).unwrap_or_default();
        let kb = |key| procinfo::parse_meminfo_kb(&meminfo, key);
        let cpu = before.zip(now).and_then(|(before, now)| {
            let total = now.total.checked_sub(before.total)?;
            let busy = now.busy.checked_sub(before.busy)?;
            (busy * 1000).checked_div(total).map(|share| share.min(1000) as u32)
        });
        let cores = now.map(|cpu| cpu.cores).filter(|cores| *cores > 0).unwrap_or_else(|| {
            thread::available_parallelism().map_or(0, |cores| cores.get() as u32)
        });
        MachineLoad {
            cores,
            cpu,
            total_kb: kb("MemTotal").or_else(procinfo::total_memory_kb),
            available_kb: kb("MemAvailable"),
            swap_total_kb: kb("SwapTotal"),
            swap_free_kb: kb("SwapFree"),
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    fn is_watched(&self) -> bool {
        lock(&self.list).is_some()
    }

    #[cfg(all(test, target_os = "linux"))]
    fn drop_list(&self) {
        *lock(&self.list) = None;
    }
}

struct Point {
    slot: u32,
    epoch: u64,
    /// CPU share and memory in KiB.
    measured: Option<(u32, u64)>,
}

impl Look {
    /// The same pane in this look.
    fn pane(&self, pane: &PaneLook) -> Option<&PaneLook> {
        self.panes.iter().find(|p| (p.slot, p.epoch) == (pane.slot, pane.epoch))
    }
}

/// The processes of one pane.
pub(crate) fn members(manager: &SessionManager, slot: u32, session_pid: u32) -> Vec<ProcSample> {
    if manager.cgroup_memory_enabled() {
        members_of_group(manager, slot)
    } else {
        members_below(session_pid, &ProcessIndex::new(&procinfo::process_table_lite()))
    }
}

fn members_of_group(manager: &SessionManager, slot: u32) -> Vec<ProcSample> {
    proc_facts::sample(&manager.pane_pids(slot))
}

/// The processes of a pane without control groups. `amber run` isn't one of
/// them: with control groups it's outside too.
fn members_below(session_pid: u32, index: &ProcessIndex) -> Vec<ProcSample> {
    let mut pids = index.descendants_of(session_pid);
    pids.retain(|pid| *pid != session_pid);
    let own = proc_facts::sample(&[session_pid]);
    let is_supervisor = own.first().is_some_and(|own| own.name == "amber");
    let mut members = if is_supervisor { Vec::new() } else { own };
    members.extend(proc_facts::sample(&pids));
    members
}

fn process_cpu(before: &PaneLook, process: &ProcSample, elapsed: Duration) -> Option<u32> {
    let same = |p: &&ProcSample| (p.pid, p.start_time) == (process.pid, process.start_time);
    // One that wasn't there yet has used everything since then.
    let ticks = before.members.iter().find(same).map_or(0, |p| p.cpu_ticks);
    task_model::cpu_share(ticks, process.cpu_ticks, proc_facts::ticks_per_second(), elapsed)
}

fn pane_cpu(before: &PaneLook, now: &PaneLook, elapsed: Duration) -> Option<u32> {
    match (&before.cpu, &now.cpu) {
        (PaneCpu::Counted(before), PaneCpu::Counted(now)) => {
            task_model::cpu_share((*before)?, (*now)?, 1_000_000, elapsed)
        }
        _ => {
            let shares = now.members.iter().filter_map(|p| process_cpu(before, p, elapsed));
            Some(shares.fold(0, u32::saturating_add))
        }
    }
}

fn describe(
    pane: &PaneLook,
    before: Option<&PaneLook>,
    elapsed: Duration,
    open: bool,
) -> PaneTasks {
    let main = pane.session_pid.and_then(|pid| task_model::main_process(pid, &pane.members));
    let left_behind = pane
        .session_pid
        .map(|pid| task_model::left_behind(pid, &pane.members))
        .unwrap_or_default();
    let mut tasks = PaneTasks {
        name: pane.name.clone(),
        slot: pane.slot,
        cpu: before.and_then(|before| pane_cpu(before, pane, elapsed)),
        memory_kb: pane.memory_kb,
        swap_kb: pane.swap_kb,
        process_count: pane.members.len() as u32,
        paused_count: pane.members.iter().filter(|m| m.paused).count() as u32,
        left_behind_count: left_behind.len() as u32,
        main,
        ..PaneTasks::default()
    };
    if !open {
        return tasks;
    }
    let processes = pane.members.iter().map(|process| TaskProcess {
        pid: process.pid,
        parent: process.ppid,
        start_time: process.start_time,
        name: process.name.clone(),
        cpu: before.and_then(|before| process_cpu(before, process, elapsed)),
        memory_kb: process.rss_kb,
        paused: process.paused,
        left_behind: left_behind.contains(&process.pid),
        ..TaskProcess::default()
    });
    let (listed, not_listed) =
        task_model::largest(processes.collect(), main.map(|main| main.pid), MAX_LISTED);
    tasks.processes = Some(listed);
    tasks.not_listed = not_listed;
    tasks
}

type ProcessId = (u32, u64);

/// Finds out what takes longer: script, folder and ports of a process. Shared by
/// everyone who asks for the same list.
struct Lookups {
    find: Box<dyn Fn(u32) -> Details + Send + Sync>,
    state: Mutex<LookupState>,
    finished: Condvar,
}

#[derive(Default)]
struct LookupState {
    known: HashMap<ProcessId, Known>,
    /// With the time it started. One that is stuck stays here.
    running: HashMap<ProcessId, Instant>,
    threads: usize,
}

struct Known {
    details: Details,
    ports: Vec<u16>,
    at: Instant,
}

impl Lookups {
    fn new(find: impl Fn(u32) -> Details + Send + Sync + 'static) -> Arc<Self> {
        let find = Box::new(find);
        Arc::new(Self { find, state: Mutex::default(), finished: Condvar::new() })
    }

    /// Complete the processes in this report. What isn't found in time is left
    /// out, or as old as it is.
    fn add_details(self: &Arc<Self>, report: &mut TasksReport, sampled_at: Instant) {
        let mut processes: Vec<&mut TaskProcess> =
            report.panes.iter_mut().filter_map(|pane| pane.processes.as_mut()).flatten().collect();
        let ids: Vec<ProcessId> = processes.iter().map(|p| (p.pid, p.start_time)).collect();
        let state = self.look_up(&ids, sampled_at);
        for (process, id) in processes.iter_mut().zip(ids) {
            process.age_s = proc_facts::age_seconds(process.start_time);
            let Some(Known { details, ports, .. }) = state.known.get(&id) else { continue };
            let name = std::mem::take(&mut process.name);
            (process.name, process.script) = name_and_script(name, details.script.clone());
            process.folder = details.folder.as_ref().map(|folder| {
                let folder = proc_facts::printable(&folder.to_string_lossy());
                folder.trim_end_matches(" (deleted)").chars().take(MAX_FOLDER_CHARS).collect()
            });
            process.ports = ports.clone();
        }
    }

    /// Look at the processes nobody has looked at since then, and wait for it,
    /// but not for long.
    fn look_up(self: &Arc<Self>, ids: &[ProcessId], since: Instant) -> MutexGuard<'_, LookupState> {
        let mut state = lock(&self.state);
        let LookupState { known, running, threads } = &mut *state;
        known.retain(|id, known| known.at >= since || running.contains_key(id) || ids.contains(id));
        let is_new = |id: &&ProcessId| {
            !running.contains_key(id) && known.get(id).is_none_or(|known| known.at < since)
        };
        let new: Vec<ProcessId> = ids.iter().filter(is_new).copied().collect();
        if !new.is_empty() && *threads < MAX_LOOKUPS {
            let (lookups, wanted) = (Arc::clone(self), new.clone());
            if thread::Builder::new().spawn(move || lookups.run(&wanted)).is_ok() {
                *threads += 1;
                running.extend(new.into_iter().map(|id| (id, Instant::now())));
            }
        }
        loop {
            let left = |started: &Instant| LOOKUP_TIME.saturating_sub(started.elapsed());
            let longest = ids.iter().filter_map(|id| state.running.get(id)).map(left).max();
            match longest {
                Some(left) if !left.is_zero() => {
                    let waited = self.finished.wait_timeout(state, left);
                    state = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
                _ => return state,
            }
        }
    }

    fn run(&self, ids: &[ProcessId]) {
        let pids: Vec<u32> = ids.iter().map(|(pid, _)| *pid).collect();
        let mut ports = proc_facts::listening_ports(&pids);
        for id in ids {
            let details = (self.find)(id.0);
            let ports = ports.remove(&id.0).unwrap_or_default();
            let mut state = lock(&self.state);
            state.known.insert(*id, Known { details, ports, at: Instant::now() });
            state.running.remove(id);
        }
        lock(&self.state).threads -= 1;
        self.finished.notify_all();
    }
}

/// A script that is run directly has its own name, cut after 15 bytes.
fn name_and_script(name: String, script: Option<String>) -> (String, Option<String>) {
    const LONGEST_NAME: usize = 15;
    match script {
        Some(script) if script == name => (script, None),
        Some(script) if name.len() >= LONGEST_NAME && script.starts_with(&name) => (script, None),
        script => (name, script),
    }
}

/// The largest apps, and the busiest ones among the rest.
fn largest_and_busiest(mut apps: Vec<OutsideLoad>) -> Vec<OutsideLoad> {
    apps.sort_by(|a, b| b.memory_kb.cmp(&a.memory_kb).then_with(|| a.label.cmp(&b.label)));
    let mut rest = apps.split_off(apps.len().min(LARGEST_APPS));
    rest.retain(|app| app.cpu.is_some_and(|cpu| cpu > 0));
    rest.sort_by_key(|app| std::cmp::Reverse(app.cpu));
    rest.truncate(BUSIEST_APPS);
    apps.append(&mut rest);
    apps
}

#[derive(Clone, Copy, Debug)]
struct MachineCpu {
    busy: u64,
    total: u64,
    cores: u32,
}

/// The first lines of `/proc/stat`: time spent by all cores together, then by
/// each core.
#[cfg(target_os = "linux")]
fn parse_machine_cpu(stat: &str) -> Option<MachineCpu> {
    let mut lines = stat.lines();
    // user nice system idle iowait irq softirq steal. Guests are part of user.
    let times: Vec<u64> = lines
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .take(8)
        .filter_map(|time| time.parse().ok())
        .collect();
    let total: u64 = times.iter().sum();
    let idle = times.get(3)? + times.get(4)?;
    let cores = lines.take_while(|line| line.starts_with("cpu")).count() as u32;
    Some(MachineCpu { busy: total - idle, total, cores })
}

#[cfg(target_os = "linux")]
fn machine_cpu() -> Option<MachineCpu> {
    parse_machine_cpu(&std::fs::read_to_string("/proc/stat").ok()?)
}

#[cfg(not(target_os = "linux"))]
fn machine_cpu() -> Option<MachineCpu> {
    None
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_millis() as u64)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use amber_core::state::SessionKind;

    fn outside(label: &str, cpu: Option<u32>, memory_kb: u64) -> OutsideLoad {
        OutsideLoad { label: label.into(), cpu, memory_kb }
    }

    #[test]
    fn busy_apps_are_listed_even_if_they_are_small() {
        let mut apps: Vec<OutsideLoad> =
            (0..20).map(|i| outside(&format!("app{i}"), Some(0), 1000 - i)).collect();
        for i in [12, 13, 14, 15, 16] {
            apps[i].cpu = Some(i as u32 * 10);
        }
        apps[17].cpu = None;
        let shown: Vec<String> = largest_and_busiest(apps).into_iter().map(|a| a.label).collect();
        assert_eq!(shown[..8], ["app0", "app1", "app2", "app3", "app4", "app5", "app6", "app7"]);
        assert_eq!(shown[8..], ["app16", "app15", "app14", "app13"]);
    }

    #[test]
    fn an_idle_machine_does_not_fill_up_the_list() {
        let apps = (0..20).map(|i| outside(&format!("app{i}"), Some(0), 1000 - i)).collect();
        assert_eq!(largest_and_busiest(apps).len(), 8);
    }

    #[test]
    fn waiting_for_the_disk_is_not_work() {
        let stat = "cpu  100 5 50 1000 200 3 2 0 40 0\ncpu0 1 1 1 1 1 1 1 1 1 1\ncpu1 1 1\nintr 5\n";
        let cpu = parse_machine_cpu(stat).unwrap();
        assert_eq!((cpu.busy, cpu.total, cpu.cores), (160, 1360, 2));
        assert!(parse_machine_cpu("intr 5\n").is_none());
    }

    #[test]
    fn a_program_named_after_its_script_is_shown_once() {
        let named = |name: &str, script: &str| name_and_script(name.into(), Some(script.into()));
        assert_eq!(named("node", "vite.js"), ("node".into(), Some("vite.js".into())));
        assert_eq!(named("build.sh", "build.sh"), ("build.sh".into(), None));
        // Linux cuts a name after 15 bytes.
        assert_eq!(named("generate-report", "generate-reports.py"), ("generate-reports.py".into(), None));
        assert_eq!(named("node", "node-server.js"), ("node".into(), Some("node-server.js".into())));
    }

    struct Bench {
        _dir: tempfile::TempDir,
        manager: Arc<SessionManager>,
        tasks: Arc<Tasks>,
    }

    /// Real shells, without control groups.
    fn bench(panes: &[&str]) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(dir.path().join("state")).unwrap());
        for name in panes {
            manager.create(name, dir.path(), SessionKind::Shell).unwrap();
        }
        let tasks = Tasks::new(Arc::clone(&manager), "/proc/meminfo".into());
        Bench { _dir: dir, manager, tasks }
    }

    impl Bench {
        fn points(&self, name: &str) -> usize {
            let report = self.tasks.answer(&[], true);
            let pane = report.panes.into_iter().find(|p| p.name == name).unwrap();
            let history = pane.history.expect("asked for");
            assert_eq!(history.cpu.len(), history.memory_mb.len());
            history.cpu.len()
        }
    }

    #[test]
    fn a_drive_that_does_not_answer_holds_up_nothing_else() {
        let mut bench = bench(&["amber-1-1-0-a", "amber-1-1-1-b"]);
        let pid = |name: &str| bench.manager.session(name).unwrap().pid().unwrap();
        let (stuck, fine) = (pid("amber-1-1-0-a"), pid("amber-1-1-1-b"));
        let drive = Arc::new(Mutex::new(()));
        let answering = Arc::clone(&drive);
        Arc::get_mut(&mut bench.tasks).unwrap().lookups = Lookups::new(move |pid| {
            if pid == stuck {
                drop(lock(&answering));
            }
            Details { script: Some("found".into()), folder: None }
        });
        let answer = |open: &str| {
            let started = Instant::now();
            let report = bench.tasks.answer(&[open.into()], true);
            let pane = report.panes.into_iter().find(|pane| pane.name == open).unwrap();
            let process = pane.processes.unwrap().swap_remove(0);
            (process.pid, process.script.is_some(), started.elapsed())
        };

        let gone = lock(&drive);
        thread::scope(|scope| {
            let waiting = scope.spawn(|| answer("amber-1-1-0-a"));
            eventually(|| !lock(&bench.tasks.lookups.state).running.is_empty());
            let started = Instant::now();
            bench.tasks.look_again();
            bench.tasks.forget_unwatched(Instant::now());
            assert!(started.elapsed() < LOOKUP_TIME / 4, "{:?}", started.elapsed());
            let (pid, found, took) = answer("amber-1-1-1-b");
            assert_eq!((pid, found), (fine, true));
            assert!(took < LOOKUP_TIME, "{took:?}");
            assert!(!waiting.join().unwrap().1, "its name is all there is");
        });
        // Nobody waits twice, and no more threads pile up.
        for _ in 0..3 {
            let (pid, found, took) = answer("amber-1-1-0-a");
            assert_eq!((pid, found), (stuck, false));
            assert!(took < LOOKUP_TIME, "{took:?}");
            bench.tasks.look_again();
        }
        assert_eq!(lock(&bench.tasks.lookups.state).threads, 1);

        drop(gone);
        eventually(|| lock(&bench.tasks.lookups.state).threads == 0);
        assert!(answer("amber-1-1-0-a").1);
    }

    #[test]
    fn everyone_with_the_same_list_gets_the_details_that_are_looked_up_once() {
        let looked = Arc::new(AtomicU64::default());
        let counted = Arc::clone(&looked);
        let lookups = Lookups::new(move |_| {
            thread::sleep(Duration::from_millis(50));
            counted.fetch_add(1, Ordering::SeqCst);
            Details { script: Some("found".into()), folder: None }
        });
        let own = std::process::id();
        let list = |start_time| {
            let process = TaskProcess { pid: own, start_time, ..TaskProcess::default() };
            let pane = PaneTasks { processes: Some(vec![process]), ..PaneTasks::default() };
            TasksReport { panes: vec![pane], ..TasksReport::default() }
        };
        let is_complete = |report: &TasksReport| {
            report.panes[0].processes.as_ref().unwrap()[0].script.as_deref() == Some("found")
        };
        let sampled_at = Instant::now();
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut report = list(7);
                    lookups.add_details(&mut report, sampled_at);
                    assert!(is_complete(&report));
                });
            }
        });
        assert_eq!(looked.load(Ordering::SeqCst), 1);

        // A newer list looks again, and forgets who isn't there any more.
        lookups.add_details(&mut list(7), Instant::now());
        assert_eq!(looked.load(Ordering::SeqCst), 2);
        lookups.add_details(&mut list(8), Instant::now());
        assert_eq!(lock(&lookups.state).known.keys().collect::<Vec<_>>(), [&(own, 8)]);
    }

    fn eventually(mut check: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn history_follows_a_rename_and_never_reaches_a_new_pane() {
        let bench = bench(&["amber-1-1-0-a"]);
        assert_eq!(bench.points("amber-1-1-0-a"), 0);
        bench.tasks.record_history();
        bench.tasks.record_history();
        assert_eq!(bench.points("amber-1-1-0-a"), 2);

        bench.manager.rename("amber-1-1-0-a", "amber-2-1-0-a").unwrap();
        bench.tasks.drop_list();
        assert_eq!(bench.points("amber-2-1-0-a"), 2);

        let slot = |name: &str| {
            bench.manager.guard_panes().iter().find(|pane| pane.name == name).unwrap().slot
        };
        let old = slot("amber-2-1-0-a");
        bench.manager.remove("amber-2-1-0-a").unwrap();
        bench.manager.create("amber-1-1-0-b", "/", SessionKind::Shell).unwrap();
        assert_eq!(slot("amber-1-1-0-b"), old, "the slot is used again");
        bench.tasks.drop_list();
        assert_eq!(bench.points("amber-1-1-0-b"), 0);
    }

    #[test]
    fn history_is_recorded_from_control_groups_without_anyone_watching() {
        let dir = tempfile::tempdir().unwrap();
        let groups = tempfile::tempdir().unwrap();
        let cgroups = crate::cgroup::CgroupManager::test_root(groups.path());
        let config = amber_core::state::Config::default();
        let manager =
            Arc::new(SessionManager::new_with_cgroups(dir.path().join("state"), config, cgroups).unwrap());
        manager.create("amber-1-1-0-a", dir.path(), SessionKind::Shell).unwrap();
        let slot = manager.guard_panes()[0].slot;
        let workload = groups.path().join(format!("session-{slot}/workload"));
        std::fs::create_dir_all(&workload).unwrap();
        std::fs::write(workload.join("memory.current"), "314572800\n").unwrap();
        let used = |usec: u64| {
            std::fs::write(workload.join("cpu.stat"), format!("usage_usec {usec}\n")).unwrap();
        };
        let tasks = Tasks::with(Arc::clone(&manager), "/proc/meminfo".into(), true);
        let points = || {
            let histories = lock(&tasks.histories);
            histories.get(&slot).map(History::points).unwrap_or_default()
        };

        used(1_000_000);
        tasks.record_history();
        assert_eq!(points().cpu.len(), 0, "one reading says nothing about CPU");
        thread::sleep(Duration::from_millis(100));
        used(1_000_000 + 50_000);
        tasks.record_history();
        assert_eq!(points().memory_mb, [300]);
        assert!((100..=500).contains(&points().cpu[0]), "{:?}", points());

        std::fs::remove_file(workload.join("cpu.stat")).unwrap();
        tasks.record_history();
        assert_eq!(points().cpu.len(), 1, "an unknown value is not recorded as zero");
        assert!(!tasks.is_watched());
        let report = tasks.answer(&[], false);
        assert_eq!((report.source.as_str(), report.panes[0].cpu), (TASKS_SOURCE_CGROUP2, None));
        assert_eq!(report.panes[0].memory_kb, Some(300 * 1024));
    }

    #[test]
    fn clients_share_one_list_for_two_seconds() {
        let bench = bench(&["amber-1-1-0-a"]);
        let first = bench.tasks.answer(&[], false);
        let second = bench.tasks.answer(&["amber-1-1-0-a".into()], false);
        assert_eq!(first.sampled_at_ms, second.sampled_at_ms);
        assert!(second.panes[0].processes.is_some());
        std::thread::sleep(LIST_MAX_AGE);
        assert!(bench.tasks.answer(&[], false).sampled_at_ms > first.sampled_at_ms);
    }

    #[test]
    fn the_list_after_an_action_is_a_new_one() {
        let bench = bench(&["amber-1-1-0-a"]);
        let first = bench.tasks.answer(&[], false).sampled_at_ms;
        std::thread::sleep(Duration::from_millis(5));
        bench.tasks.look_again();
        let second = bench.tasks.answer(&[], false).sampled_at_ms;
        assert!(second > first);
        let between = lock(&bench.tasks.list).as_ref().map(|list| list.now.at - list.before.at);
        // CPU use over a few milliseconds would be a random number.
        assert!(between.unwrap() >= SECOND_LOOK_AFTER);
        assert_eq!(bench.tasks.answer(&[], false).sampled_at_ms, second, "only once");
    }

    #[test]
    fn nothing_is_read_when_nobody_watches() {
        let bench = bench(&["amber-1-1-0-a"]);
        bench.tasks.record_history();
        assert!(!bench.tasks.is_watched(), "recording alone isn't watching");
        bench.tasks.answer(&[], false);
        assert!(bench.tasks.is_watched());
        bench.tasks.forget_unwatched(Instant::now() + WATCH_FOR);
        assert!(!bench.tasks.is_watched());
    }

    #[test]
    fn one_connection_cannot_use_up_all_places() {
        let bench = bench(&[]);
        let mut held: Vec<Permit> = Vec::new();
        for _ in 0..100 {
            held.extend(bench.tasks.admit(1));
        }
        assert_eq!(held.len(), MAX_PER_CONNECTION);
        assert!(bench.tasks.admit(2).is_some());
        held.pop();
        assert!(bench.tasks.admit(1).is_some(), "a place becomes free");
        for connection in 10..100 {
            held.extend(bench.tasks.admit(connection));
        }
        assert_eq!(held.len(), MAX_REQUESTS);
    }
}
