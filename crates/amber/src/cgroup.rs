use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[cfg(any(target_os = "linux", test))]
const DAEMON_MEMORY_LOW_BYTES: u64 = 128 * 1024 * 1024;
const DAEMON_CPU_WEIGHT: u64 = 10_000;
const FOREGROUND_CPU_WEIGHT: u64 = 1_000;
const BACKGROUND_CPU_WEIGHT: u64 = 100;
const KILL_TIMEOUT: Duration = Duration::from_secs(2);
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CgroupRole {
    Supervisor,
    Workload,
}

/// What happened when a pane's hard limit was written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LimitOutcome {
    Applied,
    /// The kernel has no swap accounting. The limit holds, but the pane may
    /// swap for longer before a job is stopped.
    AppliedWithoutSwapCap,
    /// No containment here, so the pane runs without a limit.
    Unavailable,
}

#[derive(Debug)]
pub struct CgroupManager {
    root: Option<PathBuf>,
    mount_point: Option<PathBuf>,
    /// Memory containment and CPU weighting are negotiated independently:
    /// missing CPU delegation must never turn off the required memory path.
    cpu_enabled: bool,
    /// A persistent cgroup permission/configuration error must not flood the
    /// daemon log on every focus/input event. A successful full reconciliation
    /// clears this latch so a later regression is still visible once.
    cpu_weight_error_reported: std::sync::atomic::AtomicBool,
}

impl Clone for CgroupManager {
    fn clone(&self) -> Self {
        CgroupManager {
            root: self.root.clone(),
            mount_point: self.mount_point.clone(),
            cpu_enabled: self.cpu_enabled,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(
                self.cpu_weight_error_reported
                    .load(std::sync::atomic::Ordering::SeqCst),
            ),
        }
    }
}

#[derive(Debug)]
#[cfg(any(target_os = "linux", test))]
struct CgroupMount {
    root: PathBuf,
    mount_point: PathBuf,
}

/// Raw explicit-details counters for one session leaf (see
/// [`CgroupManager::session_memory_sample`]). `stat` holds only the keys
/// actually present in `memory.stat`, in bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionMemorySample {
    pub current_kib: Option<u64>,
    pub stat: std::collections::HashMap<String, u64>,
}

/// Parse a cgroup2 `memory.stat` body by key. Order-independent; unknown
/// keys are kept (callers pick the ones they understand); malformed lines
/// (wrong field count, non-numeric value) are skipped — absent, never
/// zero-filled. Duplicate keys keep the last value.
pub fn parse_memory_stat_by_key(body: &str) -> std::collections::HashMap<String, u64> {
    let mut out = std::collections::HashMap::new();
    for line in body.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        if fields.next().is_some() {
            continue;
        }
        if let Ok(value) = value.parse::<u64>() {
            out.insert(key.to_string(), value);
        }
    }
    out
}

#[derive(Debug)]
struct SessionPaths {
    parent: PathBuf,
    supervisor: PathBuf,
    workload: PathBuf,
}

impl SessionPaths {
    fn new(root: &Path, slot: u32) -> io::Result<Self> {
        if slot == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cgroup slot must be at least 1",
            ));
        }
        validate_absolute(root)?;
        let parent = root.join(format!("session-{slot}"));
        Ok(Self {
            supervisor: parent.join("supervisor"),
            workload: parent.join("workload"),
            parent,
        })
    }
}

impl CgroupManager {
    pub fn disabled() -> Self {
        Self {
            root: None,
            mount_point: None,
            cpu_enabled: false,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        fs::create_dir_all(&root).expect("create fake cgroup root");
        Self {
            root: Some(root),
            mount_point: None,
            cpu_enabled: false,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_root_with_cpu(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        fs::create_dir_all(root.join("_daemon")).expect("create fake cgroup daemon");
        fs::write(root.join("_daemon/cpu.weight"), "").expect("create fake daemon cpu weight");
        Self {
            root: Some(root),
            mount_point: None,
            cpu_enabled: true,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn activate() -> Self {
        #[cfg(target_os = "linux")]
        {
            match Self::activate_linux() {
                Ok(manager) => manager,
                Err(error) => {
                    eprintln!("amber: memory containment disabled: {error}");
                    Self::disabled()
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::disabled()
        }
    }

    #[cfg(target_os = "linux")]
    fn activate_linux() -> io::Result<Self> {
        let unified = parse_unified_path(&fs::read_to_string("/proc/self/cgroup")?)?;
        let mount = parse_cgroup2_mount(&fs::read_to_string("/proc/self/mountinfo")?, &unified)?;
        let root = resolve_cgroup_path(&mount, &unified)?;
        Self::activate_at(root, mount.mount_point)
    }

    /// Activate the mandatory memory controller and, when delegated, the
    /// optional CPU controller. Kept path-based so fake cgroup layouts can
    /// exercise the exact activation behavior without touching `/sys`.
    #[cfg(any(target_os = "linux", test))]
    fn activate_at(root: PathBuf, mount_point: PathBuf) -> io::Result<Self> {
        let controllers = fs::read_to_string(root.join("cgroup.controllers"))?;
        if !controllers.split_whitespace().any(|name| name == "memory") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "delegated cgroup has no memory controller",
            ));
        }

        let daemon = root.join("_daemon");
        match fs::create_dir(&daemon) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let pid = std::process::id().to_string();
        write_control(&daemon.join("cgroup.procs"), &pid)?;
        let cpu_offered = controllers.split_whitespace().any(|name| name == "cpu");
        let cpu_enabled = if cpu_offered {
            match write_control(&root.join("cgroup.subtree_control"), "+cpu +memory") {
                Ok(()) => true,
                Err(error) => {
                    eprintln!(
                        "amber: optional CPU cgroup delegation unavailable; continuing with memory containment: {error}"
                    );
                    if let Err(memory_error) =
                        write_control(&root.join("cgroup.subtree_control"), "+memory")
                    {
                        if let Err(rollback) = write_control(&root.join("cgroup.procs"), &pid) {
                            eprintln!("amber: cgroup activation rollback failed: {rollback}");
                        }
                        if let Err(cleanup) = fs::remove_dir(&daemon) {
                            eprintln!("amber: cgroup activation cleanup failed: {cleanup}");
                        }
                        return Err(memory_error);
                    }
                    false
                }
            }
        } else if let Err(error) = write_control(&root.join("cgroup.subtree_control"), "+memory") {
            if let Err(rollback) = write_control(&root.join("cgroup.procs"), &pid) {
                eprintln!("amber: cgroup activation rollback failed: {rollback}");
            }
            if let Err(cleanup) = fs::remove_dir(&daemon) {
                eprintln!("amber: cgroup activation cleanup failed: {cleanup}");
            }
            return Err(error);
        } else {
            false
        };
        if let Err(error) = write_control(
            &daemon.join("memory.low"),
            &DAEMON_MEMORY_LOW_BYTES.to_string(),
        ) {
            eprintln!("amber: could not reserve daemon memory.low: {error}");
        }
        // ManagedOOMPreference=avoid on the service cgroup does not propagate
        // into delegated children. oomd scores each child on its own, and
        // killing _daemon restarts every pane.
        set_oomd_preference(&daemon, "user.oomd_omit");
        let manager = Self {
            root: Some(root),
            mount_point: Some(mount_point),
            cpu_enabled,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        };
        if cpu_enabled {
            manager.reconcile_cpu_weights(0);
        }
        Ok(manager)
    }

    pub fn is_enabled(&self) -> bool {
        self.root.is_some() && self.mount_point.is_some()
    }

    /// Whether this manager can apply optional CPU weights. This says nothing
    /// about memory containment, which remains governed by [`Self::is_enabled`].
    pub fn cpu_enabled(&self) -> bool {
        self.cpu_enabled
    }

    /// Reapply CPU priority without imposing a CPU quota. The daemon is kept
    /// responsive at 10000, the focused session receives 1000, and every
    /// other session gets 100. Any filesystem/controller failure is strictly
    /// best-effort: session lifecycle and focus/input must continue normally.
    pub fn reconcile_cpu_weights(&self, foreground_slot: u32) {
        if !self.cpu_enabled {
            return;
        }
        let Some(root) = &self.root else {
            return;
        };

        let mut first_error = write_control_nonblocking(
            &root.join("_daemon/cpu.weight"),
            &DAEMON_CPU_WEIGHT.to_string(),
        )
        .err();
        match fs::read_dir(root) {
            Ok(entries) => {
                if let Some(error) = reconcile_session_cpu_weights(
                    entries.map(|entry| entry.map(|entry| (entry.file_name(), entry.path()))),
                    foreground_slot,
                ) {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }

        if let Some(error) = first_error {
            if self
                .cpu_weight_error_reported
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .is_ok()
            {
                eprintln!("amber: optional CPU weighting unavailable; continuing: {error}");
            }
        } else {
            self.cpu_weight_error_reported
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn prepare_session(&self, slot: u32) -> io::Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        if self.mount_point.is_none() {
            #[cfg(test)]
            {
                let fail = root.join(format!(".fail-prepare-{slot}"));
                if fail.exists() {
                    fs::remove_file(fail)?;
                    return Err(io::Error::other("injected cgroup prepare failure"));
                }
            }
            let paths = SessionPaths::new(root, slot)?;
            self.remove_session(slot)?;
            for path in [&paths.parent, &paths.supervisor, &paths.workload] {
                fs::create_dir(path)?;
                fs::write(path.join("cgroup.procs"), "")?;
                fs::write(path.join("cgroup.events"), "populated 0\n")?;
                fs::write(path.join("memory.high"), "max")?;
            }
            for (file, value) in [
                ("memory.max", "max"),
                ("memory.swap.max", "max"),
                ("memory.oom.group", "0"),
                ("cgroup.freeze", "0"),
                ("memory.events.local", "oom 0\noom_kill 0\n"),
            ] {
                fs::write(paths.workload.join(file), value)?;
            }
            #[cfg(test)]
            if root.join(format!(".no-limit-{slot}")).exists() {
                fs::remove_file(paths.workload.join("memory.max"))?;
            }
            fs::write(paths.parent.join("cgroup.subtree_control"), "+memory")?;
            if self.cpu_enabled {
                fs::write(paths.parent.join("cpu.weight"), "")?;
            }
            protect_session_from_oomd(&paths);
            return Ok(());
        }
        let paths = SessionPaths::new(root, slot)?;
        if paths.parent.exists() {
            if !self.kill_session(slot)? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("session-{slot} cgroup stayed populated"),
                ));
            }
            self.remove_session(slot)?;
        }

        let result = (|| {
            fs::create_dir(&paths.parent)?;
            fs::create_dir(&paths.supervisor)?;
            fs::create_dir(&paths.workload)?;
            write_control(&paths.parent.join("cgroup.subtree_control"), "+memory")?;
            protect_session_from_oomd(&paths);
            Ok(())
        })();
        if result.is_err() {
            let _ = self.remove_session(slot);
        }
        result
    }

    pub fn aggregate_current_kb(&self) -> io::Result<Option<u64>> {
        self.read_current_kb(self.root.as_deref())
    }

    pub fn lowest_finite_limit_kb(&self) -> io::Result<Option<u64>> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let mount_point = self.mount_point.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing cgroup2 mount boundary")
        })?;
        if !root.starts_with(mount_point) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cgroup root is outside its mount point",
            ));
        }
        let mut lowest: Option<u64> = None;
        for ancestor in root.ancestors() {
            for control in ["memory.high", "memory.max"] {
                if let Some(bytes) = read_finite_control(&ancestor.join(control))? {
                    lowest = Some(lowest.map_or(bytes, |current| current.min(bytes)));
                }
            }
            if ancestor == mount_point {
                break;
            }
        }
        Ok(lowest.map(|bytes| bytes / 1024))
    }

    /// One explicit-details sample of a session leaf: the parent-level
    /// `memory.current` charge plus the raw `memory.stat` counters (bytes).
    /// Reads the PARENT only — it already aggregates supervisor + workload,
    /// so summing children too would double-count. Missing files degrade to
    /// `None`/empty (absent fields), never to invented zeros.
    pub fn session_memory_sample(&self, slot: u32) -> io::Result<Option<SessionMemorySample>> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let paths = SessionPaths::new(root, slot)?;
        let current_kib = match read_u64_control(&paths.parent.join("memory.current")) {
            Ok(bytes) => Some(bytes / 1024),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let stat = match fs::read_to_string(paths.parent.join("memory.stat")) {
            Ok(body) => parse_memory_stat_by_key(&body),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => return Err(error),
        };
        Ok(Some(SessionMemorySample { current_kib, stat }))
    }

    pub fn session_current_kb(&self, slot: u32) -> io::Result<Option<u64>> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let paths = SessionPaths::new(root, slot)?;
        self.read_current_kb(Some(&paths.parent))
    }

    /// The group holding a session's agent, shell and jobs.
    pub fn workload_path(&self, slot: u32) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        Some(SessionPaths::new(root, slot).ok()?.workload)
    }

    /// Set or remove (`None`) a pane's hard memory limit. The swap cap always
    /// goes with it: a hard limit with unlimited swap never stops anything, it
    /// only stalls the machine.
    pub fn set_workload_limit(&self, slot: u32, limit_kb: Option<u64>) -> io::Result<LimitOutcome> {
        let Some(workload) = self.workload_path(slot) else {
            return Ok(LimitOutcome::Unavailable);
        };
        let bytes = |kb: Option<u64>| match kb {
            Some(kb) => kb.saturating_mul(1024).to_string(),
            None => "max".to_string(),
        };
        let max = workload.join("memory.max");
        if !max.exists() {
            return Ok(LimitOutcome::Unavailable);
        }
        // Best effort: without it the limit still holds, it is only stricter
        // on jobs that write files quickly.
        let _ = write_control_nonblocking(
            &workload.join("memory.high"),
            &bytes(limit_kb.map(crate::pane_limit::slow_down_kb)),
        );
        let swap = write_control_nonblocking(
            &workload.join("memory.swap.max"),
            &bytes(limit_kb.map(crate::pane_limit::swap_max_kb)),
        );
        write_control_nonblocking(&max, &bytes(limit_kb))?;
        Ok(match swap {
            Ok(()) => LimitOutcome::Applied,
            Err(_) => LimitOutcome::AppliedWithoutSwapCap,
        })
    }

    /// Where control groups are mounted, and the daemon's own group.
    pub fn location(&self) -> Option<(&Path, &Path)> {
        Some((self.mount_point.as_deref()?, self.root.as_deref()?))
    }

    /// Everything charged to a pane's workload, cached files included, and
    /// its swap.
    pub fn workload_usage_kb(&self, slot: u32) -> Option<(u64, u64)> {
        let workload = self.workload_path(slot)?;
        let kb = |file| read_u64_control(&workload.join(file)).ok().map(|bytes| bytes / 1024);
        Some((kb("memory.current")?, kb("memory.swap.current").unwrap_or(0)))
    }

    /// CPU time a pane's workload has used so far, in microseconds.
    pub fn workload_cpu_usec(&self, slot: u32) -> Option<u64> {
        cpu_usec(&self.workload_path(slot)?)
    }

    /// Memory in a pane's workload that the kernel can't simply drop: what it
    /// uses now, minus cached files. A limit below this kills something.
    pub fn workload_held_kb(&self, slot: u32) -> io::Result<Option<u64>> {
        let Some(workload) = self.workload_path(slot) else {
            return Ok(None);
        };
        let current = match read_u64_control(&workload.join("memory.current")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(current.saturating_sub(cached_bytes(&workload)) / 1024))
    }

    /// Pause or resume everything in a pane's workload. `Ok(false)` when there
    /// is nothing to pause here.
    pub fn set_workload_frozen(&self, slot: u32, frozen: bool) -> io::Result<bool> {
        match self.workload_path(slot) {
            Some(workload) => write_freeze(&workload, frozen),
            None => Ok(false),
        }
    }

    /// Whether a pane's workload is paused.
    pub fn workload_frozen(&self, slot: u32) -> bool {
        self.workload_path(slot).is_some_and(|workload| is_frozen(&workload))
    }

    /// Resume every paused workload. Returns how many were paused.
    pub fn thaw_all(&self) -> io::Result<usize> {
        match &self.root {
            Some(root) => thaw_all_in(root),
            None => Ok(0),
        }
    }

    /// Processes killed in a pane's workload for lack of memory, by the kernel
    /// or by systemd-oomd. `None` when this system doesn't report it.
    pub fn workload_kills(&self, slot: u32) -> io::Result<Option<u64>> {
        match self.workload_path(slot) {
            Some(workload) => read_kills(&workload),
            None => Ok(None),
        }
    }

    /// How often a pane ran into its own limit with nothing left to free. A
    /// kill without a rise here was for the whole machine, not this limit.
    pub fn workload_limit_hits(&self, slot: u32) -> Option<u64> {
        let body = fs::read_to_string(self.workload_path(slot)?.join("memory.events.local")).ok()?;
        parse_memory_stat_by_key(&body).get("oom").copied()
    }

    /// Every process in a pane's workload, nested groups included.
    pub fn workload_pids(&self, slot: u32) -> io::Result<Vec<u32>> {
        match self.workload_path(slot) {
            Some(workload) => read_pids(&workload),
            None => Ok(Vec::new()),
        }
    }

    pub fn kill_workload(&self, slot: u32) -> io::Result<bool> {
        let Some(root) = &self.root else {
            return Ok(false);
        };
        if self.mount_point.is_none() {
            return Ok(false);
        }
        kill_tree(&SessionPaths::new(root, slot)?.workload)
    }

    pub fn kill_session(&self, slot: u32) -> io::Result<bool> {
        let Some(root) = &self.root else {
            return Ok(false);
        };
        if self.mount_point.is_none() {
            return Ok(false);
        }
        kill_tree(&SessionPaths::new(root, slot)?.parent)
    }

    pub fn remove_session(&self, slot: u32) -> io::Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let paths = SessionPaths::new(root, slot)?;
        let mut pending = vec![(paths.parent, false)];
        while let Some((path, visited)) = pending.pop() {
            if visited {
                match fs::remove_dir(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                continue;
            }
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.is_dir() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a cgroup directory"));
            }
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            pending.push((path, true));
            for entry in entries {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push((entry.path(), false));
                } else if self.mount_point.is_none() && kind.is_file() {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(())
    }

    fn read_current_kb(&self, path: Option<&Path>) -> io::Result<Option<u64>> {
        let Some(path) = path else {
            return Ok(None);
        };
        match read_u64_control(&path.join("memory.current")) {
            Ok(bytes) => Ok(Some(bytes / 1024)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn reconcile_session_cpu_weights<I>(entries: I, foreground_slot: u32) -> Option<io::Error>
where
    I: IntoIterator<Item = io::Result<(OsString, PathBuf)>>,
{
    let mut first_error = None;
    for entry in entries {
        let (file_name, path) = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                continue;
            }
        };
        let Some(slot) = file_name
            .to_str()
            .and_then(|name| name.strip_prefix("session-"))
            .and_then(|slot| slot.parse::<u32>().ok())
            .filter(|slot| *slot > 0)
        else {
            continue;
        };
        let weight = if slot == foreground_slot {
            FOREGROUND_CPU_WEIGHT
        } else {
            BACKGROUND_CPU_WEIGHT
        };
        if let Err(error) =
            write_control_nonblocking(&path.join("cpu.weight"), &weight.to_string())
        {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    first_error
}

/// Move this short-lived launcher into a numeric session leaf, then replace it
/// with the requested process. A placement failure must not lose the pane.
pub fn exec_current_into(slot: u32, role: CgroupRole, command: Vec<OsString>) -> io::Result<()> {
    let Some((program, args)) = command.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing command",
        ));
    };
    #[cfg(target_os = "linux")]
    if let Err(error) = place_current(slot, role) {
        eprintln!("amber: cgroup placement failed; continuing uncontained: {error}");
    }
    #[cfg(unix)] {
        use std::os::unix::process::CommandExt;
        Err(Command::new(program).args(args).exec())
    }
    #[cfg(not(unix))] {
        let _ = (slot, role, program, args);
        Err(io::Error::new(io::ErrorKind::Unsupported, "cgroup process placement is only supported on Linux"))
    }
}

/// Open the workload placement control while the parent may safely allocate
/// and inspect `/proc`. The returned descriptor is written from `pre_exec`,
/// after fork and immediately before the real agent exec.
#[cfg(target_os = "linux")]
pub(crate) fn open_workload_procs_from_current(slot: u32) -> io::Result<Option<File>> {
    let Some(workload) = current_workload(slot)? else {
        return Ok(None);
    };
    OpenOptions::new()
        .write(true)
        .open(workload.join("cgroup.procs"))
        .map(Some)
}

#[cfg(target_os = "linux")]
fn place_current(slot: u32, role: CgroupRole) -> io::Result<()> {
    let unified = parse_unified_path(&fs::read_to_string("/proc/self/cgroup")?)?;
    let mount = parse_cgroup2_mount(&fs::read_to_string("/proc/self/mountinfo")?, &unified)?;
    let current = resolve_cgroup_path(&mount, &unified)?;
    let Some(target) = placement_target(&current, slot, role) else {
        return Ok(());
    };
    if !target.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing target cgroup {}", target.display()),
        ));
    }
    write_control(&target.join("cgroup.procs"), "0")
}

#[cfg(any(target_os = "linux", test))]
fn placement_target(current: &Path, slot: u32, role: CgroupRole) -> Option<PathBuf> {
    let service_root = match current.file_name()?.to_str()? {
        "_daemon" => current.parent()?,
        "supervisor" | "workload" => {
            let session = current.parent()?;
            let number = session.file_name()?.to_str()?.strip_prefix("session-")?;
            number.parse::<u32>().ok().filter(|slot| *slot > 0)?;
            session.parent()?
        }
        _ => return None,
    };
    let paths = SessionPaths::new(service_root, slot).ok()?;
    Some(match role {
        CgroupRole::Supervisor => paths.supervisor,
        CgroupRole::Workload => paths.workload,
    })
}

/// The workload sibling of the current Amber supervisor. `None` means this
/// process is not inside the expected delegated session hierarchy.
#[cfg(target_os = "linux")]
fn current_workload(slot: u32) -> io::Result<Option<PathBuf>> {
    let unified = match parse_unified_path(&fs::read_to_string("/proc/self/cgroup")?) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mount = match parse_cgroup2_mount(&fs::read_to_string("/proc/self/mountinfo")?, &unified) {
        Ok(mount) => mount,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let current = resolve_cgroup_path(&mount, &unified)?;
    Ok(workload_from_current(&current, slot))
}

/// Kill the workload sibling of the current Amber supervisor. `None` means
/// this process is not inside the expected delegated session hierarchy.
pub fn kill_workload_from_current(slot: u32) -> io::Result<Option<bool>> {
    #[cfg(target_os = "linux")]
    {
        match current_workload(slot)? {
            Some(workload) => kill_tree(&workload).map(Some),
            None => Ok(None),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = slot;
        Ok(None)
    }
}

/// [`CgroupManager::workload_kills`] for the supervisor, which has no manager.
pub fn workload_kills_from_current(slot: u32) -> io::Result<Option<u64>> {
    #[cfg(target_os = "linux")]
    {
        match current_workload(slot)? {
            Some(workload) => read_kills(&workload),
            None => Ok(None),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = slot;
        Ok(None)
    }
}

#[cfg(any(target_os = "linux", test))]
fn workload_from_current(current: &Path, slot: u32) -> Option<PathBuf> {
    if current.file_name()?.to_str()? != "supervisor" {
        return None;
    }
    let session = current.parent()?;
    if session.file_name()?.to_str()? != format!("session-{slot}") {
        return None;
    }
    Some(session.join("workload"))
}

#[cfg(any(target_os = "linux", test))]
fn parse_unified_path(body: &str) -> io::Result<PathBuf> {
    for line in body.lines() {
        let mut fields = line.splitn(3, ':');
        if fields.next() == Some("0") && fields.next() == Some("") {
            let path = PathBuf::from(fields.next().unwrap_or_default());
            validate_absolute(&path)?;
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "unified cgroup entry not found",
    ))
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup2_mount(body: &str, unified: &Path) -> io::Result<CgroupMount> {
    validate_absolute(unified)?;
    for line in body.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        if after.split_whitespace().next() != Some("cgroup2") {
            continue;
        }
        let fields: Vec<_> = before.split_whitespace().collect();
        if fields.len() < 5 {
            continue;
        }
        let root = PathBuf::from(decode_proc_path(fields[3]));
        let mount_point = PathBuf::from(decode_proc_path(fields[4]));
        validate_absolute(&root)?;
        validate_absolute(&mount_point)?;
        if !unified.starts_with(&root) {
            continue;
        }
        return Ok(CgroupMount { root, mount_point });
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cgroup2 mount not found",
    ))
}

#[cfg(any(target_os = "linux", test))]
fn resolve_cgroup_path(mount: &CgroupMount, unified: &Path) -> io::Result<PathBuf> {
    validate_absolute(unified)?;
    let relative = unified.strip_prefix(&mount.root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unified cgroup is outside the cgroup2 mount root",
        )
    })?;
    validate_relative(relative)?;
    let resolved = mount.mount_point.join(relative);
    validate_absolute(&resolved)?;
    Ok(resolved)
}

fn validate_absolute(path: &Path) -> io::Result<()> {
    let mut components = path.components();
    let rooted = match components.next() {
        Some(Component::RootDir) => true,
        #[cfg(windows)]
        Some(Component::Prefix(_)) => components.next() == Some(Component::RootDir),
        _ => false,
    };
    if !rooted || !components.all(|component| matches!(component, Component::Normal(_))) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsafe cgroup path: {}", path.display()),
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn validate_relative(path: &Path) -> io::Result<()> {
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsafe relative cgroup path: {}", path.display()),
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn decode_proc_path(value: &str) -> String {
    value
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn open_control_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).truncate(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    options.open(path)
}

fn write_control_nonblocking(path: &Path, value: &str) -> io::Result<()> {
    open_control_nonblocking(path)?.write_all(value.as_bytes())
}

/// systemd-oomd reads `user.oomd_omit` and `user.oomd_avoid` on the cgroup
/// it might kill. The service unit's ManagedOOMPreference does not copy
/// onto children Amber creates under a delegated controller.
fn set_oomd_preference(path: &Path, name: &str) {
    #[cfg(target_os = "linux")]
    if let Err(err) = set_user_xattr(path, name, b"1") {
        // A filesystem without user xattrs must not block session start.
        if err.raw_os_error() != Some(libc::EOPNOTSUPP) {
            eprintln!("amber: could not set {name} on {}: {err}", path.display());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, name);
    }
}

#[cfg(target_os = "linux")]
fn set_user_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path_c = CString::new(path.as_os_str().as_bytes())?;
    let name_c = CString::new(name)?;
    // Safety: both pointers are NUL-terminated CStrings, and the value buffer
    // is valid for `value.len()` bytes. flags=0 means create or replace.
    let rc = unsafe {
        libc::setxattr(path_c.as_ptr(), name_c.as_ptr(), value.as_ptr().cast(), value.len(), 0)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn read_user_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path_c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let name_c = CString::new(name).ok()?;
    let mut buf = vec![0u8; 32];
    // Safety: both pointers are NUL-terminated CStrings, and the buffer is
    // valid for `buf.len()` bytes.
    let n = unsafe {
        libc::getxattr(path_c.as_ptr(), name_c.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
    };
    buf.truncate(usize::try_from(n).ok()?);
    Some(buf)
}

/// Files a group has cached, and what the kernel remembers about files, all of
/// which it can drop. 0 when it doesn't say.
pub fn cached_bytes(group: &Path) -> u64 {
    let stat = fs::read_to_string(group.join("memory.stat"))
        .map(|body| parse_memory_stat_by_key(&body))
        .unwrap_or_default();
    ["active_file", "inactive_file", "slab_reclaimable"].iter().filter_map(|key| stat.get(*key)).sum()
}

/// CPU time a group has used so far, in microseconds.
pub fn cpu_usec(group: &Path) -> Option<u64> {
    let stat = fs::read_to_string(group.join("cpu.stat")).ok()?;
    parse_memory_stat_by_key(&stat).get("usage_usec").copied()
}

fn is_frozen(group: &Path) -> bool {
    fs::read_to_string(group.join("cgroup.freeze")).is_ok_and(|value| value.trim() == "1")
}

fn write_freeze(group: &Path, frozen: bool) -> io::Result<bool> {
    match write_control(&group.join("cgroup.freeze"), if frozen { "1" } else { "0" }) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Resume every paused `session-*/workload` under an amber service group.
/// Works on the files alone, so it also helps when the daemon is down.
pub fn thaw_all_in(root: &Path) -> io::Result<usize> {
    let mut thawed = 0;
    let mut first_error = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with("session-") {
            continue;
        }
        let workload = entry.path().join("workload");
        if !is_frozen(&workload) {
            continue;
        }
        match write_freeze(&workload, false) {
            Ok(_) => thawed += 1,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(thawed), Err)
}

/// [`thaw_all_in`] for a service, given its group as systemd prints it. That is
/// empty when the service isn't running.
pub fn thaw_service(mount: &Path, control_group: &str) -> io::Result<usize> {
    let group = Path::new(control_group.trim().trim_start_matches('/'));
    if group.as_os_str().is_empty() {
        return Ok(0);
    }
    if !group.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a control group path"));
    }
    thaw_all_in(&mount.join(group))
}

fn read_kills(workload: &Path) -> io::Result<Option<u64>> {
    let body = match fs::read_to_string(workload.join("memory.events.local")) {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(kernel) = parse_memory_stat_by_key(&body).get("oom_kill").copied() else {
        return Ok(None);
    };
    #[cfg(target_os = "linux")]
    let oomd = read_user_xattr(workload, "user.oomd_kill")
        .and_then(|value| String::from_utf8(value).ok()?.trim().parse::<u64>().ok())
        .unwrap_or(0);
    #[cfg(not(target_os = "linux"))]
    let oomd = 0;
    Ok(Some(kernel + oomd))
}

fn read_pids(workload: &Path) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    let mut pending = vec![workload.to_path_buf()];
    while let Some(group) = pending.pop() {
        // A group can vanish between listing and reading it.
        let Ok(body) = fs::read_to_string(group.join("cgroup.procs")) else {
            continue;
        };
        pids.extend(body.lines().filter_map(|line| line.trim().parse::<u32>().ok()));
        let Ok(entries) = fs::read_dir(&group) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            }
        }
    }
    Ok(pids)
}

fn protect_session_from_oomd(paths: &SessionPaths) {
    // Killing the session or supervisor cgroup takes the pane's control
    // process with it. The workload carries no mark, so when systemd-oomd has
    // to act it can pick the pane causing the pressure rather than an app
    // that did nothing wrong. The supervisor then resumes the conversation.
    set_oomd_preference(&paths.parent, "user.oomd_omit");
    set_oomd_preference(&paths.supervisor, "user.oomd_omit");
}

fn write_control(path: &Path, value: &str) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?
        .write_all(value.as_bytes())
}

fn read_u64_control(path: &Path) -> io::Result<u64> {
    let value = fs::read_to_string(path)?;
    value.trim().parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {} value: {error}", path.display()),
        )
    })
}

fn read_finite_control(path: &Path) -> io::Result<Option<u64>> {
    let value = match fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if value.trim() == "max" {
        return Ok(None);
    }
    value.trim().parse().map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {} value: {error}", path.display()),
        )
    })
}

fn kill_tree(target: &Path) -> io::Result<bool> {
    if !target.exists() {
        return Ok(true);
    }
    let fallback = match write_control(&target.join("cgroup.kill"), "1") {
        Ok(()) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error),
    };
    let deadline = Instant::now() + KILL_TIMEOUT;
    loop {
        if fallback && !kill_all_pids(target, deadline)? {
            return Ok(false);
        }
        if !read_populated(target)? {
            // The group outlives its processes. Left paused, the next agent
            // placed in it would never run.
            let _ = write_freeze(target, false);
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(KILL_POLL_INTERVAL);
    }
}

fn read_populated(path: &Path) -> io::Result<bool> {
    let body = match fs::read_to_string(path.join("cgroup.events")) {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.exists() => {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    body.lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some("populated")).then(|| fields.next() == Some("1"))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "missing populated field in {}/cgroup.events",
                    path.display()
                ),
            )
        })
}

#[cfg(target_os = "linux")]
fn kill_all_pids(root: &Path, deadline: Instant) -> io::Result<bool> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        match fs::read_to_string(path.join("cgroup.procs")) {
            Ok(body) => {
                for pid in body
                    .lines()
                    .filter_map(|line| line.trim().parse::<i32>().ok())
                {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    let result = unsafe { libc::kill(pid, libc::SIGKILL) };
                    if result != 0 {
                        let error = io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error);
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        for entry in fs::read_dir(&path)? {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(Instant::now() < deadline)
}

#[cfg(not(target_os = "linux"))]
fn kill_all_pids(_root: &Path, _deadline: Instant) -> io::Result<bool> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "cgroup process termination is only supported on Linux"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn fake_delegated_root(root: &Path, controllers: &str) {
        fs::create_dir_all(root.join("_daemon")).unwrap();
        fs::write(root.join("cgroup.controllers"), controllers).unwrap();
        fs::write(root.join("cgroup.subtree_control"), "").unwrap();
        fs::write(root.join("cgroup.procs"), "").unwrap();
        fs::write(root.join("_daemon/cgroup.procs"), "").unwrap();
        fs::write(root.join("_daemon/cpu.weight"), "").unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn daemon_cgroup_is_omitted_from_oomd() {
        let temp = tempfile::tempdir().unwrap();
        fake_delegated_root(temp.path(), "memory");
        CgroupManager::activate_at(temp.path().to_path_buf(), temp.path().to_path_buf()).unwrap();
        assert_eq!(
            read_user_xattr(&temp.path().join("_daemon"), "user.oomd_omit").as_deref(),
            Some(b"1".as_slice())
        );
    }

    fn fake(slot: u32) -> (tempfile::TempDir, CgroupManager) {
        let temp = tempfile::tempdir().unwrap();
        let manager = CgroupManager::test_root(temp.path());
        manager.prepare_session(slot).unwrap();
        (temp, manager)
    }

    fn body(path: &Path) -> String {
        fs::read_to_string(path).unwrap().trim().to_string()
    }

    #[test]
    fn new_sessions_have_no_soft_limit() {
        let (temp, _m) = fake(3);
        for group in ["session-3", "session-3/supervisor", "session-3/workload"] {
            assert_eq!(body(&temp.path().join(group).join("memory.high")), "max", "{group}");
        }
    }

    #[test]
    fn a_limit_sets_memory_and_swap_together_and_can_be_removed() {
        let (temp, m) = fake(3);
        let w = temp.path().join("session-3/workload");
        assert_eq!(m.set_workload_limit(3, Some(8 * 1024 * 1024)).unwrap(), LimitOutcome::Applied);
        assert_eq!(body(&w.join("memory.max")), "8589934592");
        assert_eq!(body(&w.join("memory.swap.max")), "1073741824");
        assert_eq!(body(&w.join("memory.high")), (8192u64 * 1048576 - 32 * 1048576).to_string());
        assert_eq!(m.set_workload_limit(3, None).unwrap(), LimitOutcome::Applied);
        assert_eq!(body(&w.join("memory.high")), "max");
        assert_eq!(body(&w.join("memory.max")), "max");
        assert_eq!(body(&w.join("memory.swap.max")), "max");
    }

    #[test]
    fn a_kernel_without_swap_accounting_still_gets_the_memory_limit() {
        let (temp, m) = fake(3);
        let w = temp.path().join("session-3/workload");
        fs::remove_file(w.join("memory.swap.max")).unwrap();
        assert_eq!(
            m.set_workload_limit(3, Some(2 * 1024 * 1024)).unwrap(),
            LimitOutcome::AppliedWithoutSwapCap
        );
        assert_eq!(body(&w.join("memory.max")), "2147483648");
    }

    #[test]
    fn a_workloads_cpu_time_is_read_and_a_missing_one_is_not_zero() {
        let (temp, m) = fake(3);
        let stat = temp.path().join("session-3/workload/cpu.stat");
        assert_eq!(m.workload_cpu_usec(3), None);
        fs::write(&stat, "usage_usec 1234567\nuser_usec 1000000\nsystem_usec 234567\n").unwrap();
        assert_eq!(m.workload_cpu_usec(3), Some(1_234_567));
        assert_eq!(CgroupManager::disabled().workload_cpu_usec(3), None);
    }

    #[test]
    fn cached_files_do_not_count_as_held_memory() {
        let (temp, m) = fake(3);
        let w = temp.path().join("session-3/workload");
        assert_eq!(m.workload_held_kb(3).unwrap(), None);
        fs::write(w.join("memory.current"), "5368709120\n").unwrap();
        assert_eq!(m.workload_held_kb(3).unwrap(), Some(5 * 1024 * 1024));
        // `file` also counts tmpfs, which can't be dropped, so it isn't used.
        fs::write(
            w.join("memory.stat"),
            "anon 1073741824\nfile 4294967296\nshmem 1073741824\n\
             inactive_file 2147483648\nactive_file 1073741824\n\
             slab_reclaimable 1073741824\nslab_unreclaimable 7\n",
        )
        .unwrap();
        // Names of files the kernel remembers after a large clone can go too.
        assert_eq!(m.workload_held_kb(3).unwrap(), Some(1024 * 1024));
    }

    #[test]
    fn a_group_without_a_memory_limit_file_reports_unavailable() {
        let (temp, m) = fake(3);
        fs::remove_file(temp.path().join("session-3/workload/memory.max")).unwrap();
        assert_eq!(m.set_workload_limit(3, Some(1024)).unwrap(), LimitOutcome::Unavailable);
        assert_eq!(m.set_workload_limit(9, Some(1024)).unwrap(), LimitOutcome::Unavailable);
    }

    #[test]
    fn disabled_containment_reports_unavailable_not_an_error() {
        let m = CgroupManager::disabled();
        assert_eq!(m.set_workload_limit(3, Some(1)).unwrap(), LimitOutcome::Unavailable);
        assert!(!m.set_workload_frozen(3, true).unwrap());
        assert_eq!(m.thaw_all().unwrap(), 0);
        assert_eq!(m.workload_kills(3).unwrap(), None);
        assert!(m.workload_pids(3).unwrap().is_empty());
        assert_eq!(m.workload_path(3), None);
    }

    #[test]
    fn thaw_all_clears_every_frozen_workload() {
        let (temp, m) = fake(3);
        m.prepare_session(4).unwrap();
        m.prepare_session(5).unwrap();
        assert!(m.set_workload_frozen(3, true).unwrap());
        assert!(m.set_workload_frozen(5, true).unwrap());
        assert_eq!(body(&temp.path().join("session-3/workload/cgroup.freeze")), "1");
        assert_eq!(m.thaw_all().unwrap(), 2);
        for slot in [3, 4, 5] {
            let freeze = temp.path().join(format!("session-{slot}/workload/cgroup.freeze"));
            assert_eq!(body(&freeze), "0");
        }
        assert_eq!(m.thaw_all().unwrap(), 0);
    }

    #[test]
    fn thawing_a_service_needs_only_its_control_group() {
        let (temp, m) = fake(3);
        let mount = temp.path().parent().unwrap();
        let group = format!("/{}", temp.path().file_name().unwrap().to_str().unwrap());
        m.set_workload_frozen(3, true).unwrap();
        assert_eq!(thaw_service(mount, &format!("{group}\n")).unwrap(), 1);
        assert_eq!(body(&temp.path().join("session-3/workload/cgroup.freeze")), "0");
        assert_eq!(thaw_service(mount, &group).unwrap(), 0);
        // systemd prints nothing for a unit that isn't running.
        assert_eq!(thaw_service(mount, "\n").unwrap(), 0);
        assert!(thaw_service(mount, "/../../etc").is_err());
    }

    #[test]
    fn killing_a_tree_always_leaves_it_thawed() {
        // A process placed in a group that stayed frozen would start paused.
        let (temp, _m) = fake(3);
        let w = temp.path().join("session-3/workload");
        fs::write(w.join("cgroup.kill"), "").unwrap();
        fs::write(w.join("cgroup.freeze"), "1").unwrap();
        assert!(kill_tree(&w).unwrap());
        assert_eq!(body(&w.join("cgroup.freeze")), "0");
    }

    #[test]
    fn kills_are_counted_from_the_local_events_only() {
        let (temp, m) = fake(3);
        let w = temp.path().join("session-3/workload");
        assert_eq!(m.workload_kills(3).unwrap(), Some(0));
        fs::write(w.join("memory.events.local"), "low 0\nhigh 9\nmax 70\noom 4\noom_kill 3\noom_group_kill 0\n").unwrap();
        assert_eq!(m.workload_kills(3).unwrap(), Some(3));
        fs::remove_file(w.join("memory.events.local")).unwrap();
        assert_eq!(m.workload_kills(3).unwrap(), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kills_by_systemd_oomd_are_counted_too() {
        let (temp, m) = fake(3);
        set_user_xattr(&temp.path().join("session-3/workload"), "user.oomd_kill", b"4").unwrap();
        assert_eq!(m.workload_kills(3).unwrap(), Some(4));
    }

    #[test]
    fn workload_pids_include_nested_groups() {
        let (temp, m) = fake(3);
        let w = temp.path().join("session-3/workload");
        fs::write(w.join("cgroup.procs"), "10\n11\n").unwrap();
        fs::create_dir(w.join("nested")).unwrap();
        fs::write(w.join("nested/cgroup.procs"), "12\n").unwrap();
        let mut pids = m.workload_pids(3).unwrap();
        pids.sort_unstable();
        assert_eq!(pids, [10, 11, 12]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn session_control_plane_is_omitted_and_workload_can_be_chosen() {
        let temp = tempfile::tempdir().unwrap();
        let manager = CgroupManager::test_root(temp.path());
        manager.prepare_session(3).unwrap();
        assert_eq!(
            read_user_xattr(&temp.path().join("session-3"), "user.oomd_omit").as_deref(),
            Some(b"1".as_slice())
        );
        assert_eq!(
            read_user_xattr(&temp.path().join("session-3/supervisor"), "user.oomd_omit").as_deref(),
            Some(b"1".as_slice())
        );
        assert_eq!(
            read_user_xattr(&temp.path().join("session-3/workload"), "user.oomd_avoid"),
            None,
            "the pane causing the pressure must be a candidate before other apps"
        );
        assert_eq!(
            read_user_xattr(&temp.path().join("session-3/workload"), "user.oomd_omit"),
            None,
            "a last-resort oomd kill must still be able to reach the agent"
        );
    }

    #[test]
    fn parses_only_the_unified_cgroup_entry() {
        let body = "11:memory:/legacy\n0::/user.slice/user-1000.slice/user@1000.service/app.slice/amber.service\n";
        assert_eq!(
            parse_unified_path(body).unwrap(),
            PathBuf::from("/user.slice/user-1000.slice/user@1000.service/app.slice/amber.service")
        );
    }

    #[test]
    fn rejects_parent_and_non_normal_components() {
        assert!(validate_relative(Path::new("../escape")).is_err());
        assert!(validate_relative(Path::new("session-1/../../escape")).is_err());
    }

    #[test]
    fn slot_paths_never_include_session_names() {
        let paths = SessionPaths::new(Path::new("/sys/fs/cgroup/x"), 7).unwrap();
        assert_eq!(paths.parent, PathBuf::from("/sys/fs/cgroup/x/session-7"));
        assert_eq!(paths.supervisor, paths.parent.join("supervisor"));
        assert_eq!(paths.workload, paths.parent.join("workload"));
    }

    #[test]
    fn launcher_derives_only_supported_service_roots_and_numeric_targets() {
        let service = Path::new("/run/cgroup/user.slice/amber.service");
        assert_eq!(
            placement_target(&service.join("_daemon"), 7, CgroupRole::Workload).unwrap(),
            service.join("session-7/workload")
        );
        assert_eq!(
            placement_target(
                &service.join("session-4/supervisor"),
                7,
                CgroupRole::Supervisor,
            )
            .unwrap(),
            service.join("session-7/supervisor")
        );
        assert!(placement_target(service, 7, CgroupRole::Workload).is_none());
        assert!(
            placement_target(&service.join("other/supervisor"), 7, CgroupRole::Workload,).is_none()
        );
    }

    #[test]
    fn workload_kill_target_requires_the_matching_supervisor_slot() {
        let service = Path::new("/run/cgroup/amber.service");
        assert_eq!(
            workload_from_current(&service.join("session-7/supervisor"), 7),
            Some(service.join("session-7/workload"))
        );
        assert!(workload_from_current(&service.join("session-7/supervisor"), 8).is_none());
        assert!(workload_from_current(&service.join("session-7/workload"), 7).is_none());
        assert!(workload_from_current(&service.join("_daemon"), 7).is_none());
    }

    #[test]
    fn fake_root_accounts_for_session_directories_without_claiming_kernel_support() {
        let temp = tempfile::tempdir().unwrap();
        let manager = CgroupManager::test_root(temp.path());
        assert!(!manager.is_enabled());

        manager.prepare_session(3).unwrap();
        assert!(temp.path().join("session-3/supervisor").is_dir());
        assert!(temp.path().join("session-3/workload").is_dir());
        assert!(!manager.kill_session(3).unwrap());

        manager.remove_session(3).unwrap();
        assert!(!temp.path().join("session-3").exists());
    }

    #[test]
    fn parse_memory_stat_by_key_is_order_independent_and_skips_malformed() {
        // Reordered fields, shared-page keys, a malformed line, a negative
        // value, and a 3-field line: only well-formed pairs survive, keyed
        // by name — never positionally, never zero-filled.
        let body = "\
swap 2048
file 1048576
anon 2097152
kernel 524288
malformed-line
pgfault notanumber
negative -5
three fields here
file_mapped 4096
";
        let parsed = parse_memory_stat_by_key(body);
        assert_eq!(parsed.get("anon"), Some(&2_097_152));
        assert_eq!(parsed.get("file"), Some(&1_048_576));
        assert_eq!(parsed.get("kernel"), Some(&524_288));
        assert_eq!(parsed.get("swap"), Some(&2_048));
        assert_eq!(parsed.get("file_mapped"), Some(&4_096));
        assert!(!parsed.contains_key("malformed-line"));
        assert!(!parsed.contains_key("pgfault"));
        assert!(!parsed.contains_key("negative"));
        assert!(!parsed.contains_key("three"));
        assert!(parse_memory_stat_by_key("").is_empty());
    }

    #[test]
    fn session_memory_sample_reads_parent_counters_and_absent_files_stay_absent() {
        let temp = tempfile::tempdir().unwrap();
        let manager = CgroupManager::test_root(temp.path());
        manager.prepare_session(3).unwrap();
        let parent = temp.path().join("session-3");
        fs::write(parent.join("memory.current"), "3145728\n").unwrap();
        fs::write(
            parent.join("memory.stat"),
            "anon 1048576\nfile 2097152\nkernel 524288\n",
        )
        .unwrap();

        let sample = manager.session_memory_sample(3).unwrap().unwrap();
        assert_eq!(sample.current_kib, Some(3072));
        assert_eq!(sample.stat.get("anon"), Some(&1_048_576));
        // `swap` was never written: absent, not zero.
        assert!(!sample.stat.contains_key("swap"));

        // No files at all: still a sample, with every field absent.
        manager.prepare_session(4).unwrap();
        let empty = manager.session_memory_sample(4).unwrap().unwrap();
        assert_eq!(empty.current_kib, None);
        assert!(empty.stat.is_empty());

        // Containment disabled entirely: no sample (caller falls back).
        let disabled = CgroupManager::disabled();
        assert_eq!(disabled.session_memory_sample(3).unwrap(), None);
    }

    #[test]
    fn removes_nested_session_cgroups_without_touching_other_slots() {
        let temp = tempfile::tempdir().unwrap();
        let manager = CgroupManager::test_root(temp.path());
        manager.prepare_session(3).unwrap();
        manager.prepare_session(4).unwrap();
        for child in ["workload/_daemon", "supervisor/nested/leaf", "extra/leaf"] {
            let path = temp.path().join("session-3").join(child);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("cgroup.procs"), "").unwrap();
        }

        manager.remove_session(3).unwrap();
        manager.remove_session(3).unwrap();
        assert!(!temp.path().join("session-3").exists());
        assert!(temp.path().join("session-4/workload").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn session_cleanup_does_not_follow_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let manager = CgroupManager::test_root(temp.path());
        manager.prepare_session(3).unwrap();
        fs::write(outside.path().join("keep"), "untouched").unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            temp.path().join("session-3/workload/link"),
        ).unwrap();

        assert!(manager.remove_session(3).is_err());
        assert_eq!(fs::read_to_string(outside.path().join("keep")).unwrap(), "untouched");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an isolated delegated systemd service"]
    fn real_nested_cgroup_cleanup() {
        assert_eq!(std::env::var("AMBER_TEST_CGROUP_ISOLATED").as_deref(), Ok("1"));
        let manager = CgroupManager::activate();
        assert!(manager.is_enabled());
        manager.prepare_session(1).unwrap();
        let paths = SessionPaths::new(manager.root.as_ref().unwrap(), 1).unwrap();
        fs::create_dir(paths.workload.join("_daemon")).unwrap();
        assert!(!read_populated(&paths.parent).unwrap());
        assert!(manager.kill_session(1).unwrap());
        manager.remove_session(1).unwrap();
        assert!(!paths.parent.exists());
    }

    #[test]
    fn memory_delegation_stays_active_when_cpu_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        fake_delegated_root(temp.path(), "memory pids");

        let manager =
            CgroupManager::activate_at(temp.path().to_path_buf(), temp.path().to_path_buf())
                .unwrap();

        assert!(
            manager.is_enabled(),
            "memory containment must remain active"
        );
        assert!(!manager.cpu_enabled(), "CPU weighting is optional");
        assert_eq!(
            fs::read_to_string(temp.path().join("cgroup.subtree_control")).unwrap(),
            "+memory",
        );
    }

    #[test]
    fn cpu_delegation_enables_weights_and_prioritizes_the_foreground_slot() {
        let temp = tempfile::tempdir().unwrap();
        fake_delegated_root(temp.path(), "cpu memory pids");

        let manager =
            CgroupManager::activate_at(temp.path().to_path_buf(), temp.path().to_path_buf())
                .unwrap();
        assert!(manager.is_enabled());
        assert!(manager.cpu_enabled());
        assert_eq!(
            fs::read_to_string(temp.path().join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory",
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("_daemon/cpu.weight")).unwrap(),
            "10000",
        );

        let weights = CgroupManager::test_root_with_cpu(temp.path());
        weights.prepare_session(1).unwrap();
        weights.prepare_session(2).unwrap();
        weights.reconcile_cpu_weights(2);

        assert_eq!(
            fs::read_to_string(temp.path().join("session-1/cpu.weight")).unwrap(),
            "100",
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("session-2/cpu.weight")).unwrap(),
            "1000",
        );
    }

    #[test]
    fn cpu_weight_reconcile_reports_directory_entry_errors() {
        let temp = tempfile::tempdir().unwrap();
        let session = temp.path().join("session-1");
        fs::create_dir(&session).unwrap();
        fs::write(session.join("cpu.weight"), "").unwrap();

        let error = reconcile_session_cpu_weights(
            [
                Ok((OsString::from("session-1"), session.clone())),
                Err(io::Error::other("broken read_dir entry")),
            ],
            1,
        )
        .expect("directory entry errors must be reported");

        assert_eq!(error.to_string(), "broken read_dir entry");
        assert_eq!(
            fs::read_to_string(session.join("cpu.weight")).unwrap(),
            "1000",
            "valid entries must still be reconciled before reporting the diagnostic",
        );
    }

    #[test]
    fn resolves_cgroup2_mount_without_assuming_sys_fs_cgroup() {
        let mountinfo = "31 22 0:27 / /run/cgroup rw,nosuid,nodev,noexec - cgroup2 cgroup rw\n";
        let unified = Path::new("/user.slice/amber.service");
        let mount = parse_cgroup2_mount(mountinfo, unified).unwrap();
        assert_eq!(
            resolve_cgroup_path(&mount, unified).unwrap(),
            PathBuf::from("/run/cgroup/user.slice/amber.service"),
        );
    }

    #[test]
    fn selects_the_cgroup2_mount_whose_root_contains_the_unified_path() {
        let mountinfo = concat!(
            "31 22 0:27 /other /wrong rw - cgroup2 cgroup rw\n",
            "32 22 0:28 /user.slice /right rw - cgroup2 cgroup rw\n",
        );
        let unified = Path::new("/user.slice/amber.service");
        let mount = parse_cgroup2_mount(mountinfo, unified).unwrap();
        assert_eq!(
            resolve_cgroup_path(&mount, unified).unwrap(),
            PathBuf::from("/right/amber.service"),
        );
    }

    #[test]
    fn resolves_mount_root_prefix_and_proc_escapes() {
        let mountinfo = "31 22 0:27 /user.slice /run/cgroup\\040v2 rw - cgroup2 cgroup rw\n";
        let unified = Path::new("/user.slice/amber.service");
        let mount = parse_cgroup2_mount(mountinfo, unified).unwrap();
        assert_eq!(
            resolve_cgroup_path(&mount, unified).unwrap(),
            PathBuf::from("/run/cgroup v2/amber.service"),
        );
        assert!(resolve_cgroup_path(&mount, Path::new("/other/amber.service")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn memory_high_writer_is_nonblocking() {
        use std::os::fd::AsRawFd;

        let file = tempfile::NamedTempFile::new().unwrap();
        let opened = open_control_nonblocking(file.path()).unwrap();
        let flags = unsafe { nix::libc::fcntl(opened.as_raw_fd(), nix::libc::F_GETFL) };
        assert_ne!(flags & nix::libc::O_NONBLOCK, 0);
    }

    #[test]
    fn reads_the_lowest_finite_ancestor_limit() {
        let temp = tempfile::tempdir().unwrap();
        let service = temp.path().join("parent/service");
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(temp.path().join("memory.high"), "max\n").unwrap();
        std::fs::write(temp.path().join("memory.max"), "8388608\n").unwrap();
        std::fs::write(temp.path().join("parent/memory.high"), "4194304\n").unwrap();
        std::fs::write(temp.path().join("parent/memory.max"), "max\n").unwrap();
        std::fs::write(service.join("memory.high"), "6291456\n").unwrap();
        std::fs::write(service.join("memory.max"), "max\n").unwrap();

        let manager = CgroupManager {
            root: Some(service),
            mount_point: Some(temp.path().to_path_buf()),
            cpu_enabled: false,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        };
        assert_eq!(manager.lowest_finite_limit_kb().unwrap(), Some(4096));
    }

    #[test]
    fn finite_limit_scan_stops_at_the_cgroup2_mount_point() {
        let temp = tempfile::tempdir().unwrap();
        let mount = temp.path().join("mount");
        let service = mount.join("parent/service");
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(temp.path().join("memory.max"), "1048576\n").unwrap();
        std::fs::write(mount.join("memory.max"), "8388608\n").unwrap();
        std::fs::write(mount.join("memory.high"), "max\n").unwrap();
        std::fs::write(mount.join("parent/memory.high"), "4194304\n").unwrap();
        std::fs::write(mount.join("parent/memory.max"), "max\n").unwrap();
        std::fs::write(service.join("memory.high"), "6291456\n").unwrap();
        std::fs::write(service.join("memory.max"), "max\n").unwrap();

        let manager = CgroupManager {
            root: Some(service),
            mount_point: Some(mount),
            cpu_enabled: false,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        };
        assert_eq!(manager.lowest_finite_limit_kb().unwrap(), Some(4096));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fallback_pid_traversal_honors_an_expired_deadline() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("cgroup.procs"), "2147483647\n").unwrap();
        assert!(!kill_all_pids(temp.path(), Instant::now()).unwrap());
    }

    #[test]
    fn disabled_manager_is_harmless_and_a_failed_prepare_leaves_nothing() {
        let disabled = CgroupManager::disabled();
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.aggregate_current_kb().unwrap(), None);
        assert_eq!(disabled.session_current_kb(1).unwrap(), None);
        assert!(!disabled.kill_workload(1).unwrap());
        assert!(!disabled.kill_session(1).unwrap());
        disabled.remove_session(1).unwrap();
        disabled.prepare_session(1).unwrap();

        let temp = tempfile::tempdir().unwrap();
        let enabled = CgroupManager {
            root: Some(temp.path().to_path_buf()),
            mount_point: Some(temp.path().to_path_buf()),
            cpu_enabled: false,
            cpu_weight_error_reported: std::sync::atomic::AtomicBool::new(false),
        };
        assert!(enabled.prepare_session(1).is_err());
        assert!(!temp.path().join("session-1").exists());
    }
}
