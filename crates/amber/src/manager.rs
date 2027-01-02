//! Session table + save/restore. Owns the live [`PtySession`]s and mediates
//! between them and the [`StateStore`]. This is the piece that replaces
//! tmux-resurrect (restore) and tmux-continuum (snapshot).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
#[cfg(windows)]
use std::sync::mpsc::SyncSender;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use amber_core::proto::{
    ClosedSessionInfo, ControlMsg, MemoryDetailsReport, PauseAction, RecoveryEvent, SearchResult,
    SessionInfo,
};
use amber_core::ring::HistoryStamp;
use amber_core::state::{
    ClaudeMeta, ClosedSession, Config, MemoryConfig, SessionComponentHealth, SessionKind,
    SessionMeta, StateStore,
};
use portable_pty::CommandBuilder;

use crate::cgroup::{CgroupManager, CgroupRole, LimitOutcome};
use crate::memory_guard::PaneRef;
use crate::memory_guardian::{
    BoundCandidate, Candidate, HostPressureCandidate, ShadowCandidate, RECENT_USE_MS,
};
use crate::pane_limit;
use crate::pty::{PtySession, SuspendOrigin};
use crate::watchers::Watchers;

const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;
const CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Friendly titles are persisted metadata, not terminal control sequences. Keep
/// them bounded in UTF-8 bytes and reject controls so every client can safely
/// render the value
/// in a header, picker, CLI row, or JSON response.
const MAX_TITLE_BYTES: usize = 120;
/// Process names that can own an Amber agent recording. Hook validation uses
/// the nearest one, not any arbitrary descendant, to keep nested Pi workers
/// from overwriting the parent pane's conversation.
pub(crate) const AGENT_PROCESS_NAMES: [&str; 6] = ["claude", "pi", "codex", "opencode", "hermes", "grok"];
/// A just-spawned supervisor can beat its SessionManager registration to the
/// first Pi hook. The hook client retries only this transient condition; other
/// validation failures are permanent and fail closed.
const PI_HOOK_NOT_REGISTERED: &str = "Pi hook session is not registered yet";

/// `current_exe()` returns a `<path> (deleted)`-suffixed string, forever, once
/// this process's own backing binary inode is unlinked (e.g. an in-place
/// `cp`/`mv` reinstall while the daemon stayed up) — the kernel bakes that
/// suffix into `/proc/self/exe`'s target text. That literal string doesn't
/// exist on the filesystem, so every subsequent claude/grok spawn using it
/// fails permanently for this process's lifetime, even after the reinstall
/// finishes and a valid binary sits at the original path again. If the exe
/// itself is gone but the plain path (suffix stripped) is a real file, use
/// that instead of the poisoned reading.
pub fn resolve_current_exe() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe.exists() {
        return Ok(exe);
    }
    Ok(repair_deleted_exe(&exe).unwrap_or(exe))
}

/// Resolve the console-capable Amber executable used for supervisors, hooks,
/// and internal CLI commands. Windows packages launch the long-lived daemon
/// through the adjacent windowless `amberd.exe`; that binary deliberately has
/// no CLI dispatcher and must never receive `run`, `hook`, or internal args.
pub fn resolve_command_exe() -> anyhow::Result<PathBuf> {
    let current = resolve_current_exe()?;
    let command = command_executable_for(&current);
    if command != current && !command.is_file() {
        anyhow::bail!(
            "windowless daemon {} has no adjacent console companion {}",
            current.display(),
            command.display()
        );
    }
    Ok(command)
}

fn command_executable_for(current: &Path) -> PathBuf {
    if current
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("amberd.exe"))
    {
        current.with_file_name("amber.exe")
    } else {
        current.to_path_buf()
    }
}

/// Render a hook command with a quoted executable whenever a shell could split
/// or reinterpret its path. This is common for Windows user-profile installs.
pub fn hook_command(executable: &Path) -> String {
    let executable = executable.to_string_lossy();
    let needs_quotes = cfg!(windows)
        || executable
            .chars()
            .any(|ch| ch.is_whitespace() || "&()[]{}^=;!'+,`~".contains(ch));
    if needs_quotes {
        format!("\"{}\" hook", executable.replace('"', "\\\""))
    } else {
        format!("{executable} hook")
    }
}

/// If `path` carries the kernel's `" (deleted)"` suffix and the underlying
/// path (suffix stripped) exists on disk, return it. Pure/testable half of
/// [`resolve_current_exe`].
fn repair_deleted_exe(path: &Path) -> Option<PathBuf> {
    let repaired = PathBuf::from(path.to_str()?.strip_suffix(" (deleted)")?);
    repaired.exists().then_some(repaired)
}

/// The user's login-shell PATH, captured ONCE per process (it doesn't change).
/// Computing it per-manager would spawn a login shell on every `new()`, which
/// under the parallel test run overloads fork/exec.
fn login_path() -> Option<&'static String> {
    static LOGIN_PATH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LOGIN_PATH.get_or_init(capture_login_path).as_ref()
}

/// Capture the user's login-shell PATH so spawned panes resolve tools (nvm/node,
/// ~/.local/bin, …) that the daemon's minimal systemd PATH lacks — otherwise a
/// pane's programs and claude's own hooks (which run `node`) fail.
#[cfg(unix)]
fn capture_login_path() -> Option<String> {
    login_path_from(&crate::platform::default_shell(), &[])
}

#[cfg(unix)]
fn login_path_from(shell: &std::ffi::OsStr, extra_env: &[(String, String)]) -> Option<String> {
    crate::platform::ask_shell(shell, "-lic", "printf '%s\\n' \"$PATH\"", extra_env)
}

#[cfg(not(unix))]
fn capture_login_path() -> Option<String> {
    // Windows has no login-shell PATH. Agent resolution uses PATHEXT-aware
    // lookup instead, and pane processes inherit the daemon's user PATH.
    None
}

/// What every pane's environment says about the terminal it is attached to.
///
/// `KITTY_WINDOW_ID` advertises Kitty graphics, which the app's terminal
/// draws: Codex (and most image-capable CLIs) choose an image protocol from
/// the environment alone, never by probing. `TERM_PROGRAM` names amber so
/// those programs do not also treat the pane as real Kitty for keyboard and
/// clipboard behaviour, and so a terminal identity inherited from wherever the
/// daemon was started never leaks into a pane. `TERM` stays an entry terminfo
/// actually has.
fn terminal_env(slot: u32) -> [(&'static str, String); 4] {
    [
        ("TERM", "xterm-256color".to_string()),
        ("COLORTERM", "truecolor".to_string()),
        ("TERM_PROGRAM", "amber".to_string()),
        ("KITTY_WINDOW_ID", slot.to_string()),
    ]
}

/// Graphical-session env for spawned panes, read FRESH from the systemd user
/// manager on every spawn (Linux only).
///
/// The daemon is boot-started, BEFORE the graphical session imports `DISPLAY`
/// into the user manager, so the daemon's own env has none — and a pane
/// inherits the daemon's env. Anything in a pane that talks to the display
/// server therefore fails; the one that bites is `claude`'s image paste, which
/// shells out to `xclip`/`wl-paste` (`Can't open display`, stderr swallowed by
/// its own `2>/dev/null`), so Ctrl-V silently pastes nothing. Same class as
/// `login_path()` above: the daemon's minimal systemd env is not the env a
/// pane needs.
///
/// Read per spawn and deliberately NOT cached: at boot restore the manager env
/// is still empty, and a cache would freeze that for the daemon's whole life.
/// This way a pane created after login gets the live values, and an X restart
/// self-heals for panes created after it. The one sharing exception is the
/// boot restore wave, which resolves once and hands the same snapshot to
/// every worker instead of forking this probe per pane (see `restore_wave`).
/// No systemd / non-zero exit / missing
/// key degrades to exactly today's behaviour (nothing is set — never an empty
/// `DISPLAY=`, which fails differently and worse than absent).
#[cfg(target_os = "linux")]
fn display_env() -> Vec<(String, String)> {
    const KEYS: [&str; 3] = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"];
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output();
    match out {
        Ok(out) if out.status.success() => pick_env(&String::from_utf8_lossy(&out.stdout), &KEYS),
        _ => Vec::new(),
    }
}

/// One fresh display-env resolution for a spawn. Linux reads the systemd
/// user manager (see [`display_env`]); every other platform has no
/// graphical-session import to do, so it resolves to nothing.
#[cfg(target_os = "linux")]
fn fresh_display_env() -> Vec<(String, String)> {
    display_env()
}

#[cfg(not(target_os = "linux"))]
fn fresh_display_env() -> Vec<(String, String)> {
    Vec::new()
}

/// Pull an allowlist of `KEY=VALUE` lines out of an environment block. systemd
/// quotes a value that needs it, so surrounding quotes are stripped; an empty
/// value is dropped rather than exported blank.
#[cfg(target_os = "linux")]
fn pick_env(block: &str, keys: &[&str]) -> Vec<(String, String)> {
    block
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, _)| keys.contains(k))
        .filter_map(|(k, v)| {
            let v = v.trim().trim_matches('"');
            (!v.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// A resolved branch plus the identity of the `HEAD` that produced it.
///
/// A positive result is revalidated by one `stat`: a checkout rewrites HEAD, so
/// a changed mtime/len re-reads it. A negative result (not a repository) has no
/// file to watch, so it is re-probed on a timer instead of being cached
/// forever — `git init` in a session's cwd must eventually show up.
struct BranchEntry {
    head: Option<PathBuf>,
    mtime: Option<std::time::SystemTime>,
    len: u64,
    branch: Option<String>,
    probed: std::time::Instant,
}

/// How long a "not a repository" answer is trusted before the parent-directory
/// walk is retried.
const BRANCH_NEGATIVE_TTL: Duration = Duration::from_secs(30);

/// Distinct-session identity and enrollment payload for the manager's
/// capture queue: `(name, incarnation)` anchors one pane incarnation.
type CaptureDistinctKey = (String, u64);
type CapturePayload = (String, Arc<PtySession>, u64);
type SessionCaptureQueue =
    crate::capture_queue::CaptureQueue<CaptureDistinctKey, CapturePayload, ()>;

pub struct SessionManager {
    store: StateStore,
    cfg: Config,
    root: PathBuf,
    sessions: Mutex<HashMap<String, Arc<PtySession>>>,
    #[cfg(windows)]
    supervisors: Mutex<HashMap<String, SyncSender<bool>>>,
    /// Stable slot of the terminal most recently focused or written to. Zero
    /// means no foreground session yet; slots make rename unable to drop this
    /// protection by changing only the session name.
    foreground_slot: AtomicU32,
    /// Serializes each O(session-count) CPU-weight pass. Foreground changes
    /// happen before taking this lock; the pass reads the latest slot only
    /// after acquiring it, so the last queued pass always repairs the whole
    /// tree to one coherent generation.
    cpu_reconciliation: Mutex<()>,
    /// Test-only observation point around the real cgroup reconciliation. It
    /// lets concurrency tests control interleaving without replacing the
    /// filesystem behavior under test.
    #[cfg(test)]
    cpu_reconcile_hook: Mutex<Option<CpuReconcileHook>>,
    /// The guardian's LIVE aggregate budget in KiB (0 = none). An
    /// `Arc<AtomicU64>` so `SetMemoryBudget` can move it while the guardian
    /// thread reads it every tick — a budget change takes effect without a
    /// daemon restart. Seeded from config at startup by `run_daemon`.
    budget_kb: Arc<AtomicU64>,
    /// Effective metadata that could not yet be persisted because a retained
    /// rename journal still validates the pre-repair bytes. The weak identity
    /// prevents a later session reusing the same name from inheriting it.
    deferred_meta: Mutex<HashMap<String, LiveMetaOverride>>,
    /// Per-cwd git branch, revalidated by one `stat` of the governing HEAD.
    /// `session_infos()` runs on every control gesture and on the web poll's
    /// 1 s tick, so resolving a branch from scratch each time would put a
    /// parent-directory walk plus a read on that path for every session.
    branch_cache: Mutex<HashMap<PathBuf, BranchEntry>>,
    /// The daemon socket path, passed to each claude session's `amber run`
    /// supervisor (via `AMBER_SOCK`) so it can report its supervision phase
    /// back (`ReportRunState`). `None` in tests / hand-started managers — the
    /// supervisor then reconstructs the default socket from its state root.
    socket: Option<PathBuf>,
    /// Watcher registry, so each spawned session can broadcast rate-limited
    /// output `Activity` to watchers. `None` in tests / hand-started managers —
    /// no activity notifications are wired then (harmless; the app is absent).
    watchers: Option<Arc<Watchers>>,
    /// Per-shell-session count of CONSECUTIVE periodic snapshots that saw no
    /// hand-started claude, for the `resume_as_claude` downgrade hysteresis. A
    /// single transient miss (Claude Code briefly rotating its process) must not
    /// drop a live claude pane back to a bare shell on the next restart; only a
    /// sustained absence downgrades. See `decide_resume`.
    claude_absent: Mutex<HashMap<String, u32>>,
    /// Same hysteresis for hand-started `muse` (`resume_as_muse`). A separate
    /// counter, not a shared one: the two flags track different processes and
    /// a shared streak would let one's absence consume the other's presence.
    muse_absent: Mutex<HashMap<String, u32>>,
    /// Independent absence streak for hand-started Codex recovery.
    codex_absent: Mutex<HashMap<String, u32>>,
    /// The same for hand-started OpenCode.
    opencode_absent: Mutex<HashMap<String, u32>>,
    /// Per-session stamp (ring epoch + byte counter) of the last scrollback
    /// we successfully persisted. Keyed by incarnation, not just byte count:
    /// a recreated session reusing a name with the same byte count must NOT
    /// inherit the old session's stamp. Cleared on every lifecycle
    /// transition that changes which ring a name refers to (create, reap,
    /// remove, rename, rollback) so a name never carries a dead ring's
    /// stamp. Measured before stamping existed: 18 full rings meant 36 MiB
    /// cloned AND 36 MiB written every 10 s, almost all identical bytes.
    persisted_scrollback: Mutex<HashMap<String, HistoryStamp>>,
    /// Per-session unix time of the last SUCCESSFUL persist (full or
    /// per-session snapshot). Written out to `snapshot-health.json` so a
    /// stale on-disk record is visible instead of assumed fresh.
    last_snapshot: Mutex<HashMap<String, u64>>,
    /// Per-session per-component clocks + outstanding error, advanced by
    /// each component independently as it succeeds (see
    /// `SessionComponentHealth`). Published into `snapshot-health.json`.
    component_snapshot: Mutex<HashMap<String, SessionComponentHealth>>,
    /// Sessions that failed in the most recent full snapshot pass.
    last_pass_failed: Mutex<Vec<String>>,
    /// Per-session persist failures since daemon start (see `SnapshotHealth`).
    snapshot_failures: Mutex<u64>,
    /// Snapshot-health file write failures since daemon start. The health
    /// file is advisory and cannot attest to its own failed update, so the
    /// count lives here and is carried into every later successful write.
    health_write_failures: Mutex<u64>,
    cgroups: CgroupManager,
    pane_limits: Mutex<PaneLimits>,
    #[cfg(test)]
    test_shell: Option<OsString>,
    /// When set, an agent create spawns `test_shell` instead of `amber run`.
    /// The probe reads `claude/$AMBER_SESSION.json` at process start, which is
    /// the only way a test can prove the resume file existed before spawn.
    /// Ordinary `test_shell` creates stay shells; this flag is what retargets
    /// agents, and it is per manager so parallel tests do not share an env var.
    #[cfg(test)]
    reopen_probe: bool,
    /// Leader-coalesced queue for event-driven captures (see
    /// `crate::capture_queue`): `snapshot_session` enrollments anchor the
    /// current incarnation here and one leader executes a bounded batch
    /// under `maintenance` — one process scan, one persist per distinct
    /// pane, one health publish — instead of one full capture per hook.
    capture_queue: SessionCaptureQueue,
    /// Serialises snapshot against the operations that MOVE a session's stored
    /// artifacts (remove/rename). The snapshot deliberately writes to disk with
    /// `sessions` released — holding it there is what froze typing — so without
    /// this a snapshot could write `scrollback/<name>.bin` for a session that
    /// was removed or renamed a moment earlier, resurrecting a file nothing
    /// will ever clean up. Taken OUTERMOST (before `sessions`), and never on
    /// the `write()`/`resize()` path, so keystrokes still never wait on a
    /// snapshot.
    maintenance: Mutex<()>,
}

struct LiveMetaOverride {
    session: Weak<PtySession>,
    meta: SessionMeta,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumeCause {
    Manual,
    Focus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutomaticSuspendRecency {
    /// The existing aggregate-memory guardian protects recent output too.
    Memory,
    /// Host PSI policy protects only direct focus and terminal input.
    Host,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CpuReconcilePoint {
    Start,
    Finish,
}

#[cfg(test)]
type CpuReconcileHook = Arc<dyn Fn(CpuReconcilePoint, u32) + Send + Sync>;

/// Consecutive absent periodic snapshots before `resume_as_claude` downgrades
/// true→false. At the default ~10 s snapshot cadence this is ~20 s of a shell
/// with no claude before it stops being restored as claude.
const CLAUDE_ABSENT_THRESHOLD: u32 = 2;


/// The memory-budget truth as one struct — the body of `BudgetApplied` and
/// what `amber ctl budget` prints. All KiB fields are 0/None when the
/// corresponding limit does not exist.
pub struct BudgetStatus {
    /// Configured budget in MiB; `None` = auto (half of physical, capped).
    pub configured_mb: Option<u64>,
    /// What the guardian actually uses right now.
    pub effective_budget_kb: Option<u64>,
    /// The live lowest finite ancestor cap on the daemon's cgroup.
    pub cgroup_limit_kb: Option<u64>,
    /// Default hard limit per pane, 0 when limits are off. The name is the
    /// wire field's, from when this was a soft ceiling.
    pub session_high_kb: u64,
    /// Total physical RAM, when the platform reports it.
    pub physical_kb: Option<u64>,
    /// Whether automatic parking acts on pressure at all.
    pub enabled: bool,
}

/// Hard memory limits: the settings they follow and what is in force.
struct PaneLimits {
    config: MemoryConfig,
    /// The config file those settings came from, to notice edits.
    config_stamp: Option<(SystemTime, u64)>,
    /// By slot. Missing or 0 means the pane runs without a limit.
    in_force_kb: HashMap<u32, u64>,
    /// Slots that use more than their new limit and keep the old one for now.
    waiting: HashSet<u32>,
    /// One journal entry per daemon run is enough: when a write is refused
    /// for one pane it is refused for all of them.
    failure_reported: bool,
}

/// Decide a shell session's `resume_as_claude` on a PERIODIC snapshot, with
/// downgrade hysteresis. Upgrades immediately when claude is detected; downgrades
/// true→false only after `threshold` CONSECUTIVE absences, so one transient miss
/// (Claude Code briefly between processes) can't drop a live pane. Returns
/// (new_flag, new_absent_streak). Pure.
fn decide_resume(current: bool, detected: bool, streak: u32, threshold: u32) -> (bool, u32) {
    if detected {
        (true, 0)
    } else if !current {
        (false, 0)
    } else {
        let next = streak + 1;
        if next >= threshold {
            (false, 0)
        } else {
            (true, next)
        }
    }
}

/// Update one `resume_as_*` flag from the pane's nearest live agent. A
/// DIFFERENT primary agent is a real switch (the user quit one agent and
/// started another), so the old flag clears immediately — hysteresis only
/// covers a transient absence, never a replacement. Pure apart from the
/// streak map.
fn update_resume_flag(
    streaks: &Mutex<HashMap<String, u32>>,
    name: &str,
    current: bool,
    primary: Option<&str>,
    agent: &str,
) -> bool {
    if let Some(found) = primary {
        if found != agent {
            streaks.lock().unwrap().remove(name);
            return false;
        }
    }
    let detected = primary == Some(agent);
    let mut streaks = streaks.lock().unwrap();
    let streak = streaks.get(name).copied().unwrap_or(0);
    let (flag, next) = decide_resume(current, detected, streak, CLAUDE_ABSENT_THRESHOLD);
    if next == 0 {
        streaks.remove(name);
    } else {
        streaks.insert(name.to_string(), next);
    }
    flag
}

/// The lowest-free session slot: the smallest integer `>= 1` not in `used`
/// (spec §3.2). Pure. Numbers stay small and a freed one may be reused by a
/// LATER create — deliberately not a forever-unique id, which would grow
/// without bound for a long-lived daemon.
fn alloc_slot(used: &BTreeSet<u32>) -> u32 {
    (1..)
        .find(|n| !used.contains(n))
        .expect("session slots exhausted")
}

/// Outcome of one required part of a per-session persist. `Saved` =
/// written durably this pass; `Unchanged` = already durable, verified
/// no-op; `NotApplicable` = this pane kind/state has no such part (never a
/// failure); `Failed` = the part could not be read or written durably.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ComponentOutcome {
    Saved,
    Unchanged,
    NotApplicable,
    Failed(String),
}

/// The full result of persisting one session: every independent component
/// is attempted even when another fails, so a pane whose history write
/// failed still gets its cwd saved (and vice versa). The pane counts as
/// successfully captured only when NO component failed — a partial capture
/// must never read as `SnapshotOk` to a hook waiter, and must block
/// automatic suspension just like a total failure.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PersistOutcome {
    metadata: ComponentOutcome,
    recording: ComponentOutcome,
    history: ComponentOutcome,
}

impl PersistOutcome {
    fn is_success(&self) -> bool {
        self.error().is_none()
    }

    /// Combined message of every failed component, or `None` when the
    /// capture fully succeeded.
    fn error(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        for (label, outcome) in [
            ("metadata", &self.metadata),
            ("recording", &self.recording),
            ("history", &self.history),
        ] {
            if let ComponentOutcome::Failed(message) = outcome {
                parts.push(format!("{label}: {message}"));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }
}

fn require_cgroup_aggregate(current_kb: Option<u64>) -> anyhow::Result<u64> {
    current_kb.ok_or_else(|| {
        anyhow::anyhow!("cgroup containment is enabled but aggregate memory.current is unavailable")
    })
}

/// Validate the process evidence carried by a Pi hook. The hook's pid and
/// start-time are untrusted claims; the daemon checks both against a fresh
/// process table and requires that the named process is the nearest supported
/// agent below the session's pty child.
fn validate_pi_hook_process(
    table: &[crate::procinfo::ProcEntry],
    root_pid: u32,
    hook_pid: u32,
    hook_start_time: u64,
    cwd: &Path,
) -> anyhow::Result<()> {
    if hook_start_time == 0 {
        anyhow::bail!("Pi hook has no process start identity");
    }
    let root = table.iter().find(|entry| entry.pid == root_pid)
        .ok_or_else(|| anyhow::anyhow!("Pi hook pty child is no longer present"))?;
    if root.comm != "pi" && AGENT_PROCESS_NAMES.contains(&root.comm.as_str()) {
        anyhow::bail!("Pi hook belongs to another primary agent");
    }
    let Some((nearest_pid, nearest_name)) =
        table.iter().find(|entry| entry.pid == root_pid && entry.comm == "pi")
            .map(|entry| (entry.pid, entry.comm.clone()))
            .or_else(|| crate::procinfo::nearest_named_descendant(table, root_pid, &AGENT_PROCESS_NAMES))
    else {
        anyhow::bail!("Pi hook has no supported agent ancestor");
    };
    if nearest_pid != hook_pid || nearest_name != "pi" {
        anyhow::bail!("Pi hook is not from the primary Pi process");
    }
    let Some(entry) = table.iter().find(|entry| entry.pid == hook_pid) else {
        anyhow::bail!("Pi hook process is no longer present");
    };
    if entry.comm != "pi" {
        anyhow::bail!("Pi hook process identity is not Pi");
    }
    let actual_start_time = crate::procinfo::process_start_time(hook_pid)
        .ok_or_else(|| anyhow::anyhow!("Pi hook process start identity is unavailable"))?;
    if actual_start_time != hook_start_time {
        anyhow::bail!("Pi hook process identity is stale");
    }
    let actual_cwd = crate::procinfo::cwd_of(hook_pid)
        .ok_or_else(|| anyhow::anyhow!("Pi hook process cwd is unavailable"))?;
    if actual_cwd != cwd {
        anyhow::bail!("Pi hook cwd does not match the live Pi process");
    }
    Ok(())
}

impl SessionManager {
    /// Open a manager rooted at `root`, loading config (defaults if absent).
    pub fn new(root: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let root = root.into();
        let cfg = StateStore::new(&root).load_config()?;
        Self::new_with_cgroups(root, cfg, CgroupManager::disabled())
    }

    pub fn new_with_cgroups(
        root: impl Into<PathBuf>,
        cfg: Config,
        cgroups: CgroupManager,
    ) -> anyhow::Result<Self> {
        let root = root.into();
        let pane_limits = Mutex::new(PaneLimits {
            config: cfg.memory.clone(),
            config_stamp: StateStore::new(&root).config_stamp(),
            in_force_kb: HashMap::new(),
            waiting: HashSet::new(),
            failure_reported: false,
        });
        Ok(SessionManager {
            store: StateStore::new(&root),
            cfg,
            root,
            sessions: Mutex::new(HashMap::new()),
            #[cfg(windows)]
            supervisors: Mutex::new(HashMap::new()),
            foreground_slot: AtomicU32::new(0),
            cpu_reconciliation: Mutex::new(()),
            #[cfg(test)]
            cpu_reconcile_hook: Mutex::new(None),
            budget_kb: Arc::new(AtomicU64::new(0)),
            deferred_meta: Mutex::new(HashMap::new()),
            branch_cache: Mutex::new(HashMap::new()),
            socket: None,
            watchers: None,
            claude_absent: Mutex::new(HashMap::new()),
            muse_absent: Mutex::new(HashMap::new()),
            codex_absent: Mutex::new(HashMap::new()),
            opencode_absent: Mutex::new(HashMap::new()),
            persisted_scrollback: Mutex::new(HashMap::new()),
            last_snapshot: Mutex::new(HashMap::new()),
            component_snapshot: Mutex::new(HashMap::new()),
            last_pass_failed: Mutex::new(Vec::new()),
            snapshot_failures: Mutex::new(0),
            health_write_failures: Mutex::new(0),
            cgroups,
            pane_limits,
            #[cfg(test)]
            test_shell: None,
            #[cfg(test)]
            reopen_probe: false,
            capture_queue: crate::capture_queue::CaptureQueue::new(),
            maintenance: Mutex::new(()),
        })
    }

    /// Wire the watcher registry so spawned sessions emit rate-limited output
    /// `Activity` to watchers. Builder-style so existing callers/tests that
    /// don't care keep using `new`.
    pub fn with_watchers(mut self, watchers: Arc<Watchers>) -> Self {
        self.watchers = Some(watchers);
        self
    }

    /// Record the daemon socket path so claude supervisors learn where to send
    /// their `ReportRunState` updates (`AMBER_SOCK`). Builder-style so existing
    /// callers/tests that don't care keep using `new`.
    pub fn with_socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.socket = Some(socket.into());
        self
    }

    #[cfg(test)]
    fn with_test_shell(mut self, shell: impl Into<OsString>) -> Self {
        self.test_shell = Some(shell.into());
        self
    }

    #[cfg(test)]
    fn with_reopen_probe(mut self, shell: impl Into<OsString>) -> Self {
        self.test_shell = Some(shell.into());
        self.reopen_probe = true;
        self
    }

    /// The state directory this manager (and its spawned supervisors) is
    /// rooted at.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Configured snapshot cadence in seconds (daemon's periodic-flush timer).
    pub fn snapshot_interval_secs(&self) -> u64 {
        self.cfg.snapshot_interval_secs
    }

    /// Session names become persisted filenames, so use the portable platform
    /// grammar even when this daemon happens to run on Unix.
    fn validate_name(name: &str) -> anyhow::Result<()> {
        crate::platform::validate_session_name(name)
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Best-effort lifecycle journal append. Once an authoritative session
    /// mutation has succeeded, a diagnostic-file failure must never turn that
    /// success into an API failure or trigger a destructive rollback.
    pub fn record_recovery_event(
        &self,
        level: &str,
        event: &str,
        session: Option<&str>,
        detail: impl Into<String>,
        code: Option<i32>,
    ) {
        let record = RecoveryEvent {
            at: Self::now(),
            sequence: 0,
            level: level.to_string(),
            event: event.to_string(),
            session: session.map(str::to_string),
            detail: detail.into(),
            code,
        };
        if let Err(error) = self.store.append_recovery_event(record) {
            eprintln!("amber daemon: could not append recovery event: {error}");
        }
    }

    pub fn recovery_events(&self, limit: u16) -> anyhow::Result<Vec<RecoveryEvent>> {
        self.store.list_recovery_events(limit)
    }

    pub fn clear_recovery_events(&self) -> anyhow::Result<()> {
        self.store.clear_recovery_events()
    }

    /// Resolve a session cwd to a STABLE absolute directory. A relative cwd
    /// (e.g. `.`) would resolve against whatever dir the daemon happened to be
    /// launched from — which differs between a hand-started daemon and the
    /// systemd unit — so `claude --resume <id>` (conversations are scoped by
    /// project cwd) breaks after a reboot. Relative or missing dirs fall back
    /// to `$HOME` (also the constitution's "dir no longer exists" rule).
    fn resolve_cwd(cwd: &Path) -> PathBuf {
        if cwd.is_absolute() && cwd.is_dir() {
            cwd.to_path_buf()
        } else {
            #[cfg(unix)]
            {
                std::env::var("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| PathBuf::from("/"))
            }
            #[cfg(not(unix))]
            {
                std::env::var_os("USERPROFILE")
                    .map(PathBuf::from)
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."))
            }
        }
    }

    /// The command a session of `kind` runs. `Shell` spawns the user's shell
    /// directly; `Claude` spawns this same binary as `amber run <name>`,
    /// which supervises the real `claude --resume/--continue` process (and
    /// falls back to a shell) inside the pty (spec §6.2).
    fn command_for(
        &self,
        kind: SessionKind,
        name: &str,
        cwd: &Path,
        slot: u32,
        start_suspended: bool,
    ) -> anyhow::Result<CommandBuilder> {
        let (program, args, role): (OsString, Vec<OsString>, CgroupRole) = match kind {
            SessionKind::Shell => {
                #[cfg(test)]
                let shell = self.test_shell.clone().unwrap_or_else(|| {
                    crate::platform::default_shell()
                });
                #[cfg(not(test))]
                let shell = crate::platform::default_shell();
                (shell, Vec::new(), CgroupRole::Workload)
            }
            // All agents run the SAME `amber run <name>` supervisor; it reads
            // the kind from argv to decide which binary to launch and how.
            SessionKind::Claude
            | SessionKind::Grok
            | SessionKind::Codex
            | SessionKind::OpenCode
            | SessionKind::Hermes
            | SessionKind::Pi
            | SessionKind::Muse => {
                #[cfg(test)]
                if self.reopen_probe {
                    let shell = self.test_shell.clone().unwrap_or_else(|| {
                        OsString::from("/no/such/amber-reopen-probe")
                    });
                    (shell, Vec::new(), CgroupRole::Workload)
                } else {
                    Self::agent_launch(kind, name, slot)?
                }
                #[cfg(not(test))]
                {
                    Self::agent_launch(kind, name, slot)?
                }
            }
        };
        let mut cmd = if self.cgroups.is_enabled() {
            let mut wrapped = CommandBuilder::new(resolve_current_exe()?);
            wrapped.arg("__cgroup-exec");
            wrapped.arg("--slot");
            wrapped.arg(slot.to_string());
            wrapped.arg("--role");
            wrapped.arg(match role {
                CgroupRole::Supervisor => "supervisor",
                CgroupRole::Workload => "workload",
            });
            wrapped.arg("--");
            wrapped.arg(&program);
            wrapped.args(&args);
            wrapped
        } else {
            let mut direct = CommandBuilder::new(&program);
            direct.args(args);
            direct
        };
        #[cfg(unix)]
        if kind == SessionKind::Shell {
            crate::codex::configure_shell(&mut cmd, &self.root, Path::new(&program))?;
        }
        cmd.cwd(cwd);
        cmd.env("AMBER_STATE_DIR", self.root.to_string_lossy().to_string());
        if start_suspended {
            cmd.env("AMBER_START_SUSPENDED", "1");
        }
        match kind {
            SessionKind::Shell => {
                // A hand-started agent inherits the session identity for hooks.
                cmd.env("AMBER_SESSION", name);
            }
            SessionKind::Claude
            | SessionKind::Grok
            | SessionKind::Codex
            | SessionKind::OpenCode
            | SessionKind::Hermes
            | SessionKind::Pi
            | SessionKind::Muse => {
                if let Some(sock) = &self.socket {
                    cmd.env("AMBER_SOCK", sock.to_string_lossy().to_string());
                }
                // The reopen probe is a shell script standing in for the
                // agent. It has to see the session name to read the resume
                // file that was written before this process existed.
                #[cfg(test)]
                if self.reopen_probe {
                    cmd.env("AMBER_SESSION", name);
                }
            }
        }
        Ok(cmd)
    }

    /// Argv for a supervised agent. The kind is passed EXPLICITLY, not looked
    /// up from the store: `create` spawns the pty before it persists the
    /// metadata, so a supervisor that read the store would race it and fall
    /// back to the wrong agent. The resume id is the exception: it is written
    /// to `claude/<name>.json` before spawn because the supervisor reads that
    /// file, not argv, for the id.
    fn agent_launch(
        kind: SessionKind,
        name: &str,
        slot: u32,
    ) -> anyhow::Result<(OsString, Vec<OsString>, CgroupRole)> {
        let exe = resolve_command_exe()?;
        let args = vec![
            "run".into(),
            name.into(),
            "--kind".into(),
            kind.as_str().into(),
            "--slot".into(),
            slot.to_string().into(),
        ];
        Ok((exe.into_os_string(), args, CgroupRole::Supervisor))
    }

    fn spawn(
        &self,
        kind: SessionKind,
        name: &str,
        cwd: &Path,
        slot: u32,
        start_suspended: bool,
    ) -> anyhow::Result<Arc<PtySession>> {
        // Ordinary creates (and single-session respawns) resolve the
        // graphical session fresh, so a login or X restart since boot is
        // picked up by the next pane. The boot restore wave is the one
        // exception: it resolves once and shares the snapshot across
        // every worker (see `restore_wave`).
        let display = fresh_display_env();
        self.spawn_with_display_env(kind, name, cwd, slot, start_suspended, &display)
    }

    /// Spawn with a caller-supplied graphical-session env snapshot
    /// instead of resolving one inside the spawn.
    fn spawn_with_display_env(
        &self,
        kind: SessionKind,
        name: &str,
        cwd: &Path,
        slot: u32,
        start_suspended: bool,
        display: &[(String, String)],
    ) -> anyhow::Result<Arc<PtySession>> {
        let cwd = Self::resolve_cwd(cwd);
        let mut cmd = self.command_for(kind, name, &cwd, slot, start_suspended)?;
        // The daemon may run under systemd, which has no TERM — without a
        // color-capable terminal, claude (and any colored program) renders
        // monochrome. Force one on the pty regardless of the daemon's own env.
        for (k, v) in terminal_env(slot) {
            cmd.env(k, v);
        }
        // Give panes the user's login PATH so their tools + claude's hooks
        // (node) resolve, not just the daemon's minimal systemd PATH.
        if let Some(path) = login_path() {
            cmd.env("PATH", path);
        }
        // Give panes the graphical session's display vars — a pane's clipboard
        // tools (claude's image paste: `xclip`/`wl-paste`) are unreachable
        // without them. See `display_env`. The snapshot is the caller's:
        // fresh per ordinary spawn, shared across one restore wave.
        for (k, v) in display {
            cmd.env(k, v);
        }
        let sess = Arc::new(PtySession::spawn(
            cmd,
            DEFAULT_ROWS,
            DEFAULT_COLS,
            self.cfg.scrollback_bytes,
        )?);
        // Rate-limited output-activity notification (background-activity dots).
        // The hook only fires on the pty batcher's ~2/sec gate and rides the
        // non-blocking watcher broadcast, so it never stalls the fan-out.
        if let Some(watchers) = &self.watchers {
            let watchers = Arc::clone(watchers);
            let name = name.to_string();
            sess.set_activity_hook(Box::new(move || {
                watchers.broadcast(&ControlMsg::Activity { name: name.clone() });
            }));
        }
        Ok(sess)
    }

    /// Validate and normalize a user-facing title. Unicode White_Space at the
    /// edges is trimmed (U+FEFF is deliberately preserved), whitespace-only
    /// values clear the title; control characters are rejected rather than
    /// allowing a title to forge terminal/CLI output. The size limit is shared
    /// with app-local title parsing: 120 UTF-8 bytes.
    pub fn validate_title(title: Option<&str>) -> anyhow::Result<Option<String>> {
        let Some(title) = title else { return Ok(None) };
        let title = title.trim_matches(char::is_whitespace);
        if title.is_empty() { return Ok(None) }
        if title.len() > MAX_TITLE_BYTES {
            anyhow::bail!("title exceeds {MAX_TITLE_BYTES} UTF-8 bytes");
        }
        if title.chars().any(char::is_control) {
            anyhow::bail!("title contains a control character");
        }
        Ok(Some(title.to_string()))
    }

    /// Project persisted title data defensively even when a hand-edited legacy
    /// record bypassed the mutation path. Restore repairs these records, while
    /// this projection keeps a failed repair from leaking controls to clients.
    fn safe_title(meta: &SessionMeta) -> Option<String> {
        Self::validate_title(meta.title.as_deref()).ok().flatten()
    }

    /// Create a new session, persist its metadata, and track it live.
    pub fn create(
        &self,
        name: &str,
        cwd: impl Into<PathBuf>,
        kind: SessionKind,
    ) -> anyhow::Result<Arc<PtySession>> {
        self.create_with_title(name, cwd, kind, None)
    }

    /// Create a session with optional friendly display metadata. The title is
    /// persisted in the same authoritative session record as the name/cwd/kind,
    /// while remaining independent from the name used for workspace grouping.
    pub fn create_with_title(
        &self,
        name: &str,
        cwd: impl Into<PathBuf>,
        kind: SessionKind,
        title: Option<&str>,
    ) -> anyhow::Result<Arc<PtySession>> {
        Self::validate_name(name)?;
        let title = Self::validate_title(title)?;
        // Store an absolute, stable cwd (not a relative `.`) so claude resume
        // works across daemon restarts / reboots regardless of launch context.
        let cwd = Self::resolve_cwd(&cwd.into());
        let _maint = self.maintenance.lock().unwrap();
        self.create_with_title_locked(name, &cwd, kind, title, None)
    }

    /// `maintenance` is already held. `resume`, when present, is written
    /// before spawn and removed again if spawn or the session record fails.
    /// Callers must not call the public `create_with_title` while holding
    /// `maintenance`: that mutex is not reentrant.
    fn create_with_title_locked(
        &self,
        name: &str,
        cwd: &Path,
        kind: SessionKind,
        title: Option<String>,
        resume: Option<ClaudeMeta>,
    ) -> anyhow::Result<Arc<PtySession>> {
        self.finish_pending_rename()?;
        if self.sessions.lock().unwrap().contains_key(name) {
            anyhow::bail!("session {name} already exists");
        }
        let stored = self.store.list_sessions()?;
        if stored.iter().any(|meta| meta.name == name) {
            anyhow::bail!("session {name} already exists");
        }
        if self.sessions.lock().unwrap().contains_key(name) {
            anyhow::bail!("session {name} already exists");
        }
        let seeded = if let Some(mut seed) = resume {
            seed.cwd = cwd.to_path_buf();
            self.store.write_claude(name, &seed)?;
            true
        } else {
            false
        };
        let slot = alloc_slot(&Self::used_slots(&stored));
        if let Err(error) = self.cgroups.prepare_session(slot) {
            if seeded {
                let _ = self.store.remove_claude(name);
            }
            return Err(error.into());
        }
        self.apply_pane_limit(slot, None);
        let sess = match self.spawn(kind, name, cwd, slot, false) {
            Ok(sess) => sess,
            Err(error) => {
                if seeded {
                    let _ = self.store.remove_claude(name);
                }
                if let Err(cleanup) = self.stop_session(slot, None) {
                    eprintln!("amber daemon: failed-create cleanup for slot {slot}: {cleanup}");
                }
                return Err(error);
            }
        };
        let meta = SessionMeta {
            name: name.to_string(),
            cwd: cwd.to_path_buf(),
            kind,
            updated: Self::now(),
            title,
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot,
            protected: false,
            memory_limit_mb: None,
        };
        if let Err(error) = self.store.write_session(&meta) {
            if seeded {
                let _ = self.store.remove_claude(name);
            }
            if let Err(cleanup) = self.stop_session(slot, Some(&sess)) {
                eprintln!("amber daemon: failed-create cleanup for slot {slot}: {cleanup}");
            }
            return Err(error);
        }
        // A fresh incarnation under a reused name starts with NO saved
        // stamp: nothing on disk describes this ring yet, whatever a
        // previous session with this name once persisted.
        self.clear_persist_state(name);
        self.sessions
            .lock()
            .unwrap()
            .insert(name.to_string(), Arc::clone(&sess));
        self.reconcile_cpu_weights();
        Ok(sess)
    }

    /// Slots held by every session in the live table — **including one whose
    /// child has exited but has not been reaped yet**. `ls`/`attach` have no
    /// alive filter, so a dead-but-listed session is still addressable by its
    /// number; handing that number to a new session would make `attach <n>`
    /// ambiguous, which is the exact bug slots exist to remove. A slot frees
    /// only when the session leaves the table (kill/reap).
    fn used_slots(metas: &[SessionMeta]) -> BTreeSet<u32> {
        metas
            .iter()
            .filter(|meta| meta.slot >= 1)
            .map(|meta| meta.slot)
            .collect()
    }

    /// Retry rename garbage collection before any metadata mutation. Restore
    /// may proceed once recovery has selected one authoritative metadata name,
    /// but mutation must wait until the journal releases both names.
    fn finish_pending_rename(&self) -> anyhow::Result<()> {
        if !self.store.recover_pending_rename()? {
            anyhow::bail!("pending session rename cleanup is incomplete");
        }
        let pending = {
            let sessions = self.sessions.lock().unwrap();
            let mut deferred = self.deferred_meta.lock().unwrap();
            deferred.retain(|name, entry| {
                sessions
                    .get(name)
                    .is_some_and(|session| Weak::ptr_eq(&entry.session, &Arc::downgrade(session)))
            });
            deferred
                .values()
                .map(|entry| entry.meta.clone())
                .collect::<Vec<_>>()
        };
        for meta in &pending {
            self.store.write_session(meta)?;
        }
        self.deferred_meta.lock().unwrap().clear();
        Ok(())
    }

    fn deferred_meta_for(&self, name: &str, session: &Arc<PtySession>) -> Option<SessionMeta> {
        let mut deferred = self.deferred_meta.lock().unwrap();
        let entry = deferred.get(name)?;
        if Weak::ptr_eq(&entry.session, &Arc::downgrade(session)) {
            return Some(entry.meta.clone());
        }
        deferred.remove(name);
        None
    }

    fn effective_meta_for(
        &self,
        name: &str,
        session: &Arc<PtySession>,
    ) -> anyhow::Result<Option<SessionMeta>> {
        if let Some(meta) = self.deferred_meta_for(name, session) {
            return Ok(Some(meta));
        }
        self.store.read_session(name)
    }

    fn stop_session(&self, slot: u32, session: Option<&Arc<PtySession>>) -> anyhow::Result<()> {
        let _transition = session.map(|session| session.lock_suspend_transition());
        self.stop_session_locked(slot, session)
    }

    fn stop_session_locked(
        &self,
        slot: u32,
        session: Option<&Arc<PtySession>>,
    ) -> anyhow::Result<()> {
        let mut empty = self.cgroups.kill_session(slot).unwrap_or(false);
        if let Some(session) = session {
            if session.is_alive() {
                if let Err(error) = session.kill() {
                    if !Self::ignorable_child_kill_error(&error) {
                        return Err(error);
                    }
                }
            }
            if !session.wait_for_exit(CHILD_EXIT_TIMEOUT) {
                anyhow::bail!("session child {slot} did not exit after termination");
            }
        }
        if !empty {
            empty = self.cgroups.kill_session(slot).unwrap_or(false);
        }
        if self.cgroups.is_enabled() && !empty {
            anyhow::bail!("session cgroup {slot} remained populated");
        }
        self.cgroups.remove_session(slot)?;
        Ok(())
    }

    fn ignorable_child_kill_error(error: &anyhow::Error) -> bool {
        #[cfg(unix)]
        {
            error.chain().any(|cause| {
                let Some(error) = cause.downcast_ref::<std::io::Error>() else {
                    return false;
                };
                error.raw_os_error() == Some(libc::ESRCH)
            })
        }
        #[cfg(not(unix))]
        {
            let _ = error;
            false
        }
    }

    fn rollback_agent_rename(
        &self,
        from: &str,
        to: &str,
        old_meta: &SessionMeta,
        size: Option<(u16, u16)>,
        suspension: Option<(SuspendOrigin, u64)>,
        store_moved: bool,
    ) -> anyhow::Result<()> {
        // The pre-rename handle is gone; neither name may keep its stamp.
        // The rollback restore below re-seeds `from` from the durable
        // scrollback it actually loads (when exact), nothing else.
        self.clear_persist_state(from);
        self.clear_persist_state(to);
        let cleanup_error = self.stop_session(old_meta.slot, None).err();
        if store_moved {
            self.finish_pending_rename()?;
            self.store.rename_session(to, from)?;
        }
        self.cgroups.prepare_session(old_meta.slot)?;
        self.apply_pane_limit(old_meta.slot, old_meta.memory_limit_mb);
        let restored = self.restore_one_with_suspension(old_meta, suspension)?;
        if let Some((rows, cols)) = size {
            let _ = restored.resize(rows, cols);
        }
        self.sessions
            .lock()
            .unwrap()
            .insert(from.to_string(), restored);
        if let Some(error) = cleanup_error {
            eprintln!("amber daemon: rename rollback initial cleanup failed: {error}");
        }
        Ok(())
    }

    /// Flush every live session's scrollback + metadata to the state store.
    /// Periodic snapshot (daemon healthy): re-detects hand-started agents with
    /// downgrade hysteresis.
    pub fn snapshot(&self) -> anyhow::Result<()> {
        self.snapshot_inner(false)
    }

    /// Final snapshot on SIGTERM/SIGINT (pre-reboot / pre-restart). `is_final`
    /// makes it PRESERVE each shell's agent recovery flags instead of re-detecting
    /// it: `systemctl restart` SIGTERMs the whole cgroup at once, so claude is
    /// already being killed when this runs — re-detecting would see "no claude"
    /// and wrongly drop a live claude pane to a bare shell on restore. The last
    /// periodic snapshot holds the truth; this one must not clobber it.
    pub fn snapshot_final(&self) -> anyhow::Result<()> {
        self.snapshot_inner(true)
    }

    fn snapshot_inner(&self, is_final: bool) -> anyhow::Result<()> {
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        // Take a CHEAP COPY of the session handles and release the lock at once.
        //
        // This loop writes up to `scrollback_bytes` per session to disk and reads
        // /proc; holding `sessions` across that blocks `write()` — the path an
        // `Input` frame takes — so on a live daemon every snapshot froze typing
        // for seconds while output (whose fan-out needs no lock) kept flowing.
        // The sessions are `Arc`s, so cloning the map is a refcount bump each.
        let handles: Vec<(String, Arc<PtySession>)> = {
            let sessions = self.sessions.lock().unwrap();
            self.claude_absent
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            self.muse_absent
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            self.codex_absent
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            self.opencode_absent
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            self.persisted_scrollback
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            self.last_snapshot
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            self.component_snapshot
                .lock()
                .unwrap()
                .retain(|k, _| sessions.contains_key(k));
            sessions
                .iter()
                .map(|(n, s)| (n.clone(), Arc::clone(s)))
                .collect()
        };

        // One process-table scan for the whole snapshot, not one per session,
        // and without the RSS reads the claude check never looks at. Skipped
        // entirely for a final snapshot, which does not re-detect.
        let table = if is_final || !handles.iter().any(|(_, s)| s.pid().is_some()) {
            Vec::new()
        } else {
            crate::procinfo::process_table_lite()
        };

        // One pane's write failure must not starve the rest: log it, count
        // it, keep going, and only then report the aggregate. A reboot after
        // a partial snapshot restores every pane that did persist. Within a
        // pane, components are isolated too (see `persist_one`): a failed
        // history write still saves that pane's cwd, and its component
        // clocks show exactly which part is stale.
        let mut failures: Vec<String> = Vec::new();
        for (name, sess) in &handles {
            let outcome = self.persist_one(name, sess, is_final, &table);
            self.record_persist_outcome(name, &outcome);
            if outcome.is_success() {
                self.last_snapshot
                    .lock()
                    .unwrap()
                    .insert(name.clone(), Self::now());
            } else {
                let error = outcome.error().unwrap_or_else(|| "persist failed".into());
                *self.snapshot_failures.lock().unwrap() += 1;
                eprintln!("amber daemon: snapshot failed for {name}: {error}");
                failures.push(name.clone());
            }
        }
        *self.last_pass_failed.lock().unwrap() = failures.clone();
        self.write_snapshot_health();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "snapshot failed for {} session(s): {}",
                failures.len(),
                failures.join(", ")
            ))
        }
    }

    /// Forget every identity-bound persist record for `name`: the saved
    /// scrollback stamp, the last-success clock, the component clocks, and
    /// the agent-absence streaks. Called on every transition that changes
    /// which ring/process a name refers to — create, reap, remove, rename
    /// (both names), and rename rollback — inside the `maintenance`
    /// ordering that also serializes snapshots, so a stamp can never
    /// outlive the incarnation it describes and silently suppress the new
    /// incarnation's first write. (Restore re-seeds the stamp from the
    /// exact durable bytes when it legitimately carries a ring over.)
    fn clear_persist_state(&self, name: &str) {
        self.persisted_scrollback.lock().unwrap().remove(name);
        self.last_snapshot.lock().unwrap().remove(name);
        self.component_snapshot.lock().unwrap().remove(name);
        self.claude_absent.lock().unwrap().remove(name);
        self.muse_absent.lock().unwrap().remove(name);
        self.codex_absent.lock().unwrap().remove(name);
        self.opencode_absent.lock().unwrap().remove(name);
    }

    /// Advance the per-component health clocks from one persist outcome:
    /// each `Saved` component stamps its own clock (a later retry that
    /// repairs only the dirty part moves only that part's clock), and the
    /// outstanding error mirrors whether ANY component is failing — while
    /// the whole-pane `last_snapshot` clock (handled by callers) advances
    /// only on a fully successful capture.
    fn record_persist_outcome(&self, name: &str, outcome: &PersistOutcome) {
        let now = Self::now();
        let mut components = self.component_snapshot.lock().unwrap();
        let entry = components.entry(name.to_string()).or_default();
        if outcome.metadata == ComponentOutcome::Saved {
            entry.metadata = now;
        }
        if outcome.history == ComponentOutcome::Saved {
            entry.history = now;
        }
        if outcome.recording == ComponentOutcome::Saved {
            entry.recording = now;
        }
        entry.error = outcome.error();
    }

    /// Persist one session: scrollback, live cwd/agent recapture, and any
    /// Muse recording. The unit shared by the periodic snapshot, the final
    /// snapshot, and the event-driven [`Self::snapshot_session`].
    ///
    /// Components are independent: history is attempted first and stands
    /// alone; metadata and recording share the one authoritative meta read
    /// (recording depends on it, so a failed/missing meta fails both —
    /// never overwritten with defaults, never guessed). A failure in one
    /// component never skips the others, and the returned [`PersistOutcome`]
    /// reports each part separately so callers can refuse `SnapshotOk` and
    /// block automatic suspension on any partial capture. The recording
    /// scan binds by the cwd captured by the metadata component in THIS
    /// pass (returned alongside its outcome, computed before its write
    /// attempt), so a `cd` plus a hand-started Muse in the same tick land
    /// coherently — and a failed metadata write still leaves the recording
    /// attempt its correct scan cwd.
    fn persist_one(
        &self,
        name: &str,
        sess: &Arc<PtySession>,
        is_final: bool,
        table: &[crate::procinfo::ProcEntry],
    ) -> PersistOutcome {
        let history = match self.persist_scrollback_if_changed(name, sess) {
            Ok(true) => ComponentOutcome::Saved,
            Ok(false) => ComponentOutcome::Unchanged,
            Err(error) => ComponentOutcome::Failed(error.to_string()),
        };
        let meta = match self.effective_meta_for(name, sess) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                // A live session with no stored record has lost required
                // state (deleted store). Fail loudly; writing a default
                // record over it would silently change what a reboot
                // resurrects.
                let message = format!("no stored session metadata for {name}");
                return PersistOutcome {
                    metadata: ComponentOutcome::Failed(message.clone()),
                    recording: ComponentOutcome::Failed(message),
                    history,
                };
            }
            Err(error) => {
                let message = format!("could not read session metadata for {name}: {error}");
                return PersistOutcome {
                    metadata: ComponentOutcome::Failed(message.clone()),
                    recording: ComponentOutcome::Failed(message),
                    history,
                };
            }
        };
        let (metadata, scan_cwd) =
            self.persist_live_cwd_component(name, sess, is_final, table, &meta);
        let recording = match self.persist_muse_recording_component(
            name,
            sess,
            is_final,
            table,
            &meta,
            &scan_cwd,
        ) {
            Ok(outcome) => outcome,
            Err(error) => ComponentOutcome::Failed(error.to_string()),
        };
        PersistOutcome {
            metadata,
            recording,
            history,
        }
    }

    /// Capture ONE session right now, without waiting for the periodic
    /// timer. Called on the events that change what a reboot must restore:
    /// an agent SessionStart hook (`AgentHook`), a supervisor transition to
    /// `shell-fallback` or back to a running agent (`ReportRunState`), and a
    /// validated Pi hook. Re-detects against a fresh process table, so it is
    /// only meaningful on a healthy daemon — never a final snapshot.
    pub fn snapshot_session(&self, name: &str) -> anyhow::Result<()> {
        use crate::capture_queue::{Enroll, WaitOutcome};
        // Anchor the CURRENT incarnation before queueing (sessions lock
        // only, released immediately): the batch executes against this
        // exact handle, so a rotation, rename, or replacement landing
        // after enrollment can never be acked by this capture. A miss
        // here is the old under-maintenance "no such session" outcome.
        let sess = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let incarnation = sess.scrollback_epoch();
        let enrolled = self
            .capture_queue
            .enroll(
                (name.to_string(), incarnation),
                incarnation,
                (name.to_string(), Arc::clone(&sess), incarnation),
            )
            .map_err(|busy| anyhow::anyhow!("{busy}"))?;
        let (mut batch, handle) = match enrolled {
            Enroll::Leader(batch) => {
                let handle = batch.leader_waiter();
                (Some(batch), handle)
            }
            Enroll::Waiter(handle) => (None, handle),
        };
        // Synchronous API: waiters block holding no lock; a leader (the
        // first caller, or a waiter leadership transferred to) collects
        // up to MAX_BATCH_COLLECT and executes the batch on its own
        // thread under `maintenance` — the same serialization periodic
        // and final snapshots use, so a batch never runs concurrently
        // with them and a final snapshot waits for an executing batch.
        // Requests enrolled after a batch's cutoff lead or wait for the
        // NEXT batch and capture again there.
        loop {
            if let Some(batch) = batch.take() {
                let _maint = self.maintenance.lock().unwrap();
                let items = batch.collect_window(crate::capture_queue::MAX_BATCH_COLLECT);
                let results = self.execute_capture_batch(&items);
                batch.finish(results);
            } else {
                match handle.wait() {
                    WaitOutcome::Done(result) => {
                        return result.map_err(|error| anyhow::anyhow!("{error}"))
                    }
                    WaitOutcome::Lead(new_batch) => batch = Some(new_batch),
                }
            }
        }
    }

    /// Execute one coalesced capture batch. `maintenance` is already
    /// held (see `create_with_title_locked`); the queue lock is NOT
    /// held. One rename recovery, one fresh process scan shared by the
    /// whole batch, one persist per distinct anchored pane (duplicate
    /// waiters for a pane share its single execution — and its single
    /// absence-hysteresis observation), and one health publish.
    /// Per-item errors: a pane whose anchored handle is no longer the
    /// session installed under its name fails for its waiters only and
    /// persists nothing; a persist failure likewise resolves only that
    /// pane's waiters as failed, never as SnapshotOk.
    fn execute_capture_batch(
        &self,
        items: &[crate::capture_queue::CapturedItem<CaptureDistinctKey, CapturePayload>],
    ) -> HashMap<u64, Result<(), String>> {
        let mut distinct: Vec<&CapturePayload> = Vec::new();
        let mut index_of: HashMap<(String, u64), usize> = HashMap::new();
        for item in items {
            if !index_of.contains_key(&item.distinct) {
                index_of.insert(item.distinct.clone(), distinct.len());
                distinct.push(&item.payload);
            }
        }
        let mut per_distinct: Vec<Result<(), String>> = Vec::with_capacity(distinct.len());
        if let Err(error) = self.finish_pending_rename() {
            // Parity with the pre-queue path: nothing is captured while
            // rename recovery is incomplete, and no health is published.
            let message = error.to_string();
            return items
                .iter()
                .map(|i| (i.key.generation, Err(message.clone())))
                .collect();
        }
        let table = if distinct.iter().any(|(_, sess, _)| sess.pid().is_some()) {
            crate::procinfo::process_table_lite()
        } else {
            Vec::new()
        };
        let mut attempted = false;
        for (name, sess, incarnation) in &distinct {
            let current = self.session(name);
            let stale = current.as_ref().is_none_or(|live| {
                !Arc::ptr_eq(live, sess) || live.scrollback_epoch() != *incarnation
            });
            if stale {
                per_distinct.push(Err(format!(
                    "session {name} changed incarnation before capture"
                )));
                continue;
            }
            attempted = true;
            let outcome = self.persist_one(name, sess, false, &table);
            self.record_persist_outcome(name, &outcome);
            if outcome.is_success() {
                self.last_snapshot
                    .lock()
                    .unwrap()
                    .insert(name.to_string(), Self::now());
                per_distinct.push(Ok(()));
            } else {
                // A partial capture is NOT a SnapshotOk: this pane's
                // waiters learn the capture did not fully land.
                *self.snapshot_failures.lock().unwrap() += 1;
                per_distinct.push(Err(
                    outcome.error().unwrap_or_else(|| "persist failed".into()),
                ));
            }
        }
        if attempted {
            self.write_snapshot_health();
        }
        items
            .iter()
            .map(|i| (i.key.generation, per_distinct[index_of[&i.distinct]].clone()))
            .collect()
    }

    /// Current snapshot health (per-session last successful persist,
    /// per-component clocks + outstanding errors, and failure counts), for
    /// `snapshot-health.json` and status reporting. Counts are read live
    /// from memory, so this also surfaces health-write failures that the
    /// advisory file itself could not record.
    pub fn snapshot_health(&self) -> amber_core::state::SnapshotHealth {
        amber_core::state::SnapshotHealth {
            updated: Self::now(),
            failures: *self.snapshot_failures.lock().unwrap(),
            sessions: self.last_snapshot.lock().unwrap().clone(),
            components: self.component_snapshot.lock().unwrap().clone(),
            health_write_failures: *self.health_write_failures.lock().unwrap(),
            last_pass_failed_sessions: self.last_pass_failed.lock().unwrap().clone(),
        }
    }

    /// Best-effort health write: the health file is advisory proof, so its
    /// own failure never fails the snapshot it describes — but it is never
    /// silent either: counted (see `health_write_failures`, carried into
    /// the next successful write and visible via [`Self::snapshot_health`])
    /// and logged. The on-disk copy stays stale until writes work again;
    /// readers must treat it as such, never as fresh proof.
    fn write_snapshot_health(&self) {
        if let Err(error) = self.store.write_snapshot_health(&self.snapshot_health()) {
            *self.health_write_failures.lock().unwrap() += 1;
            eprintln!(
                "amber daemon: could not write snapshot health (advisory only; \
                 on-disk health is stale): {error}"
            );
        }
    }

    /// Capture the scrollback for one persist pass, re-validating a skip
    /// verdict against the filesystem. `capture_history` answering `None`
    /// means the saved stamp still matches the ring — the caller may skip
    /// the rewrite ONLY if the file that stamp describes still exists at
    /// recheck time (`exists`); a file deleted after the caller's first
    /// existence check (i.e. during the capture) must instead recapture
    /// unconditionally, or the snapshot would report success with the
    /// history gone. `exists` runs after the ring lock is released and
    /// never under the persisted-stamp mutex.
    fn capture_history_rechecking_existence(
        sess: &PtySession,
        saved: Option<HistoryStamp>,
        exists: impl FnOnce() -> bool,
    ) -> Option<(HistoryStamp, Vec<u8>)> {
        match sess.capture_history(saved) {
            Some(capture) => Some(capture),
            None if exists() => None,
            None => sess.capture_history(None),
        }
    }

    /// Write `name`'s scrollback — unless the file on disk already holds
    /// exactly this ring incarnation's bytes up to its current counter.
    /// Returns `true` when bytes were written, `false` when verified
    /// unchanged.
    ///
    /// The skip is keyed on the full [`HistoryStamp`] (epoch + monotonic
    /// pushed-byte counter), captured atomically with the bytes under the
    /// ring lock — so output pushed DURING the disk write advances the
    /// counter past the recorded stamp and stays dirty for the next tick,
    /// and a recreated session reusing the name (new epoch, same byte
    /// count) can never inherit the old session's "saved" verdict. A stamp
    /// is trusted only while the scrollback file it describes still
    /// exists; a missing file forces a recapture even for a quiet ring.
    /// Skipping is a pure no-op on what ends up on disk (reboot survival,
    /// core rule #6, untouched) and removes the per-tick 2 MiB clone +
    /// atomic rewrite for panes that printed nothing.
    ///
    /// The stamp is recorded only after a SUCCESSFUL durable write and
    /// after validating that `name` still maps to this exact session
    /// handle — a failed write is retried next tick, and a handle replaced
    /// underneath us (rename/respawn races) leaves no stamp behind for the
    /// new incarnation to inherit.
    ///
    /// The stamp mutex is never held across the filesystem: the saved
    /// stamp is copied out under the lock, all existence checks run after
    /// it is dropped, and a skip verdict is re-validated after the capture
    /// — the file the stamp describes may have been deleted between the
    /// first existence check and the capture, and trusting the stamp then
    /// would report success with the history gone. A vanished file forces
    /// an unconditional recapture instead.
    fn persist_scrollback_if_changed(
        &self,
        name: &str,
        sess: &Arc<PtySession>,
    ) -> anyhow::Result<bool> {
        let saved_stamp = self
            .persisted_scrollback
            .lock()
            .unwrap()
            .get(name)
            .copied();
        let saved = saved_stamp.filter(|_| self.store.scrollback_exists(name));
        let capture = Self::capture_history_rechecking_existence(sess, saved, || {
            self.store.scrollback_exists(name)
        });
        let Some((stamp, bytes)) = capture else {
            return Ok(false);
        };
        self.store.write_scrollback(name, &bytes)?;
        // Validate handle identity before recording the stamp (never hold
        // `persisted_scrollback` across the `sessions` lock — the snapshot
        // retain path takes them in that order).
        let still_current = self
            .sessions
            .lock()
            .unwrap()
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, sess));
        let mut persisted = self.persisted_scrollback.lock().unwrap();
        if still_current {
            persisted.insert(name.to_string(), stamp);
        } else {
            persisted.remove(name);
        }
        Ok(true)
    }

    /// Persist a shell's live working directory so an in-shell `cd` survives
    /// restart (the shell respawns where the user left it, not its original
    /// cwd). Read from the child's `/proc/<pid>/cwd`. Supervised agent
    /// sessions are left alone while their agent runs — their cwd is the
    /// authoritative folder the pane was created in — but an agent pane in
    /// `shell-fallback` IS a plain shell (the user quit the agent and the
    /// supervisor exec'd a shell), so an agent started by hand there must be
    /// recaptured exactly like one in a shell pane; otherwise a reboot
    /// resurrects the quit agent's old recording. `is_final` preserves the
    /// stored flags (see `snapshot_final`).
    /// Test-facing wrapper around `persist_live_cwd_component`. Like the
    /// old `try_persist_live_cwd` it discards the outcome — production
    /// paths use the component directly and report it.
    #[cfg(test)]
    fn persist_live_cwd(
        &self,
        name: &str,
        sess: &PtySession,
        is_final: bool,
        table: &[crate::procinfo::ProcEntry],
    ) {
        if let Ok(Some(meta)) = self.store.read_session(name) {
            let _ = self.persist_live_cwd_component(name, sess, is_final, table, &meta);
        }
    }

    /// Metadata component of `persist_one`: recapture a shell (or a
    /// shell-fallback agent pane's) live cwd + hand-started-agent flags
    /// into the stored record. Takes the already-read authoritative
    /// `meta` (a read failure upstream fails the component — corrupt
    /// required state is never overwritten with defaults). A failed
    /// write is reported as the outcome, not propagated: the recording
    /// component is independent and must still run. `NotApplicable` for
    /// supervised panes, `Unchanged` when nothing moved, `Saved` after a
    /// durable rewrite.
    ///
    /// Returns the outcome together with this pass's effective cwd: the
    /// live cwd just captured for applicable panes (computed before the
    /// write attempt, so it stays correct even when that write fails),
    /// or `meta.cwd` when the component does not govern the pane. The
    /// recording scan binds by this cwd — never by the pre-update
    /// `meta.cwd` — so a `cd` and a hand-started Muse in the same tick
    /// are recorded against the folder Muse actually started in.
    fn persist_live_cwd_component(
        &self,
        name: &str,
        sess: &PtySession,
        is_final: bool,
        table: &[crate::procinfo::ProcEntry],
        meta: &SessionMeta,
    ) -> (ComponentOutcome, PathBuf) {
        let in_fallback = meta.kind.is_agent()
            && sess.run_state().as_deref() == Some("shell-fallback");
        if meta.kind != SessionKind::Shell && !in_fallback {
            return (ComponentOutcome::NotApplicable, meta.cwd.clone());
        }
        let new_cwd = sess
            .live_cwd()
            .filter(|d| d.is_dir())
            .unwrap_or_else(|| meta.cwd.clone());
        // Which agent, if any, is the user running by hand in this shell? The
        // nearest-agent lookup is shared, and `update_resume_flag` clears a
        // flag at once when a different agent has replaced it. Final snapshots
        // preserve the stored flags (detection is unreliable mid-shutdown);
        // periodic snapshots re-detect with hysteresis so one transient miss
        // can't downgrade.
        let primary = if is_final {
            None
        } else {
            sess.primary_agent_in(table)
        };
        let new_resume = if is_final {
            meta.resume_as_claude
        } else {
            update_resume_flag(&self.claude_absent, name, meta.resume_as_claude, primary, "claude")
        };
        let new_resume_muse = if is_final {
            meta.resume_as_muse
        } else {
            update_resume_flag(&self.muse_absent, name, meta.resume_as_muse, primary, "muse")
        };
        let new_resume_codex = if is_final {
            meta.resume_as_codex
        } else {
            update_resume_flag(&self.codex_absent, name, meta.resume_as_codex, primary, "codex")
        };
        let new_resume_opencode = if is_final {
            meta.resume_as_opencode
        } else {
            update_resume_flag(
                &self.opencode_absent, name, meta.resume_as_opencode, primary, "opencode",
            )
        };
        if new_cwd != meta.cwd
            || new_resume != meta.resume_as_claude
            || new_resume_muse != meta.resume_as_muse
            || new_resume_codex != meta.resume_as_codex
            || new_resume_opencode != meta.resume_as_opencode
        {
            let updated = SessionMeta {
                cwd: new_cwd.clone(),
                resume_as_claude: new_resume,
                resume_as_muse: new_resume_muse,
                resume_as_codex: new_resume_codex,
                resume_as_opencode: new_resume_opencode,
                updated: Self::now(),
                ..meta.clone()
            };
            let outcome = match self.store.write_session(&updated) {
                Ok(()) => ComponentOutcome::Saved,
                Err(error) => ComponentOutcome::Failed(error.to_string()),
            };
            return (outcome, new_cwd);
        }
        (ComponentOutcome::Unchanged, new_cwd)
    }

    /// Recording component of `persist_one`: record the Muse conversation
    /// id for a pane running `muse`, so a later crash or reboot can
    /// `muse resume <id>` it.
    ///
    /// Muse offers no hook, so the id is discovered from Muse's own session
    /// store, bound by (CLI pid, pane cwd) — see
    /// [`crate::muse::find_session_for_pids`]. `scan_cwd` is the cwd the
    /// metadata component captured in this same pass (see
    /// `persist_live_cwd_component`), NOT `meta.cwd`: the meta read at the
    /// top of `persist_one` predates this pass's live-cwd update, and a
    /// Muse started right after a `cd` records its workspace as the new
    /// folder — scanning under the stale cwd misses it until a later tick
    /// that a shutdown may pre-empt (final snapshots do not scan). Runs for
    /// supervised `Muse`-kind panes (whose fresh TUI mints its id after
    /// launch; there `scan_cwd` is `meta.cwd`, the creation folder) and for
    /// `Shell` panes with a hand-started muse (whose promotion flag
    /// [`Self::persist_live_cwd`] sets would otherwise resume Fresh).
    ///
    /// Absent optional state is `NotApplicable`, never a failure: final
    /// snapshots, panes with no muse process, and a muse store with no
    /// entry for this pane yet. Required-state problems propagate as
    /// errors: a corrupt existing recording (never overwritten on
    /// uncertain evidence) and a failed recording write.
    fn persist_muse_recording_component(
        &self,
        name: &str,
        sess: &PtySession,
        is_final: bool,
        table: &[crate::procinfo::ProcEntry],
        meta: &SessionMeta,
        scan_cwd: &Path,
    ) -> anyhow::Result<ComponentOutcome> {
        if is_final {
            return Ok(ComponentOutcome::NotApplicable);
        }
        let in_fallback = meta.kind.is_agent()
            && sess.run_state().as_deref() == Some("shell-fallback");
        if !matches!(meta.kind, SessionKind::Shell | SessionKind::Muse) && !in_fallback {
            return Ok(ComponentOutcome::NotApplicable);
        }
        if meta.kind != SessionKind::Muse && !sess.is_running_muse_in(table) {
            return Ok(ComponentOutcome::NotApplicable);
        }
        // `?` on purpose: an unreadable recording is corrupt required
        // state for a pane we are about to (re)record — fail the component
        // instead of silently overwriting it with whatever the scan finds.
        match self.store.read_claude(name)? {
            Some(recording)
                if recording.agent_kind == Some(SessionKind::Muse)
                    && crate::muse::is_session_id(&recording.session_id) =>
            {
                // A usable MUSE recording already exists. A UUID-shaped
                // recording from another agent (a claude run earlier in
                // this shell — both ids are UUIDs) must NOT stop the scan:
                // only the muse tag proves this recording names a Muse
                // conversation. Absent/unusable-tagged falls through.
                return Ok(ComponentOutcome::Unchanged);
            }
            _ => {}
        }
        let pids = sess.muse_descendant_pids(table);
        if pids.is_empty() {
            return Ok(ComponentOutcome::NotApplicable);
        }
        match crate::muse::find_session_for_pids(scan_cwd, &pids) {
            Some(found) => {
                crate::muse::record_session(&self.store, name, &found)?;
                Ok(ComponentOutcome::Saved)
            }
            // No store entry bound to this pane yet — absent optional
            // state, retried next tick, not a capture failure.
            None => Ok(ComponentOutcome::NotApplicable),
        }
    }

    /// Recreate every persisted session, seeding its ring with saved
    /// scrollback. One unrestorable session (unreadable scrollback, spawn
    /// failure) is logged and skipped — it must never abort the rest, which
    /// would leave the daemon dead on startup with zero sessions restored
    /// (mirrors [`StateStore::list_sessions`]' tolerance of corrupt JSON).
    ///
    /// Slots are restored from the store and **repaired in passing**: the store
    /// is user-visible JSON that can predate the field (`slot: 0`) or be
    /// hand-edited into duplicates, so an unassigned or already-taken slot is
    /// reassigned lowest-free. Restore order is by name, so the repair is
    /// deterministic; a failure to persist a repair is logged, never fatal.
    pub fn restore(&self) -> anyhow::Result<()> {
        // One display-env resolution for the whole wave: resolving per
        // spawn forked `systemctl --user show-environment` once per pane
        // (concurrently, up to the worker cap) at the busiest boot moment,
        // for a value that cannot change mid-wave. Creates after restore
        // resolve fresh again (`spawn`).
        let wave_display = fresh_display_env();
        self.restore_wave(&wave_display)
    }

    fn restore_wave(&self, wave_display: &[(String, String)]) -> anyhow::Result<()> {
        let _maint = self.maintenance.lock().unwrap();
        let recovery_complete = self.store.recover_pending_rename()?;
        if !recovery_complete {
            eprintln!(
                "amber daemon: restored authoritative rename while orphan cleanup remains pending"
            );
        }
        // Consume the previous boot's clean-shutdown marker, if any. It is
        // written ONLY after a successful final snapshot (see
        // `shutdown_after_final_snapshot`), so its presence means the last
        // shutdown captured everything it promised; its absence at startup
        // means this boot follows an unclean death (SIGKILL, oomd, power
        // loss, or a failed final snapshot). Single-use: removing it here
        // keeps a stale marker from vouching for THIS boot at the next one.
        // A failed removal is logged + journaled, never fatal to restore —
        // and unrelated recovery events below are never suppressed by it.
        let marker = self.root.join("clean-shutdown");
        let clean_shutdown = marker.exists();
        if clean_shutdown {
            if let Err(error) = std::fs::remove_file(&marker) {
                eprintln!("amber daemon: could not consume clean-shutdown marker: {error}");
                self.record_recovery_event(
                    "warning",
                    "daemon.clean_marker_not_consumed",
                    None,
                    format!("could not remove clean-shutdown marker: {error}"),
                    None,
                );
            }
        }

        let mut metas = self.store.list_sessions()?;
        metas.sort_by(|a, b| a.name.cmp(&b.name));
        let restore_total = metas.len();
        let mut used: BTreeSet<u32> = BTreeSet::new();
        let mut lost = Vec::new();

        // Phase A — SERIAL preparation. Slot repair, kind normalization and
        // cgroup-leaf creation mutate shared store/slot state and must run
        // deterministically in name order.
        let mut ready = Vec::new();
        for mut meta in metas {
            if let Err(error) = Self::validate_name(&meta.name) {
                eprintln!(
                    "amber daemon: restore skipped session {:?}: {error}",
                    meta.name
                );
                lost.push(meta.name);
                continue;
            }
            if meta.slot < 1 || !used.insert(meta.slot) {
                meta.slot = alloc_slot(&used);
                used.insert(meta.slot);
                if recovery_complete {
                    if let Err(e) = self.store.write_session(&meta) {
                        eprintln!(
                            "amber daemon: could not persist repaired slot for {}: {e}",
                            meta.name
                        );
                    }
                } else {
                    eprintln!(
                        "amber daemon: deferred repaired slot for {} until rename cleanup completes",
                        meta.name
                    );
                }
            }
            let restore_name = meta.name.clone();
            meta = match self.normalize_restored_meta(meta, recovery_complete) {
                Ok(meta) => meta,
                Err(error) => {
                    eprintln!("amber daemon: restore skipped session {restore_name}: {error}");
                    self.record_recovery_event(
                        "error", "session.restore_failed", Some(&restore_name),
                        error.to_string(), None,
                    );
                    lost.push(restore_name);
                    continue;
                }
            };
            if let Err(error) = self.cgroups.prepare_session(meta.slot) {
                eprintln!(
                    "amber daemon: restore skipped session {}: {error}",
                    meta.name
                );
                self.record_recovery_event(
                    "error", "session.restore_failed", Some(&meta.name),
                    error.to_string(), None,
                );
                lost.push(meta.name.clone());
                continue;
            }
            self.apply_pane_limit(meta.slot, meta.memory_limit_mb);
            ready.push(meta);
        }

        // Phase B — CONCURRENT spawns. Each spawn is a pty open + fork/exec +
        // a login-shell PATH probe (+ supervisor setup for agent kinds), so
        // serially the cost multiplied by pane count landed exactly at boot —
        // the busiest moment this machine ever sees. Results stay keyed to
        // their metadata so the commit phase below is deterministic.
        //
        // Concurrency is capped: a dozen simultaneous claude forks would
        // spike load worse than the serial boot they replace.
        let workers = ready
            .len()
            .min(8)
            .min(std::thread::available_parallelism().map_or(1, |n| n.get()))
            .max(1);
        let chunk_len = ready.len().div_ceil(workers).max(1);
        // Assignment is retained so a dead worker's sessions can be
        // accounted by name below instead of vanishing with it.
        let assigned: Vec<Vec<SessionMeta>> =
            ready.chunks(chunk_len).map(|chunk| chunk.to_vec()).collect();
        let wave_ref = wave_display;
        let outcomes: Vec<(SessionMeta, anyhow::Result<Arc<PtySession>>)> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = assigned
                    .iter()
                    .cloned()
                    .map(|chunk| {
                        let wave_display = wave_ref;
                        scope.spawn(move || {
                            chunk
                                .into_iter()
                                .map(|meta| {
                                    let res =
                                        self.restore_one_with_display(&meta, wave_display);
                                    (meta, res)
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                // A panicked worker must never silently drop its assigned
                // sessions — `unwrap_or_default` did exactly that: no
                // restore, no `lost` entry, no recovery event, wrong
                // counts. Every assigned session is accounted here: a
                // dead worker's whole chunk becomes per-session failures,
                // which Phase C reports and cleans up by slot (killing
                // any child the worker spawned before dying), so nothing
                // is retried and nothing can double-spawn.
                let mut outcomes = Vec::with_capacity(assigned.iter().map(Vec::len).sum());
                for (chunk_idx, handle) in handles.into_iter().enumerate() {
                    match handle.join() {
                        Ok(results) => outcomes.extend(results),
                        Err(panic) => {
                            let detail = panic
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_string())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "unknown panic".to_string());
                            let names: Vec<&str> = assigned[chunk_idx]
                                .iter()
                                .map(|meta| meta.name.as_str())
                                .collect();
                            eprintln!(
                                "amber daemon: restore worker panicked ({detail}); \
                                 accounting its {} assigned session(s) as failed: {names:?}",
                                names.len()
                            );
                            for meta in &assigned[chunk_idx] {
                                outcomes.push((
                                    meta.clone(),
                                    Err(anyhow::anyhow!(
                                        "restore worker panicked before completing {}: {detail}",
                                        meta.name
                                    )),
                                ));
                            }
                        }
                    }
                }
                outcomes
            });

        // Phase C — SERIAL commit: register under the live-table lock, apply
        // deferred overrides, clean up failures — in the original name order.
        let mut restored_count = 0usize;
        let mut parked_count = 0usize;
        for (meta, result) in outcomes {
            match result {
                Ok(sess) => {
                    if Self::manual_restore_suspension(&meta).is_some() {
                        parked_count += 1;
                    }
                    let mut sessions = self.sessions.lock().unwrap();
                    if !recovery_complete {
                        self.deferred_meta.lock().unwrap().insert(
                            meta.name.clone(),
                            LiveMetaOverride {
                                session: Arc::downgrade(&sess),
                                meta: meta.clone(),
                            },
                        );
                    }
                    sessions.insert(meta.name.clone(), sess);
                    restored_count += 1;
                }
                Err(e) => {
                    eprintln!("amber daemon: restore skipped session {}: {e}", meta.name);
                    self.record_recovery_event(
                        "error", "session.restore_failed", Some(&meta.name),
                        e.to_string(), None,
                    );
                    if let Err(cleanup) = self.stop_session(meta.slot, None) {
                        eprintln!(
                            "amber daemon: restore cleanup failed for {}: {cleanup}",
                            meta.name
                        );
                    }
                    lost.push(meta.name.clone());
                }
            }
        }
        if !clean_shutdown && !lost.is_empty() {
            let report = serde_json::json!({
                "timestamp": Self::now(),
                "lost_sessions": &lost,
            });
            if let Ok(body) = serde_json::to_string_pretty(&report) {
                let _ = std::fs::write(self.root.join("last-crash-report.json"), body);
            }
        }
        // Every seeded session lands in exactly one bucket: restored
        // (parked is the manually-frozen subset), failed (`lost`), or —
        // by construction unreachable today, since restore is synchronous
        // and panicked workers are accounted above — pending. Computing
        // it arithmetically keeps a future async path honest.
        let pending_count = restore_total
            .saturating_sub(restored_count)
            .saturating_sub(lost.len());
        self.record_recovery_event(
            if lost.is_empty() && pending_count == 0 {
                "info"
            } else {
                "warning"
            },
            "daemon.restore",
            None,
            format!(
                "restored {restored_count} of {restore_total} sessions; parked {parked_count}; failed {}; pending {pending_count}",
                lost.len()
            ),
            None,
        );
        self.reconcile_cpu_weights();
        Ok(())
    }

    fn normalize_restored_meta(
        &self,
        mut meta: SessionMeta,
        persist: bool,
    ) -> anyhow::Result<SessionMeta> {
        let mut changed = false;
        let mut kind_changed = false;
        // Pi's source-tagged exact file is stronger than the historical
        // id-only Claude marker. Promote only complete, unambiguous recordings;
        // an absent/invalid optional field stays a shell rather than guessing a
        // conversation on reboot.
        if meta.kind == SessionKind::Shell {
            match self.store.read_claude(&meta.name) {
                Ok(Some(recording)) if recording.agent_kind == Some(SessionKind::Pi) => {
                    // A source-tagged Pi record must never be interpreted as
                    // Claude, even when its file has since been removed.
                    meta.resume_as_claude = false;
                    changed = true;
                    match crate::pi::recording_defect(&recording) {
                        None => {
                            meta.kind = SessionKind::Pi;
                            meta.cwd = recording.cwd;
                            kind_changed = true;
                        }
                        Some(defect) => {
                            eprintln!(
                                "amber: invalid Pi recovery file for {} ({defect}); leaving shell",
                                meta.name
                            );
                            self.record_recovery_event(
                                "warning",
                                "session.pi_recording_invalid",
                                Some(&meta.name),
                                format!("left a shell instead of promoting to Pi: {defect}"),
                                None,
                            );
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!(
                        "amber daemon: ignoring unreadable Pi recording for {}: {error}",
                        meta.name
                    );
                    meta.resume_as_claude = false;
                    changed = true;
                }
            }
        }
        // A `resume_as_*` flag names the agent the snapshot last saw running
        // BY HAND in this pane's shell — in a shell pane, or in an agent pane
        // the supervisor dropped to `shell-fallback`. That agent wins over
        // the stored kind: keeping the old kind would resume the quit agent's
        // recording instead of the replacement the user actually started.
        // Priority matches the historical order (codex, claude, muse, opencode)
        // for a store that somehow carries more than one flag.
        let promote_codex = meta.resume_as_codex;
        let promote_claude = meta.resume_as_claude;
        let promote_muse = meta.resume_as_muse;
        let promote_opencode = meta.resume_as_opencode;
        if promote_codex {
            if meta.kind != SessionKind::Codex {
                // `codex -C <dir>` can differ from the parent shell's cwd.
                if let Some(recording) = self.store.read_claude(&meta.name)? {
                    meta.cwd = recording.cwd;
                }
                meta.kind = SessionKind::Codex;
                kind_changed = true;
            }
            meta.resume_as_codex = false;
            changed = true;
        }
        if promote_claude {
            kind_changed = true;
            if meta.kind != SessionKind::Claude && !promote_codex {
                meta.kind = SessionKind::Claude;
            }
            meta.resume_as_claude = false;
            changed = true;
        }
        // Hand-started `muse` promotes exactly like hand-started claude, but
        // to its own kind: the supervisor then runs `muse resume <id>` from
        // the id the snapshot recorded (or Fresh when the daemon died before
        // the first periodic snapshot could record it — same fallback the
        // claude path has when its hook never fired).
        if promote_muse {
            kind_changed = true;
            if meta.kind != SessionKind::Muse && !promote_codex && !promote_claude {
                meta.kind = SessionKind::Muse;
            }
            meta.resume_as_muse = false;
            changed = true;
        }
        if promote_opencode {
            if meta.kind != SessionKind::OpenCode
                && !promote_codex && !promote_claude && !promote_muse
            {
                // `opencode <dir>` can differ from the parent shell's cwd. The
                // file may still hold another agent's id, which says nothing.
                if let Some(recording) = self.store.read_claude(&meta.name)?
                    .filter(|recording| crate::opencode::is_session_id(&recording.session_id))
                {
                    meta.cwd = recording.cwd;
                }
                meta.kind = SessionKind::OpenCode;
                kind_changed = true;
            }
            meta.resume_as_opencode = false;
            changed = true;
        }
        if let Some(title) = meta.title.as_deref() {
            match Self::validate_title(Some(title)) {
                Ok(normalized) => {
                    if normalized.as_deref() != Some(title) {
                        meta.title = normalized;
                        changed = true;
                    }
                }
                Err(error) => {
                    eprintln!(
                        "amber daemon: clearing invalid friendly title for {}: {error}",
                        meta.name
                    );
                    meta.title = None;
                    changed = true;
                }
            }
        }
        if changed && persist {
            if let Err(error) = self.store.write_session(&meta) {
                if kind_changed {
                    return Err(error);
                }
                eprintln!(
                    "amber daemon: could not persist repaired friendly title for {}: {error}",
                    meta.name
                );
            }
        }
        Ok(meta)
    }

    /// Arm the next boot's clean/unclean detection in [`Self::restore`].
    /// Written atomically (same-directory temp + rename + dir sync via
    /// [`StateStore::atomic_write`]) so a crash mid-write can never leave a
    /// torn marker that reads as "clean" for a shutdown that wasn't.
    ///
    /// Callers must invoke this ONLY after a successful final snapshot —
    /// prefer [`Self::shutdown_after_final_snapshot`], which enforces
    /// exactly that ordering. A marker written after a partial capture
    /// would tell the next boot "nothing was lost" while panes restore
    /// from stale files.
    pub fn mark_clean_shutdown(&self) -> anyhow::Result<()> {
        StateStore::atomic_write(
            &self.root.join("clean-shutdown"),
            Self::now().to_string().as_bytes(),
        )
    }

    /// The shutdown sequence for SIGTERM/SIGINT: final snapshot first, and
    /// the clean marker ONLY when that capture fully succeeded. A failed
    /// final snapshot returns its error and leaves NO marker, so the next
    /// boot correctly treats the previous shutdown as incomplete (crash
    /// reporting stays armed) instead of trusting stale files as fresh.
    pub fn shutdown_after_final_snapshot(&self) -> anyhow::Result<()> {
        self.snapshot_final()?;
        self.mark_clean_shutdown()
    }

    /// Restore a single persisted session. The scrollback is read BEFORE the
    /// child is spawned so a read failure cannot leak a freshly-spawned
    /// process.
    /// Restore one session with a caller-supplied display-env snapshot
    /// (the boot wave shares one resolution across all its workers).
    fn restore_one_with_display(
        &self,
        meta: &SessionMeta,
        display: &[(String, String)],
    ) -> anyhow::Result<Arc<PtySession>> {
        self.restore_one_with_suspension_and_display(
            meta,
            Self::manual_restore_suspension(meta),
            display,
        )
    }

    /// A user freeze is the only persisted suspend. Pressure parks stay
    /// live-only so a reboot does not come back "Frozen by you".
    fn manual_restore_suspension(meta: &SessionMeta) -> Option<(SuspendOrigin, u64)> {
        if meta.kind.is_agent() && meta.run_state.as_deref() == Some("suspended") {
            Some((SuspendOrigin::Manual, 0))
        } else {
            None
        }
    }

    /// Record or clear the manual-freeze marker. Failures are logged: the
    /// in-memory suspend still happened, and the sidecar can repair it.
    fn persist_user_suspended(&self, name: &str, suspended: bool) {
        let Ok(Some(mut meta)) = self.store.read_session(name) else {
            return;
        };
        if !meta.kind.is_agent() {
            return;
        }
        if suspended {
            if meta.run_state.as_deref() == Some("suspended") {
                return;
            }
            meta.run_state = Some("suspended".to_string());
        } else if meta.run_state.as_deref() == Some("suspended") {
            meta.run_state = None;
        } else {
            return;
        }
        if let Err(error) = self.store.write_session(&meta) {
            eprintln!("amber daemon: could not persist suspend state for {name}: {error}");
        }
    }

    fn restore_one_with_suspension(
        &self,
        meta: &SessionMeta,
        suspension: Option<(SuspendOrigin, u64)>,
    ) -> anyhow::Result<Arc<PtySession>> {
        // Single-session respawns (rename rollback, session respawn)
        // resolve the graphical session fresh, like ordinary creates.
        let display = fresh_display_env();
        self.restore_one_with_suspension_and_display(meta, suspension, &display)
    }

    fn restore_one_with_suspension_and_display(
        &self,
        meta: &SessionMeta,
        suspension: Option<(SuspendOrigin, u64)>,
        display: &[(String, String)],
    ) -> anyhow::Result<Arc<PtySession>> {
        #[cfg(test)]
        {
            let fail = self.root.join(".fail-restore");
            if fail.exists() {
                std::fs::remove_file(fail)?;
                anyhow::bail!("injected restore failure");
            }
            let panic_hook = self.root.join(".panic-restore");
            if panic_hook.exists() {
                std::fs::remove_file(panic_hook)?;
                panic!("injected restore worker panic");
            }
        }
        let scrollback = self.store.read_scrollback(&meta.name)?;
        let sess = self.spawn_with_display_env(
            meta.kind,
            &meta.name,
            &meta.cwd,
            meta.slot,
            suspension.is_some(),
            display,
        )?;
        if let Some(bytes) = scrollback {
            sess.preload(&bytes);
            // Seed the saved stamp from the EXACT durable bytes just
            // loaded, before any new output can land: a quiet restored
            // pane then correctly skips its first rewrite, while the
            // first real output advances the counter past the stamp and
            // recaptures. Seeding is withheld when the file exceeds the
            // ring cap (the ring holds only its tail, so file != ring and
            // the first snapshot must rewrite the truncated truth).
            if bytes.len() <= self.cfg.scrollback_bytes {
                let stamp = sess.history_stamp();
                // `written == bytes.len()` proves the preload push is the
                // ONLY thing this fresh ring ever received: any live output
                // that beat the preload to the ring would have advanced the
                // counter past it, and seeding then would falsely claim
                // bytes the file does not hold. Such a pane simply starts
                // dirty and recaptures on the first snapshot.
                if stamp.written == bytes.len() as u64 {
                    self.persisted_scrollback
                        .lock()
                        .unwrap()
                        .insert(meta.name.clone(), stamp);
                }
            }
        }
        if let Some((origin, started)) = suspension {
            debug_assert_ne!(origin, SuspendOrigin::None);
            sess.claim_suspend(origin)
                .expect("fresh session cannot already be suspended");
            sess.set_memory_suspend_started_ms(started);
            sess.set_run_state(Some("suspended".to_string()));
            sess.await_initial_suspend_ready();
        }
        // Do not infer "claude" merely because the supervisor process spawned:
        // the agent child may still fail to launch. The supervisor reports the
        // running phase only after its agent spawn succeeds. A manual freeze is
        // the exception: `manual_restore_suspension` already parked this
        // session, and that marker is kept until the user resumes.
        Ok(sess)
    }

    pub fn session(&self, name: &str) -> Option<Arc<PtySession>> {
        self.sessions.lock().unwrap().get(name).cloned()
    }

    /// Record an exact Pi session file after validating that the hook really
    /// came from this pane's primary Pi process. This is the only daemon path
    /// that may promote a plain shell to `SessionKind::Pi` on reboot.
    pub fn record_pi_hook(
        &self,
        name: &str,
        event: &str,
        session_id: &str,
        session_file: Option<&str>,
        cwd: &Path,
        hook_identity: (u32, u64),
    ) -> anyhow::Result<()> {
        let (hook_pid, hook_start_time) = hook_identity;
        let _maintenance = self.maintenance.lock().unwrap();
        let session = self.sessions.lock().unwrap().get(name).cloned().ok_or_else(|| {
            anyhow::anyhow!("{PI_HOOK_NOT_REGISTERED}: {name}")
        })?;
        let root_pid = session
            .pid()
            .ok_or_else(|| anyhow::anyhow!("Pi hook session has no live pty child"))?;
        let table = crate::procinfo::process_table_lite();
        validate_pi_hook_process(&table, root_pid, hook_pid, hook_start_time, cwd)?;

        let mut meta = self
            .store
            .read_session(name)?
            .ok_or_else(|| anyhow::anyhow!("{PI_HOOK_NOT_REGISTERED}: {name}"))?;
        if !matches!(meta.kind, SessionKind::Shell | SessionKind::Pi) {
            anyhow::bail!("Pi hook belongs to a non-Pi session kind");
        }
        let path = session_file
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("Pi hook has no exact session file"))?;
        if !crate::pi::is_session_file(session_file.unwrap_or_default()) {
            anyhow::bail!("Pi hook session file is not an absolute JSONL path");
        }
        if cwd.as_os_str().is_empty() || !cwd.is_absolute() {
            anyhow::bail!("Pi hook cwd is not absolute");
        }
        if !crate::pi::is_session_id(session_id) {
            anyhow::bail!("Pi hook session id is invalid");
        }

        match event {
            "start" => {
                let recording = ClaudeMeta {
                    session_id: session_id.to_string(),
                    cwd: cwd.to_path_buf(),
                    updated: Self::now(),
                    session_file: Some(path),
                    agent_kind: Some(SessionKind::Pi),
                };
                // Write the exact recording first. If the daemon dies before
                // the session metadata update, restore normalization below can
                // still recover the Pi kind and cwd from this authoritative
                // hook record.
                self.store.write_claude(name, &recording)?;
                // Promote the LIVE pane too, not only its persisted record.
                // The common case is a user typing `pi` inside a plain shell
                // pane; without this the header, `amber ls` and the Chat
                // toggle keep saying `shell` until the daemon next restarts,
                // because only `normalize_restored_meta` flips the kind. The
                // hook already passed primary-process validation above, so a
                // nested or unrelated Pi cannot reach this point.
                let mut meta_changed = false;
                if meta.kind == SessionKind::Shell {
                    meta.kind = SessionKind::Pi;
                    // The tagged Pi record now owns this pane, so a stale
                    // hand-started-claude flag must not resurrect it as Claude.
                    meta.resume_as_claude = false;
                    meta_changed = true;
                }
                if meta.cwd != cwd {
                    meta.cwd = cwd.to_path_buf();
                    meta_changed = true;
                }
                if meta_changed {
                    meta.updated = Self::now();
                    self.store.write_session(&meta)?;
                }
                Ok(())
            }
            "quit" => {
                let Some(current) = self.store.read_claude(name)? else {
                    anyhow::bail!("Pi hook quit has no existing recording");
                };
                if current.agent_kind != Some(SessionKind::Pi)
                    || current.session_file.as_deref() != Some(path.as_path())
                    || current.session_id != session_id
                {
                    anyhow::bail!("Pi hook quit does not match the current recording");
                }
                let cleared = ClaudeMeta {
                    session_id: current.session_id,
                    cwd: current.cwd,
                    updated: Self::now(),
                    session_file: None,
                    agent_kind: None,
                };
                self.store.write_claude(name, &cleared)?;
                if meta.kind == SessionKind::Pi || meta.resume_as_claude {
                    meta.resume_as_claude = false;
                    // The pty remains alive and falls back to a shell. Marking
                    // it now is what prevents the next daemon boot from
                    // resurrecting a deliberately quit Pi conversation.
                    meta.kind = SessionKind::Shell;
                    meta.updated = Self::now();
                    self.store.write_session(&meta)?;
                }
                Ok(())
            }
            _ => anyhow::bail!("unknown Pi hook event"),
        }
    }

    #[cfg(windows)]
    pub(crate) fn register_supervisor(
        &self,
        name: &str,
        sender: SyncSender<bool>,
    ) -> anyhow::Result<()> {
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        if !self
            .effective_meta_for(name, &session)?
            .is_some_and(|meta| meta.kind.is_agent())
        {
            anyhow::bail!("supervisor control applies only to agent sessions: {name}");
        }
        self.supervisors.lock().unwrap().insert(name.to_string(), sender);
        Ok(())
    }

    fn ensure_current_session(&self, name: &str, session: &Arc<PtySession>) -> anyhow::Result<()> {
        let current = self.sessions.lock().unwrap().get(name).cloned();
        if !current
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(live, session))
            || !session.is_alive()
        {
            anyhow::bail!("no such session: {name}");
        }
        Ok(())
    }

    /// (name, child pid) for every live session with a pid — the memory monitor
    /// sums each pid's process-tree RSS. Snapshotted under the lock, which is
    /// then released: the caller does its `/proc` reads WITHOUT holding the
    /// session lock (a slow read must never stall create/kill/attach).
    pub fn live_pids(&self) -> Vec<(String, u32)> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(name, sess)| sess.pid().map(|p| (name.clone(), p)))
            .collect()
    }

    /// Snapshot the live/session-store facts the pure memory policy needs.
    /// Session handles are cloned first so state and cgroup reads never hold
    /// the live-table lock.
    pub fn memory_candidates(&self, per_session_kb: &HashMap<String, u64>) -> Vec<Candidate> {
        let foreground_slot = self.foreground_slot();
        let sessions: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        sessions
            .into_iter()
            .filter_map(|(name, session)| {
                let meta = match self.effective_meta_for(&name, &session) {
                    Ok(Some(meta)) => meta,
                    Ok(None) => return None,
                    Err(error) => {
                        eprintln!("amber daemon: memory candidate {name} metadata failed: {error}");
                        return None;
                    }
                };
                let has_resume_id = match self.store.read_claude(&name) {
                    Ok(recorded) => {
                        recorded.is_some_and(|recorded| !recorded.session_id.is_empty())
                    }
                    Err(error) => {
                        eprintln!(
                            "amber daemon: memory candidate {name} resume id failed: {error}"
                        );
                        false
                    }
                };
                Some(Candidate {
                    memory_kb: per_session_kb.get(&name).copied().unwrap_or(0),
                    last_used_ms: session.last_used_ms(),
                    is_agent: meta.kind.is_agent(),
                    running: session.is_alive() && session.run_state().as_deref() == Some("claude"),
                    has_resume_id,
                    suspended: session.suspend_origin() != SuspendOrigin::None,
                    protected: meta.protected,
                    slot: meta.slot,
                    incarnation: session.scrollback_epoch(),
                    pid: session.pid(),
                    pid_start_time: session
                        .pid()
                        .and_then(crate::procinfo::process_start_time),
                    foreground: meta.slot != 0 && meta.slot == foreground_slot,
                    name,
                })
            })
            .collect()
    }

    /// The stable slot protected from host-pressure parking. Exposed for the
    /// optional cgroup CPU weighting pass as well as candidate selection.
    pub fn foreground_slot(&self) -> u32 {
        self.foreground_slot.load(Ordering::SeqCst)
    }

    fn set_foreground_locked(
        &self,
        name: &str,
        session: &Arc<PtySession>,
    ) -> anyhow::Result<bool> {
        let meta = self
            .effective_meta_for(name, session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        Ok(self.foreground_slot.swap(meta.slot, Ordering::SeqCst) != meta.slot)
    }

    fn clear_foreground_slot(&self, slot: u32) {
        let _ = self
            .foreground_slot
            .compare_exchange(slot, 0, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// CPU weighting is best-effort; its controller writes must not alter the
    /// foreground slot, lifecycle, or suspend-transition semantics.
    fn reconcile_cpu_weights(&self) {
        let _reconciliation = self.cpu_reconciliation.lock().unwrap();
        let foreground_slot = self.foreground_slot();
        #[cfg(test)]
        self.call_cpu_reconcile_hook(CpuReconcilePoint::Start, foreground_slot);
        self.cgroups.reconcile_cpu_weights(foreground_slot);
        #[cfg(test)]
        self.call_cpu_reconcile_hook(CpuReconcilePoint::Finish, foreground_slot);
    }

    #[cfg(test)]
    fn set_cpu_reconcile_hook(&self, hook: CpuReconcileHook) {
        *self.cpu_reconcile_hook.lock().unwrap() = Some(hook);
    }

    #[cfg(test)]
    fn call_cpu_reconcile_hook(&self, point: CpuReconcilePoint, foreground_slot: u32) {
        let hook = self.cpu_reconcile_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(point, foreground_slot);
        }
    }

    /// Snapshot host-pressure-safe candidates. This is intentionally separate
    /// from [`memory_candidates`]: memory policy preserves output recency,
    /// while host policy ranks only focus/input and excludes the foreground
    /// stable slot.
    pub fn host_pressure_candidates(
        &self,
        now_ms: u64,
        per_session_kb: &HashMap<String, u64>,
    ) -> Vec<HostPressureCandidate> {
        let foreground_slot = self.foreground_slot();
        let sessions: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        let mut candidates: Vec<HostPressureCandidate> = sessions
            .into_iter()
            .filter_map(|(name, session)| {
                let meta = match self.effective_meta_for(&name, &session) {
                    Ok(Some(meta)) => meta,
                    Ok(None) => return None,
                    Err(error) => {
                        eprintln!(
                            "amber daemon: host-pressure candidate {name} metadata failed: {error}"
                        );
                        return None;
                    }
                };
                if meta.slot == foreground_slot
                    || !meta.kind.is_agent()
                    || !session.is_alive()
                    || session.run_state().as_deref() != Some("claude")
                    || session.suspend_origin() != SuspendOrigin::None
                    || meta.protected
                    || now_ms.saturating_sub(session.last_user_ms()) < RECENT_USE_MS
                {
                    return None;
                }
                let has_resume_id = match self.store.read_claude(&name) {
                    Ok(recorded) => {
                        recorded.is_some_and(|recorded| !recorded.session_id.is_empty())
                    }
                    Err(error) => {
                        eprintln!(
                            "amber daemon: host-pressure candidate {name} resume id failed: {error}"
                        );
                        false
                    }
                };
                has_resume_id.then(|| HostPressureCandidate {
                    memory_kb: per_session_kb.get(&name).copied().unwrap_or(0),
                    last_user_ms: session.last_user_ms(),
                    protected: meta.protected,
                    slot: meta.slot,
                    incarnation: session.scrollback_epoch(),
                    pid: session.pid(),
                    pid_start_time: session
                        .pid()
                        .and_then(crate::procinfo::process_start_time),
                    foreground: false,
                    name,
                })
            })
            .collect();
        candidates.sort_by(|left, right| {
            left.last_user_ms
                .cmp(&right.last_user_ms)
                .then_with(|| right.memory_kb.cmp(&left.memory_kb))
                .then_with(|| left.name.cmp(&right.name))
        });
        candidates
    }

    /// Snapshot candidates for the advisory shadow policy. This only feeds
    /// the pure `memory_guardian::recommend`; it never signals a session.
    /// Facts the daemon cannot prove fail closed: there is no trustworthy
    /// agent-idleness signal and no per-pane outstanding-child-work signal
    /// today, so both stay blocking until one exists. `snapshot_ok` is the
    /// caller's attestation that a snapshot succeeded before this sample.
    pub fn shadow_candidates(
        &self,
        per_session_kb: &HashMap<String, u64>,
        snapshot_ok: bool,
    ) -> Vec<ShadowCandidate> {
        let foreground_slot = self.foreground_slot();
        let sessions: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        sessions
            .into_iter()
            .filter_map(|(name, session)| {
                let meta = match self.effective_meta_for(&name, &session) {
                    Ok(Some(meta)) => meta,
                    Ok(None) => return None,
                    Err(error) => {
                        eprintln!("amber daemon: shadow candidate {name} metadata failed: {error}");
                        return None;
                    }
                };
                let recording_valid = match self.store.read_claude(&name) {
                    Ok(recorded) => {
                        recorded.is_some_and(|recorded| !recorded.session_id.is_empty())
                    }
                    Err(error) => {
                        eprintln!("amber daemon: shadow candidate {name} recording failed: {error}");
                        false
                    }
                };
                let reading_complete = per_session_kb.contains_key(&name);
                Some(ShadowCandidate {
                    memory_kb: per_session_kb.get(&name).copied().unwrap_or(0),
                    anon_kb: None,
                    last_user_ms: session.last_user_ms(),
                    last_used_ms: session.last_used_ms(),
                    is_agent: meta.kind.is_agent(),
                    shell_fallback: session.run_state().as_deref() == Some("shell-fallback"),
                    foreground: meta.slot != 0 && meta.slot == foreground_slot,
                    viewed: session.subscriber_count() > 0,
                    protected: meta.protected,
                    manually_frozen: session.suspend_origin() == SuspendOrigin::Manual,
                    pending_transition: session.suspend_origin() == SuspendOrigin::Pressure,
                    reading_complete,
                    snapshot_ok,
                    recording_valid,
                    agent_idle_verified: false,
                    child_work_outstanding: true,
                    slot: meta.slot,
                    incarnation: session.scrollback_epoch(),
                    name,
                })
            })
            .collect()
    }

    /// Preserve the aggregate-memory path's conservative output-recency check.
    pub fn suspend_for_memory(&self, name: &str, now_ms: u64) -> anyhow::Result<()> {
        self.suspend_for_automatic_with_clock(
            name,
            AutomaticSuspendRecency::Memory,
            None,
            || now_ms,
        )
        .map(|_| ())
    }

    /// Memory-budget suspend bound to the incarnation captured at selection.
    /// The snapshot runs before this call; any rename, replacement, manual
    /// freeze, protection or focus change since selection fails the recheck.
    pub fn suspend_for_memory_bound(
        &self,
        bound: &BoundCandidate,
        now_ms: u64,
    ) -> anyhow::Result<()> {
        self.suspend_for_automatic_with_clock(
            &bound.name,
            AutomaticSuspendRecency::Memory,
            Some(bound),
            || now_ms,
        )
        .map(|_| ())
    }

    /// Host PSI parking uses user recency only and refuses the stable
    /// foreground slot. All checks run under the session transition lock. The
    /// returned timestamp is sampled only after the supervisor signal succeeds
    /// and is therefore the sole correct origin for the host cooldown.
    pub fn suspend_for_pressure(&self, name: &str) -> anyhow::Result<u64> {
        self.suspend_for_automatic_with_clock(
            name,
            AutomaticSuspendRecency::Host,
            None,
            crate::pty::monotonic_ms,
        )
    }

    /// Host-PSI suspend bound to the incarnation captured at selection.
    pub fn suspend_for_pressure_bound(&self, bound: &BoundCandidate) -> anyhow::Result<u64> {
        self.suspend_for_automatic_with_clock(
            &bound.name,
            AutomaticSuspendRecency::Host,
            Some(bound),
            crate::pty::monotonic_ms,
        )
    }

    #[cfg(test)]
    pub(crate) fn suspend_for_pressure_with_clock(
        &self,
        name: &str,
        now_ms: impl FnMut() -> u64,
    ) -> anyhow::Result<u64> {
        self.suspend_for_automatic_with_clock(name, AutomaticSuspendRecency::Host, None, now_ms)
    }

    #[cfg(test)]
    pub(crate) fn suspend_for_pressure_bound_with_clock(
        &self,
        bound: &BoundCandidate,
        now_ms: impl FnMut() -> u64,
    ) -> anyhow::Result<u64> {
        self.suspend_for_automatic_with_clock(
            &bound.name,
            AutomaticSuspendRecency::Host,
            Some(bound),
            now_ms,
        )
    }

    /// Fail-closed incarnation recheck for a bound automatic-suspend
    /// selection, run under the transition lock immediately before the
    /// final eligibility gates. The scrollback epoch is unique per
    /// session ring for the life of the process, so a recreated session
    /// reusing the name, slot and even the child pid still mismatches;
    /// a captured pid start time additionally refuses a recycled pid
    /// under the same incarnation. An unbound (`incarnation == 0`)
    /// selection never parks anything.
    fn revalidate_bound_candidate(
        name: &str,
        session: &Arc<PtySession>,
        meta: &SessionMeta,
        bound: &BoundCandidate,
    ) -> anyhow::Result<()> {
        let pid = session.pid();
        let pid_start_time = pid.and_then(crate::procinfo::process_start_time);
        if bound.slot != meta.slot
            || bound.incarnation == 0
            || bound.incarnation != session.scrollback_epoch()
            || bound.pid != pid
            || (bound.pid_start_time.is_some() && bound.pid_start_time != pid_start_time)
        {
            anyhow::bail!("session {name} changed incarnation since selection");
        }
        Ok(())
    }

    fn suspend_for_automatic_with_clock(
        &self,
        name: &str,
        recency: AutomaticSuspendRecency,
        bound: Option<&BoundCandidate>,
        mut now_ms: impl FnMut() -> u64,
    ) -> anyhow::Result<u64> {
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let _transition = session.lock_suspend_transition();
        self.ensure_current_session(name, &session)?;
        let meta = self
            .effective_meta_for(name, &session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        // Bound selections must still name the exact incarnation captured at
        // selection time. A rename, a kill+recreate reusing the name, or a
        // recycled child pid all fail here instead of parking a replacement
        // the user may just have created or focused.
        if let Some(bound) = bound {
            Self::revalidate_bound_candidate(name, &session, &meta, bound)?;
        }
        if !meta.kind.is_agent() {
            anyhow::bail!("automatic pressure suspend applies only to agent sessions: {name}");
        }
        if meta.protected {
            anyhow::bail!("session {name} is protected from automatic suspend");
        }
        if session.run_state().as_deref() != Some("claude") {
            anyhow::bail!("session {name} no longer has a running agent");
        }
        let has_resume_id = self
            .store
            .read_claude(name)?
            .is_some_and(|recorded| !recorded.session_id.is_empty());
        if !has_resume_id {
            anyhow::bail!("session {name} has no recorded resume id");
        }
        if session.suspend_origin() != SuspendOrigin::None {
            anyhow::bail!("session {name} is already suspended");
        }
        // Both automatic policies preserve the foreground pane, at selection
        // and again here under the transition lock: focusing a pane while a
        // snapshot runs must rescue it from either policy. Manual suspend
        // uses a separate path and is unaffected.
        if meta.slot != 0 && meta.slot == self.foreground_slot() {
            anyhow::bail!("session {name} is the foreground session");
        }
        let last_activity_ms = match recency {
            AutomaticSuspendRecency::Memory => session.last_used_ms(),
            AutomaticSuspendRecency::Host => session.last_user_ms(),
        };
        // Metadata and resume-id reads may block on storage. Sample only after
        // they finish and while the transition lock is held, immediately
        // before the final eligibility/claim boundary.
        let pending_started_ms = now_ms().max(1);
        if pending_started_ms.saturating_sub(last_activity_ms) < RECENT_USE_MS {
            anyhow::bail!("session {name} received recent activity");
        }
        // This is deliberately the final check before claiming the automatic
        // origin: a selected process may have exited while snapshotting or
        // while the preceding metadata/recency checks ran. Capture the
        // signal identity at the same moment so the pre-signal recheck
        // below can refuse a pid recycled in between.
        if !session.is_alive() {
            anyhow::bail!("session {name} no longer has a running agent");
        }
        let signal_pid = session.pid();
        let signal_pid_start = signal_pid.and_then(crate::procinfo::process_start_time);
        // Fail-fast drain gate (P1), before the claim and before any
        // write: while bytes accepted before this transition are still
        // queued or in flight, refuse without waiting under the
        // transition guard. Waiting here was the race this fixes —
        // the child could exit (and its pid be recycled) during the
        // wait, after every eligibility check above had passed, and
        // the stale pid was signalled anyway. Admission is closed
        // while the guard is held, so a zero here stays zero until
        // the signal; the recheck below re-proves it at the boundary.
        // Future input keeps flowing to the live agent on refusal.
        self.ensure_input_drained_for_suspend(name, &session)?;

        session
            .claim_suspend(SuspendOrigin::Pressure)
            .map_err(|origin| {
                anyhow::anyhow!("session {name} is already suspended by {origin:?}")
            })?;
        let previous_started = session.memory_suspend_started_ms();
        session.set_memory_suspend_started_ms(pending_started_ms);
        // Pre-signal revalidation: the claim, the started-stamp write
        // and any storage latency above are a delay after the final
        // eligibility check, so re-prove — immediately before the
        // signal — the live identity, the current effective
        // protection, eligibility/activity and foreground. Volatile
        // liveness/identity checks run last, directly before the
        // signal, so the remaining window is the kill itself. Any
        // failure restores the claim and the started stamp: no stale
        // signal, no claim left behind.
        let revalidated = (|| -> anyhow::Result<()> {
            self.ensure_current_session(name, &session)?;
            let meta = self
                .effective_meta_for(name, &session)?
                .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
            if !meta.kind.is_agent() {
                anyhow::bail!("automatic pressure suspend applies only to agent sessions: {name}");
            }
            if meta.protected {
                anyhow::bail!("session {name} is protected from automatic suspend");
            }
            if meta.slot != 0 && meta.slot == self.foreground_slot() {
                anyhow::bail!("session {name} is the foreground session");
            }
            if let Some(bound) = bound {
                Self::revalidate_bound_candidate(name, &session, &meta, bound)?;
            }
            if session.run_state().as_deref() != Some("claude") {
                anyhow::bail!("session {name} no longer has a running agent");
            }
            if session.suspend_origin() != SuspendOrigin::Pressure {
                anyhow::bail!("session {name} is already suspended");
            }
            let has_resume_id = self
                .store
                .read_claude(name)?
                .is_some_and(|recorded| !recorded.session_id.is_empty());
            if !has_resume_id {
                anyhow::bail!("session {name} has no recorded resume id");
            }
            let last_activity_ms = match recency {
                AutomaticSuspendRecency::Memory => session.last_used_ms(),
                AutomaticSuspendRecency::Host => session.last_user_ms(),
            };
            if now_ms().max(1).saturating_sub(last_activity_ms) < RECENT_USE_MS {
                anyhow::bail!("session {name} received recent activity");
            }
            self.ensure_input_drained_for_suspend(name, &session)?;
            if !session.is_alive() {
                anyhow::bail!("session {name} no longer has a running agent");
            }
            let pid = session.pid();
            if pid != signal_pid
                || (signal_pid_start.is_some()
                    && signal_pid_start != pid.and_then(crate::procinfo::process_start_time))
            {
                anyhow::bail!("session {name} changed incarnation since selection");
            }
            Ok(())
        })();
        if let Err(error) = revalidated {
            session.restore_suspend_origin(SuspendOrigin::Pressure, SuspendOrigin::None);
            session.set_memory_suspend_started_ms(previous_started);
            return Err(error);
        }
        if let Err(error) = self.suspend_supervisor(name, &session) {
            session.restore_suspend_origin(SuspendOrigin::Pressure, SuspendOrigin::None);
            session.set_memory_suspend_started_ms(previous_started);
            return Err(error);
        }
        Ok(now_ms().max(pending_started_ms))
    }

    pub fn pressure_suspend_pending_since(&self) -> Option<u64> {
        let sessions: Vec<Arc<PtySession>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        sessions
            .into_iter()
            .filter(|session| {
                session.suspend_origin() == SuspendOrigin::Pressure
                    && session.run_state().as_deref() != Some("suspended")
            })
            .map(|session| session.memory_suspend_started_ms())
            .filter(|started| *started != 0)
            .min()
    }

    /// Compatibility name for the existing memory guardian; automatic
    /// suspension is now shared by memory-budget and host-PSI policy.
    pub fn memory_suspend_pending_since(&self) -> Option<u64> {
        self.pressure_suspend_pending_since()
    }

    pub fn cgroup_memory_sample(&self) -> anyhow::Result<Option<(u64, HashMap<String, u64>)>> {
        if !self.cgroups.is_enabled() {
            return Ok(None);
        }
        let sessions: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        let current_kb = require_cgroup_aggregate(self.cgroups.aggregate_current_kb()?)?;
        let mut per_session = HashMap::new();
        for (name, session) in sessions {
            if !session.is_alive() {
                continue;
            }
            let Some(meta) = self.effective_meta_for(&name, &session)? else {
                continue;
            };
            if let Some(current_kb) = self.cgroups.session_current_kb(meta.slot)? {
                per_session.insert(name, current_kb);
            }
        }
        Ok(Some((current_kb, per_session)))
    }

    pub(crate) fn cgroup_memory_enabled(&self) -> bool {
        self.cgroups.is_enabled()
    }

    /// Explicit, read-only detailed memory snapshot for
    /// `ControlMsg::GetMemoryDetails` (see `memory_details`): snapshots
    /// live-session identities under the table lock, then drops the lock
    /// before any filesystem/process reads. Each row is re-validated
    /// against live state after its counters were read, so a reused slot
    /// or recycled pid discards the stale sample instead of misattributing
    /// it. Collection is single-flight + 10 s cached in `memory_details`,
    /// scoped to this manager's state root so another instance's sample
    /// is never served here; cache hits re-validate against the snapshot
    /// above (kill/rename/recreation drops the stale row).
    pub fn memory_details(&self) -> anyhow::Result<MemoryDetailsReport> {
        use crate::memory_details::{LiveSession, ObservationKey};
        let snapshot: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        let mut live: Vec<LiveSession> = Vec::with_capacity(snapshot.len());
        for (name, session) in snapshot {
            if !session.is_alive() {
                continue;
            }
            let Some(meta) = self.effective_meta_for(&name, &session)? else {
                continue;
            };
            let pid = session.pid();
            live.push(LiveSession {
                key: ObservationKey {
                    name: name.clone(),
                    slot: meta.slot,
                    incarnation: session.scrollback_epoch(),
                    pid,
                    pid_start_time: pid.and_then(crate::procinfo::process_start_time),
                },
                session,
            });
        }
        Ok(crate::memory_details::collect_cached(
            &self.root,
            &self.cgroups,
            live,
            &|key| self.memory_observation_current(key),
        ))
    }

    /// Whether `key` still describes the live session incarnation it was
    /// captured from (same slot, ring epoch, child pid + start identity).
    fn memory_observation_current(&self, key: &crate::memory_details::ObservationKey) -> bool {
        let Some(session) = self.session(&key.name) else {
            return false;
        };
        if session.scrollback_epoch() != key.incarnation {
            return false;
        }
        let Ok(Some(meta)) = self.effective_meta_for(&key.name, &session) else {
            return false;
        };
        if meta.slot != key.slot {
            return false;
        }
        let pid = session.pid();
        pid == key.pid && pid.and_then(crate::procinfo::process_start_time) == key.pid_start_time
    }

    /// Seed the guardian's live budget handle (startup). `None` = no usable
    /// aggregate: automatic parking stays off until a budget is set.
    pub fn store_effective_budget_kb(&self, kb: Option<u64>) {
        self.budget_kb.store(kb.unwrap_or(0), Ordering::SeqCst);
    }

    /// The guardian's current aggregate budget in KiB, read fresh every tick.
    pub fn effective_budget_kb(&self) -> Option<u64> {
        let value = self.budget_kb.load(Ordering::SeqCst);
        (value != 0).then_some(value)
    }

    /// The full memory-budget truth, without changing anything. Re-reads the
    /// persisted config (not the startup copy) so a `SetMemoryBudget` from
    /// any connection is immediately visible here; the read is one small
    /// file on a rare call. Also the reply body for `GetMemoryBudget`.
    pub fn get_memory_budget(&self) -> anyhow::Result<BudgetStatus> {
        let cfg = self.store.load_config()?;
        let physical_kb = crate::procinfo::total_memory_kb();
        let cgroup_limit_kb = self.cgroups.lowest_finite_limit_kb().ok().flatten();
        let effective = cfg.memory.budget_kb(physical_kb, cgroup_limit_kb);
        Ok(BudgetStatus {
            configured_mb: cfg.memory.budget_mb,
            effective_budget_kb: effective,
            cgroup_limit_kb,
            session_high_kb: pane_limit::configured_pane_max_kb(&cfg.memory, physical_kb)
                .unwrap_or(0),
            physical_kb,
            enabled: cfg.memory.enabled,
        })
    }

    /// Change the aggregate memory budget (`None` = auto) and make it LIVE:
    /// persist to config, re-derive against the CURRENT service cap (a
    /// `systemctl --user set-property` may have moved it under us), and flip
    /// the guardian's handle — all without a restart. Pane limits are
    /// separate and don't move with the budget. Returns the new truth.
    pub fn set_memory_budget(&self, mb: Option<u64>) -> anyhow::Result<BudgetStatus> {
        const MAX_BUDGET_MB: u64 = 1024 * 1024; // 1 TiB: only rejects nonsense
        if let Some(mb) = mb {
            if mb > MAX_BUDGET_MB {
                anyhow::bail!("budget {mb} MiB exceeds the sanity ceiling of {MAX_BUDGET_MB} MiB");
            }
        }
        // The file, not the startup copy: saving that back would undo any
        // setting edited since the daemon started.
        let mut cfg = self.store.load_config()?;
        cfg.memory.budget_mb = mb;
        self.store.save_config(&cfg)?;
        let status = self.get_memory_budget()?;
        self.store_effective_budget_kb(status.effective_budget_kb);
        Ok(status)
    }

    /// The effective live kind of a session. During pending rename cleanup it
    /// may intentionally be newer than the journal-owned persisted metadata.
    /// Consulted on Attach to apply the spec-§5 reconnect semantics.
    pub fn session_kind(&self, name: &str) -> Option<SessionKind> {
        let session = self.session(name);
        match session {
            Some(session) => self
                .effective_meta_for(name, &session)
                .ok()
                .flatten()
                .map(|m| m.kind),
            None => self.store.read_session(name).ok().flatten().map(|m| m.kind),
        }
    }

    /// Set or clear a session's friendly title without changing its identity.
    /// The returned info is the same daemon truth sent to watchers, which keeps
    /// the app's one-way flow intact (it never edits a title optimistically).
    pub fn set_title(&self, name: &str, title: Option<&str>) -> anyhow::Result<SessionInfo> {
        let title = Self::validate_title(title)?;
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let meta = self
            .effective_meta_for(name, &session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        // A display-only title is not session activity: preserve `updated` so
        // `amber attach`'s newest-session ordering does not change merely
        // because a user renamed a pane's label.
        let updated = SessionMeta { title, ..meta };
        self.store.write_session(&updated)?;
        self.session_infos()?
            .into_iter()
            .find(|info| info.name == name)
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished after title update"))
    }

    /// Mark a session protected (or clear it) so the automatic
    /// memory/host-pressure guardians never park it. A manual `Suspend`
    /// still applies; protection only blocks the automatic path. The flag
    /// persists in the session record, so it survives daemon restarts, and
    /// a rename carries it across (it lives in the renamed record).
    pub fn set_protected(&self, name: &str, protected: bool) -> anyhow::Result<SessionInfo> {
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let meta = self
            .effective_meta_for(name, &session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        // Protection is not session activity: preserve `updated` so
        // `amber attach`'s newest-session ordering does not change merely
        // because a user toggled a pane's protection.
        let updated = SessionMeta { protected, ..meta };
        self.store.write_session(&updated)?;
        self.session_infos()?
            .into_iter()
            .find(|info| info.name == name)
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished after protection update"))
    }

    /// The limit a pane should have, given the user's own choice for it if any.
    /// `None` when limits are off or this machine's memory size is unknown.
    fn wanted_limit_kb(&self, custom_mb: Option<u64>) -> Option<u64> {
        let physical_kb = crate::procinfo::total_memory_kb();
        let default =
            pane_limit::configured_pane_max_kb(&self.pane_limits.lock().unwrap().config, physical_kb)?;
        let Some(mb) = custom_mb else {
            return Some(default);
        };
        // The stored value may come from a machine with more memory.
        let largest = pane_limit::largest_pane_limit_kb(physical_kb?);
        Some(mb.saturating_mul(1024).max(pane_limit::MIN_EXPLICIT_KB).min(largest))
    }

    /// The limit the kernel is enforcing for a slot, 0 for none.
    fn pane_limit_in_force_kb(&self, slot: u32) -> u64 {
        self.pane_limits.lock().unwrap().in_force_kb.get(&slot).copied().unwrap_or(0)
    }

    /// Write a pane's limit into its freshly prepared group. A refused write
    /// never stops the pane: it runs without a limit and is shown that way.
    fn apply_pane_limit(&self, slot: u32, custom_mb: Option<u64>) {
        let limit_kb = self.wanted_limit_kb(custom_mb);
        let outcome = self.cgroups.set_workload_limit(slot, limit_kb);
        let failure = match &outcome {
            Ok(LimitOutcome::Applied | LimitOutcome::AppliedWithoutSwapCap) => None,
            Ok(LimitOutcome::Unavailable) => Some("this system has no memory.max".to_string()),
            Err(error) => Some(error.to_string()),
        };
        let report = {
            let mut limits = self.pane_limits.lock().unwrap();
            let in_force = if failure.is_none() { limit_kb.unwrap_or(0) } else { 0 };
            limits.in_force_kb.insert(slot, in_force);
            limits.waiting.remove(&slot);
            failure.filter(|_| {
                limit_kb.is_some()
                    && self.cgroups.workload_path(slot).is_some()
                    && !std::mem::replace(&mut limits.failure_reported, true)
            })
        };
        if let Some(reason) = report {
            self.record_recovery_event(
                "warning",
                "memory.limit_unavailable",
                None,
                format!("panes run without a memory limit: {reason}"),
                None,
            );
        }
    }

    /// Change one pane's hard memory limit (`None` = back to the default). It
    /// takes effect at once and is stored with the session, so it survives
    /// renames and restarts. Refused when it would kill something right away.
    pub fn set_pane_memory_limit(
        &self,
        name: &str,
        mb: Option<u64>,
    ) -> anyhow::Result<SessionInfo> {
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let meta = self
            .effective_meta_for(name, &session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        if self.cgroups.workload_path(meta.slot).is_none() {
            anyhow::bail!("memory limits are not available on this system");
        }
        let held_kb = self.cgroups.workload_held_kb(meta.slot)?.unwrap_or(0);
        if let Some(mb) = mb {
            let physical_kb = crate::procinfo::total_memory_kb()
                .ok_or_else(|| anyhow::anyhow!("could not read this machine's memory size"))?;
            pane_limit::validate_pane_limit_kb(mb.saturating_mul(1024), physical_kb, held_kb)?;
        }
        let Some(wanted_kb) = self.wanted_limit_kb(mb) else {
            anyhow::bail!("memory limits are turned off ([memory] pane_limit in config.toml)");
        };
        if wanted_kb < held_kb {
            return Err(pane_limit::LimitError::BelowCurrentUse { current_kb: held_kb }.into());
        }
        let (slot, previous_mb) = (meta.slot, meta.memory_limit_mb);
        self.apply_pane_limit(slot, mb);
        if self.pane_limit_in_force_kb(slot) != wanted_kb {
            self.apply_pane_limit(slot, previous_mb);
            anyhow::bail!("this system refused the memory limit");
        }
        // Not session activity: `updated` stays, as for protection.
        let updated = SessionMeta { memory_limit_mb: mb, ..meta };
        if let Err(error) = self.store.write_session(&updated) {
            self.apply_pane_limit(slot, previous_mb);
            return Err(error);
        }
        self.session_info(name)
    }

    pub fn session_info(&self, name: &str) -> anyhow::Result<SessionInfo> {
        self.session_infos()?
            .into_iter()
            .find(|info| info.name == name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))
    }

    /// Let a pane go on that was paused for lack of memory. `Ok(false)` when it
    /// wasn't, or someone else just did.
    fn thaw_paused(&self, slot: u32, session: &PtySession) -> std::io::Result<bool> {
        session.resume_with(|| self.cgroups.set_workload_frozen(slot, false).map(|_| ()))
    }

    /// Resume every paused pane, including any left behind by another daemon.
    pub fn thaw_all_workloads(&self) {
        for pane in self.guard_panes() {
            // `thaw_all` covers the ones that fail here.
            let _ = self.thaw_paused(pane.slot, &pane.session);
        }
        if let Err(error) = self.cgroups.thaw_all() {
            eprintln!("amber daemon: could not resume a paused pane: {error}");
        }
    }

    /// Resume whatever is paused in a pane without anyone knowing why.
    pub(crate) fn thaw_stray(&self, slot: u32) -> std::io::Result<()> {
        self.cgroups.set_workload_frozen(slot, false).map(|_| ())
    }

    pub(crate) fn pane_frozen(&self, slot: u32) -> bool {
        self.cgroups.workload_frozen(slot)
    }

    /// Do what the user chose for a pane that is paused for lack of memory.
    /// `since` is the pause they were looking at.
    pub fn resolve_pause(
        &self,
        name: &str,
        action: PauseAction,
        since: u64,
    ) -> anyhow::Result<()> {
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let not_paused = || anyhow::anyhow!("session is not paused: {name}");
        let Some((info, job)) = session.pause_choice() else { return Err(not_paused()) };
        if info.since != since {
            anyhow::bail!("session was paused again in the meantime: {name}");
        }
        let detail = match action {
            PauseAction::Freeze => {
                let meta = self.effective_meta_for(name, &session)?;
                if !meta.is_some_and(|meta| self.can_freeze(&meta)) {
                    anyhow::bail!("only an agent with a recorded conversation can be frozen");
                }
                self.suspend(name, SuspendOrigin::Manual)?;
                let detail = "manually suspended while paused for lack of memory";
                self.record_recovery_event("info", "session.suspended", Some(name), detail, None);
                return Ok(());
            }
            PauseAction::Continue => "continued by the user".to_string(),
            PauseAction::StopBiggestJob => {
                let (Some(job), Some(shown)) = (job, &info.biggest) else {
                    anyhow::bail!("there is no job to stop");
                };
                // It may have started something just before it was paused.
                let slot = self.effective_meta_for(name, &session)?.map(|meta| meta.slot);
                let pids = slot.map(|slot| self.pane_pids(slot)).unwrap_or_default();
                let members = crate::pane_jobs::sample(&pids);
                crate::pane_jobs::stop(&crate::pane_jobs::with_new_children(job, &members));
                let size = pane_limit::format_memory(shown.rss_kb);
                format!("continued after the user stopped {} ({size})", shown.label)
            }
        };
        let _transition = session.lock_suspend_transition();
        self.ensure_current_session(name, &session)?;
        let meta = self
            .effective_meta_for(name, &session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        if action == PauseAction::Continue {
            session.set_continued();
        }
        match self.thaw_paused(meta.slot, &session) {
            Ok(true) => {}
            // It went on by itself just now, which is what the user wanted.
            Ok(false) => return Ok(()),
            Err(error) => anyhow::bail!("could not resume {name}: {error}"),
        }
        self.record_recovery_event("info", "memory.resumed", Some(name), detail, None);
        Ok(())
    }

    /// Whether freezing would lose nothing: there is a conversation to resume.
    fn can_freeze(&self, meta: &SessionMeta) -> bool {
        let recorded = || self.store.read_claude(&meta.name).ok().flatten();
        meta.kind.is_agent() && recorded().is_some_and(|claude| !claude.session_id.is_empty())
    }

    /// Pick up edits to `[memory]` in the config file. A file that can't be
    /// read, such as one saved halfway, keeps the last good settings. Also
    /// gives panes that were still using too much their lower limit.
    pub(crate) fn reload_memory_settings(&self) {
        let stamp = self.store.config_stamp();
        let unchanged = {
            let mut limits = self.pane_limits.lock().unwrap();
            let unchanged = limits.config_stamp == stamp;
            limits.config_stamp = stamp;
            if unchanged && limits.waiting.is_empty() {
                return;
            }
            unchanged.then(|| limits.config.clone())
        };
        if let Some(config) = unchanged {
            return self.reapply_pane_limits(&config);
        }
        match self.store.load_config() {
            Ok(config) => {
                for line in self.store.unusable_memory_settings() {
                    eprintln!("amber daemon: warning: {line}");
                }
                self.reapply_pane_limits(&config.memory);
            }
            Err(error) => eprintln!("amber daemon: keeping the memory settings in use: {error}"),
        }
    }

    /// The `[memory]` settings in force.
    pub(crate) fn memory_settings(&self) -> MemoryConfig {
        self.pane_limits.lock().unwrap().config.clone()
    }

    /// See [`CgroupManager::location`].
    pub(crate) fn cgroup_location(&self) -> Option<(&Path, &Path)> {
        self.cgroups.location()
    }

    /// See [`CgroupManager::workload_usage_kb`].
    pub(crate) fn pane_usage_kb(&self, slot: u32) -> Option<(u64, u64)> {
        self.cgroups.workload_usage_kb(slot)
    }

    /// The control group number of a live pane.
    pub(crate) fn session_slot(&self, name: &str, session: &Arc<PtySession>) -> Option<u32> {
        self.effective_meta_for(name, session).ok().flatten().map(|meta| meta.slot)
    }

    /// Tell `amber run` that its agent is about to be ended on purpose. Every
    /// other program ignores this signal.
    pub(crate) fn announce_agent_end(&self, session: &PtySession) {
        #[cfg(unix)]
        if let Err(error) = Self::signal_supervisor("of this agent", session, libc::SIGURG) {
            eprintln!("amber daemon: ending an agent will look like a crash: {error}");
        }
        #[cfg(not(unix))]
        let _ = session;
    }

    /// Every live pane, for the memory guard threads.
    pub(crate) fn guard_panes(&self) -> Vec<PaneRef> {
        let sessions: Vec<_> = {
            let sessions = self.sessions.lock().unwrap();
            sessions.iter().map(|(name, session)| (name.clone(), Arc::clone(session))).collect()
        };
        sessions
            .into_iter()
            .filter(|(_, session)| session.is_alive())
            .filter_map(|(name, session)| {
                let meta = self.effective_meta_for(&name, &session).ok()??;
                let slot = meta.slot;
                let limit_kb = Some(self.pane_limit_in_force_kb(slot)).filter(|kb| *kb > 0);
                let can_freeze = self.can_freeze(&meta);
                let workload = self.cgroups.workload_path(slot);
                let protected = meta.protected;
                Some(PaneRef { slot, name, session, limit_kb, can_freeze, protected, workload })
            })
            .collect()
    }

    /// See [`CgroupManager::workload_held_kb`].
    pub(crate) fn pane_held_kb(&self, slot: u32) -> Option<u64> {
        self.cgroups.workload_held_kb(slot).ok().flatten()
    }

    /// See [`CgroupManager::workload_cpu_usec`].
    pub(crate) fn pane_cpu_usec(&self, slot: u32) -> Option<u64> {
        self.cgroups.workload_cpu_usec(slot)
    }

    /// Kills in a pane's workload so far, and how often its own limit was hit.
    pub(crate) fn pane_kills(&self, slot: u32) -> Option<(u64, u64)> {
        let kills = self.cgroups.workload_kills(slot).ok().flatten()?;
        Some((kills, self.cgroups.workload_limit_hits(slot).unwrap_or(0)))
    }

    /// Every process in a pane's workload.
    pub(crate) fn pane_pids(&self, slot: u32) -> Vec<u32> {
        self.cgroups.workload_pids(slot).unwrap_or_default()
    }

    /// Follow changed `[memory]` settings on every live pane. One that uses more
    /// than its new limit keeps the old one until it uses less: the kernel would
    /// kill something in it at once.
    pub fn reapply_pane_limits(&self, config: &MemoryConfig) {
        self.pane_limits.lock().unwrap().config = config.clone();
        let live: Vec<_> = {
            let sessions = self.sessions.lock().unwrap();
            sessions.iter().map(|(name, session)| (name.clone(), Arc::clone(session))).collect()
        };
        for (name, session) in live {
            let Ok(Some(meta)) = self.effective_meta_for(&name, &session) else { continue };
            if !self.waits_for_lower_limit(&name, &meta) {
                self.apply_pane_limit(meta.slot, meta.memory_limit_mb);
            }
        }
    }

    fn waits_for_lower_limit(&self, name: &str, meta: &SessionMeta) -> bool {
        let slot = meta.slot;
        let Some(wanted_kb) = self.wanted_limit_kb(meta.memory_limit_mb) else { return false };
        let old_kb = self.pane_limit_in_force_kb(slot);
        let held_kb = self.pane_held_kb(slot).unwrap_or(0);
        if held_kb <= wanted_kb || (old_kb > 0 && old_kb <= wanted_kb) {
            return false;
        }
        if self.pane_limits.lock().unwrap().waiting.insert(slot) {
            let old = match old_kb {
                0 => "goes on without a limit".to_string(),
                kb => format!("keeps its limit of {}", pane_limit::format_memory(kb)),
            };
            let detail = format!(
                "{old} for now: it uses {}, more than the new limit of {}",
                pane_limit::format_memory(held_kb),
                pane_limit::format_memory(wanted_kb),
            );
            self.record_recovery_event("warning", "memory.limit_waiting", Some(name), detail, None);
        }
        true
    }

    /// Record an agent session's supervision phase (from `ReportRunState`).
    /// Errors — surfaced to the client as an `Error` reply — if the session is
    /// unknown, is not an agent session, or `state` is not one of the four
    /// allowed values.
    ///
    /// The phase strings stay spelled `claude*` for every agent: they name the
    /// supervision phase, not the binary, and grok's supervisor reports the
    /// same four. Minting `grok-*` variants would mean new vocabulary here, in
    /// the app's kind-dot, and in the tab label for no behaviour gain.
    pub fn set_run_state(&self, name: &str, state: &str) -> anyhow::Result<()> {
        self.set_run_state_report(name, state, 0).map(|_| ())
    }

    /// Apply an ordered supervisor report. A stale or duplicate sequence is
    /// successfully acknowledged but does not overwrite newer state. Legacy
    /// sequence-zero reporters remain supported until a versioned report has
    /// established authority for this live supervisor.
    pub fn set_run_state_report(&self, name: &str, state: &str, seq: u64) -> anyhow::Result<bool> {
        // "suspended" (Slice 3): the agent parked by a freeze grace — child
        // killed to free RAM, pty held idle, resumable.
        if !matches!(
            state,
            "claude" | "claude-retrying" | "shell-fallback" | "suspended" | "suspend-failed"
        ) {
            anyhow::bail!("invalid run_state: {state}");
        }
        let sess = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let _transition = sess.lock_suspend_transition();
        let is_agent = self
            .effective_meta_for(name, &sess)
            .ok()
            .flatten()
            .map(|m| m.kind.is_agent())
            .unwrap_or(false);
        if !is_agent {
            anyhow::bail!("run_state applies only to agent sessions: {name}");
        }
        let current = sess.run_state_seq();
        if (seq == 0 && current > 0) || (seq > 0 && seq <= current) {
            return Ok(false);
        }
        // A renamed parked session inherits its suspension before the replacement
        // supervisor has confirmed it parked its child. A terminal fallback at
        // that point means there is nothing left to resume, so release the
        // inherited gate instead of leaving input blocked forever. `suspend-failed`
        // is the same reconciliation for a live cgroup reclaim failure.
        let release_suspension = state == "suspend-failed"
            || (state == "shell-fallback" && !sess.initial_suspend_ready());
        let projected_state = if state == "suspend-failed" {
            "claude"
        } else {
            state
        };
        let previous_state = sess.run_state();
        sess.set_run_state(Some(projected_state.to_string()));
        // Phase boundary (P1): the child phase behind this pty just
        // changed (agent parked, fallback shell spawned, replacement
        // agent starting). Bytes still queued for the OLD phase must
        // not cross into the new reader — cancel the suffix in place.
        // The queue stays open, so future input on the continuing pty
        // (fallback shell, resumed agent) flows normally. The first
        // report of a fresh spawn (no previous phase) cancels nothing:
        // there is no established phase whose suffix could leak, and
        // input typed at spawn must not be eaten by its own report.
        // `suspend-failed` projects to the same `claude` phase, so a
        // failed park (child never stopped) cancels nothing either.
        if previous_state.is_some()
            && previous_state.as_deref() != Some(projected_state)
        {
            sess.cancel_pending_input("supervisor phase changed");
        }
        if seq > 0 {
            sess.set_run_state_seq(seq);
        }
        if state == "suspended" {
            sess.mark_initial_suspend_ready();
            // A second suspend can race a failed reclaim after the daemon has
            // already rolled back its origin. If that later request succeeds,
            // keep the parked workload recoverable. Manual is conservative:
            // focus must never wake work the user may have explicitly parked.
            if sess.suspend_origin() == SuspendOrigin::None {
                let _ = sess.claim_suspend(SuspendOrigin::Manual);
            }
            if sess.take_pending_resume() {
                let was_manual = sess.suspend_origin() == SuspendOrigin::Manual;
                if let Err(error) = self.resume_supervisor(name, &sess) {
                    sess.restore_pending_resume();
                    return Err(error);
                }
                sess.clear_suspend_origin();
                sess.set_memory_suspend_started_ms(0);
                if was_manual {
                    self.persist_user_suspended(name, false);
                }
            }
        } else if release_suspension {
            sess.mark_initial_suspend_ready();
            let _ = sess.take_pending_resume();
            sess.clear_suspend_origin();
            sess.set_memory_suspend_started_ms(0);
        }
        Ok(true)
    }

    #[cfg(unix)]
    fn signal_supervisor(name: &str, session: &PtySession, signal: i32) -> anyhow::Result<()> {
        let pid = session
            .pid()
            .ok_or_else(|| anyhow::anyhow!("session {name} has no child pid"))?;
        // SAFETY: kill(2) with our own child's pid and a fixed valid signal;
        // failure is reported via errno, never UB.
        let rc = unsafe { nix::libc::kill(pid as nix::libc::pid_t, signal) };
        if rc != 0 {
            anyhow::bail!(
                "failed to signal session {name}: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    /// Fail-fast drain gate for every suspend path (P1). Callers hold
    /// the session transition guard, so admission is closed for the
    /// whole check: bytes admitted before the guard was taken are
    /// either already in the child (outstanding is zero) or the
    /// suspend is refused here — visibly, and before any claim or
    /// persisted write — instead of letting its queued suffix cross
    /// the freeze into a replacement child. This never waits: waiting
    /// under the transition guard would reopen the window between the
    /// final liveness/foreground/recency/protection check and the
    /// supervisor signal in which the child can exit (and its pid be
    /// recycled) while the stale pid is signalled anyway. Callers
    /// re-run this gate immediately before signalling as well, so a
    /// queue that could not have grown in between is still proved
    /// empty at the signal boundary.
    fn ensure_input_drained_for_suspend(
        &self,
        name: &str,
        session: &PtySession,
    ) -> anyhow::Result<()> {
        let outstanding = session.input_outstanding_bytes();
        if outstanding == 0 {
            return Ok(());
        }
        anyhow::bail!(
            "cannot suspend session {name}: {outstanding} queued input bytes have not drained"
        )
    }

    fn suspend_supervisor(&self, name: &str, session: &PtySession) -> anyhow::Result<()> {
        #[cfg(unix)]
        Self::signal_supervisor(name, session, nix::libc::SIGUSR1)?;
        #[cfg(not(unix))]
        self.send_supervisor_command(name, true)?;
        // A paused pane is no longer just paused. Its group stays that way
        // until the supervisor has emptied it, so that nothing grows meanwhile.
        let _ = session.resume_with(|| Ok(()));
        Ok(())
    }

    fn resume_supervisor(&self, name: &str, session: &PtySession) -> anyhow::Result<()> {
        #[cfg(unix)] return Self::signal_supervisor(name, session, nix::libc::SIGUSR2);
        #[cfg(not(unix))]
        {
            let _ = session;
            self.send_supervisor_command(name, false)
        }
    }

    #[cfg(not(unix))]
    fn send_supervisor_command(&self, name: &str, suspend: bool) -> anyhow::Result<()> {
        self.supervisors
            .lock()
            .unwrap()
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("supervisor control is not connected for session {name}"))?
            .send(suspend)
            .map_err(|_| anyhow::anyhow!("supervisor control disconnected for session {name}"))
    }

    pub fn suspend(&self, name: &str, origin: SuspendOrigin) -> anyhow::Result<()> {
        if origin == SuspendOrigin::None {
            anyhow::bail!("invalid suspend origin for session {name}");
        }
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let _transition = session.lock_suspend_transition();
        self.ensure_current_session(name, &session)?;
        let meta = self
            .effective_meta_for(name, &session)?
            .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
        if !meta.kind.is_agent() {
            anyhow::bail!("suspend applies only to agent sessions: {name}");
        }

        let state = session.run_state();
        if matches!(state.as_deref(), Some("claude-retrying" | "shell-fallback")) {
            anyhow::bail!(
                "cannot suspend session {name} while it is {}",
                state.unwrap()
            );
        }
        if !matches!(state.as_deref(), Some("claude" | "suspended")) {
            anyhow::bail!("cannot suspend session {name} without a running agent");
        }

        let current = session.suspend_origin();
        // Signal identity captured while the session is proved current
        // and alive above. The pre-signal recheck compares against it
        // so a child that exits (and whose pid is recycled) during the
        // claim/persist delay is refused instead of signalling the
        // stale pid.
        let signal_pid = session.pid();
        let signal_pid_start = signal_pid.and_then(crate::procinfo::process_start_time);
        // Pre-signal revalidation for the manual path: live identity,
        // agent kind, running phase, this call's origin claim and an
        // empty input queue, with volatile liveness/identity checks
        // last, directly before the signal. Manual suspend keeps its
        // own semantics — protection, foreground and recency do not
        // gate an explicit user freeze — so they are not rechecked
        // here. Any failure leaves the pre-call origin untouched
        // (callers restore their claim and persisted flag).
        let revalidate_before_signal = |expected_origin: SuspendOrigin| -> anyhow::Result<()> {
            self.ensure_current_session(name, &session)?;
            let meta = self
                .effective_meta_for(name, &session)?
                .ok_or_else(|| anyhow::anyhow!("session {name} vanished from the store"))?;
            if !meta.kind.is_agent() {
                anyhow::bail!("suspend applies only to agent sessions: {name}");
            }
            if session.run_state().as_deref() != Some("claude") {
                anyhow::bail!("session {name} no longer has a running agent");
            }
            if session.suspend_origin() != expected_origin {
                anyhow::bail!("session {name} is already suspended by {:?}", session.suspend_origin());
            }
            self.ensure_input_drained_for_suspend(name, &session)?;
            if !session.is_alive() {
                anyhow::bail!("session {name} no longer has a running agent");
            }
            let pid = session.pid();
            if pid != signal_pid
                || (signal_pid_start.is_some()
                    && signal_pid_start != pid.and_then(crate::procinfo::process_start_time))
            {
                anyhow::bail!("session {name} changed incarnation since selection");
            }
            Ok(())
        };
        if current == SuspendOrigin::Manual && origin == SuspendOrigin::Manual {
            if state.as_deref() == Some("suspended") {
                self.persist_user_suspended(name, true);
                return Ok(());
            }
            // Re-signalling an in-flight manual freeze obeys the same
            // fail-fast drain gate and pre-signal revalidation as the
            // initial claim (P1): refuse before signalling while bytes
            // are queued, with the existing Manual origin untouched.
            self.ensure_input_drained_for_suspend(name, &session)?;
            revalidate_before_signal(SuspendOrigin::Manual)?;
            return self.suspend_supervisor(name, &session);
        }
        if current != SuspendOrigin::None
            && !(current == SuspendOrigin::Pressure && origin == SuspendOrigin::Manual)
        {
            anyhow::bail!("session {name} is already suspended by {current:?}");
        }
        if current == SuspendOrigin::None && state.as_deref() != Some("claude") {
            anyhow::bail!("cannot newly suspend session {name} while it is suspended");
        }
        // Taking over an already-parked pressure suspend needs no
        // drain gate: admission was closed by the Pressure claim and
        // the supervisor has confirmed the parked phase, so no byte
        // can be queued awaiting this transition. Every other path
        // fails fast here — before the claim and before any persisted
        // write — while accepted bytes are still queued or in flight.
        // The queue is untouched on refusal, so future input still
        // flows to the live agent.
        let takeover_suspended = current == SuspendOrigin::Pressure
            && origin == SuspendOrigin::Manual
            && state.as_deref() == Some("suspended");
        if !takeover_suspended {
            self.ensure_input_drained_for_suspend(name, &session)?;
        }

        let previous = session.claim_suspend(origin).map_err(|existing| {
            anyhow::anyhow!("session {name} is already suspended by {existing:?}")
        })?;
        let previous_started = session.memory_suspend_started_ms();
        match origin {
            SuspendOrigin::Pressure => {
                session.set_memory_suspend_started_ms(crate::pty::monotonic_ms().max(1));
            }
            SuspendOrigin::Manual => session.set_memory_suspend_started_ms(0),
            SuspendOrigin::None => unreachable!(),
        }

        if origin == SuspendOrigin::Manual {
            self.persist_user_suspended(name, true);
        }
        if previous == SuspendOrigin::Pressure && state.as_deref() == Some("suspended") {
            return Ok(());
        }
        // The claim and the persisted write above are a delay after
        // the entry checks: re-prove live identity and eligibility
        // immediately before signalling. On failure restore the
        // claim, the started stamp and the persisted flag — no stale
        // signal, no claim or write left behind.
        if let Err(error) = revalidate_before_signal(origin) {
            session.restore_suspend_origin(origin, previous);
            session.set_memory_suspend_started_ms(previous_started);
            if origin == SuspendOrigin::Manual {
                self.persist_user_suspended(name, false);
            }
            return Err(error);
        }
        if let Err(error) = self.suspend_supervisor(name, &session) {
            session.restore_suspend_origin(origin, previous);
            session.set_memory_suspend_started_ms(previous_started);
            if origin == SuspendOrigin::Manual {
                self.persist_user_suspended(name, false);
            }
            return Err(error);
        }
        Ok(())
    }

    fn resume_locked(
        &self,
        name: &str,
        session: &Arc<PtySession>,
        cause: ResumeCause,
    ) -> anyhow::Result<bool> {
        let origin = session.suspend_origin();
        let eligible = match cause {
            ResumeCause::Manual => origin != SuspendOrigin::None,
            ResumeCause::Focus => origin == SuspendOrigin::Pressure,
        };
        if !eligible {
            return Ok(false);
        }
        let is_agent = self
            .effective_meta_for(name, session)?
            .map(|meta| meta.kind.is_agent())
            .unwrap_or(false);
        if !is_agent {
            anyhow::bail!("resume applies only to agent sessions: {name}");
        }
        if !session.initial_suspend_ready() || session.run_state().as_deref() != Some("suspended") {
            session.queue_pending_resume();
            return Ok(true);
        }
        self.resume_supervisor(name, session)?;
        let was_manual = origin == SuspendOrigin::Manual;
        session.clear_suspend_origin();
        session.set_memory_suspend_started_ms(0);
        if was_manual {
            self.persist_user_suspended(name, false);
        }
        Ok(true)
    }

    fn resume_for_focus_locked(
        &self,
        name: &str,
        session: &Arc<PtySession>,
    ) -> anyhow::Result<bool> {
        self.resume_locked(name, session, ResumeCause::Focus)
    }

    pub fn resume(&self, name: &str, cause: ResumeCause) -> anyhow::Result<bool> {
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let _transition = session.lock_suspend_transition();
        self.ensure_current_session(name, &session)?;
        session.mark_user_activity();
        self.resume_locked(name, &session, cause)
    }

    pub fn focus_session(&self, name: &str) -> anyhow::Result<bool> {
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let foreground_changed;
        let result;
        {
            let _transition = session.lock_suspend_transition();
            self.ensure_current_session(name, &session)?;
            foreground_changed = self.set_foreground_locked(name, &session)?;
            session.mark_user_activity();
            result = self.resume_for_focus_locked(name, &session);
        }
        if foreground_changed {
            self.reconcile_cpu_weights();
        }
        result
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    /// Search retained rings one pane at a time. The session-table lock is
    /// held only while cloning Arcs; each ring is copied with that lock
    /// released, scanned, and dropped before the next ring is captured, so a
    /// search over many panes holds one ring (plus its sanitized text) in
    /// memory instead of every ring at once.
    pub fn search_scrollback(
        &self,
        query: &str,
        names: &[String],
        limit: u16,
    ) -> anyhow::Result<Vec<SearchResult>> {
        Ok(self.search_scrollback_cancellable(query, names, limit, &|| false)?.unwrap_or_default())
    }

    pub fn search_scrollback_cancellable(
        &self,
        query: &str,
        names: &[String],
        limit: u16,
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<Option<Vec<SearchResult>>> {
        // Reject bad requests and normalize the needle/limit exactly once,
        // before copying a single retained ring.
        let prepared = crate::search::prepare_search(query, limit)?;
        let wanted: HashSet<&str> = names.iter().map(String::as_str).collect();
        // Cheap snapshot of matching handles, sorted by name: only Arcs are
        // cloned here, never ring bytes. Results therefore come back in name
        // order regardless of the session table's iteration order or the
        // order of `names`.
        let mut handles: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| wanted.is_empty() || wanted.contains(name.as_str()))
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        handles.sort_by(|a, b| a.0.cmp(&b.0));
        let mut results = Vec::new();
        for (name, session) in &handles {
            // Stop at the limit without capturing later rings, and check
            // cancellation between rings before capturing the next one.
            if results.len() >= prepared.limit() {
                break;
            }
            if cancelled() {
                return Ok(None);
            }
            // Per-pane snapshot semantics: this pane's ring is captured only
            // when its turn arrives, so output appended while earlier panes
            // were scanning is visible here, while earlier panes never see
            // later writes. The copy and its sanitized scratch are released
            // before the next pane is captured.
            let bytes = session.scrollback();
            let cancelled_ring = crate::search::search_ring_cancellable(
                name,
                &bytes,
                &prepared,
                cancelled,
                &mut results,
            );
            drop(bytes);
            if cancelled_ring {
                return Ok(None);
            }
        }
        Ok(Some(results))
    }

    /// Branch of `cwd`, cached and revalidated by a single `stat`. Display
    /// metadata: every failure is `None`, never an error, and it must never
    /// make a control gesture fail.
    fn branch_for(&self, cwd: &Path) -> Option<String> {
        let stat = |path: &Path| {
            std::fs::metadata(path)
                .ok()
                .map(|meta| (meta.modified().ok(), meta.len()))
        };
        let mut cache = self.branch_cache.lock().unwrap();
        if let Some(entry) = cache.get(cwd) {
            match &entry.head {
                // A repository we already found: trust the answer while the
                // governing HEAD is byte-identical.
                Some(head) => {
                    if let Some((mtime, len)) = stat(head) {
                        if mtime == entry.mtime && len == entry.len {
                            return entry.branch.clone();
                        }
                    }
                }
                // Not a repository last time we looked.
                None if entry.probed.elapsed() < BRANCH_NEGATIVE_TTL => return None,
                None => {}
            }
        }

        let head = amber_core::git::head_path(cwd);
        let (mtime, len, branch) = match head.as_deref() {
            Some(path) => {
                let (mtime, len) = stat(path).unwrap_or((None, 0));
                let branch = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|contents| amber_core::git::parse_head(&contents));
                (mtime, len, branch)
            }
            None => (None, 0, None),
        };
        cache.insert(
            cwd.to_path_buf(),
            BranchEntry { head, mtime, len, branch: branch.clone(), probed: std::time::Instant::now() },
        );
        branch
    }

    /// One [`SessionInfo`] per live session, joining the live table (existence
    /// + liveness) with the persisted metadata (cwd/kind). Sorted by name.
    pub fn session_infos(&self) -> anyhow::Result<Vec<SessionInfo>> {
        let sessions: HashMap<String, Arc<PtySession>> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        let limits = self.pane_limits.lock().unwrap().in_force_kb.clone();
        let mut infos: Vec<SessionInfo> = self
            .store
            .list_sessions()?
            .into_iter()
            .filter_map(|persisted| {
                let sess = sessions.get(&persisted.name)?;
                let meta = self
                    .deferred_meta_for(&persisted.name, sess)
                    .unwrap_or(persisted);
                Some(SessionInfo {
                    name: meta.name.clone(),
                    cwd: meta.cwd.to_string_lossy().into_owned(),
                    kind: meta.kind.as_str().to_string(),
                    alive: sess.is_alive(),
                    updated: meta.updated,
                    branch: self.branch_for(&meta.cwd),
                    title: Self::safe_title(&meta),
                    run_state: match (sess.run_state(), sess.suspend_origin()) {
                        (Some(state), SuspendOrigin::Pressure) if state == "suspended" => {
                            Some("resource-suspended".to_string())
                        }
                        (state, _) => state,
                    },
                    claude_id: self
                        .store
                        .read_claude(&meta.name)
                        .ok()
                        .flatten()
                        .map(|c| c.session_id),
                    cols: sess.size().map(|(_, c)| c).unwrap_or(0),
                    rows: sess.size().map(|(r, _)| r).unwrap_or(0),
                    slot: meta.slot,
                    protected: meta.protected,
                    memory_limit_kb: limits.get(&meta.slot).copied().unwrap_or(0),
                    memory_limit_custom: meta.memory_limit_mb.is_some(),
                    paused: sess.pause_info(),
                })
            })
            .collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(infos)
    }

    /// Bind `bytes` to the exact current incarnation of `name` and admit
    /// them to its bounded input FIFO (P1). The transition guard is held
    /// only for validation + admission — the blocking pty write happens
    /// on the queue's own worker, outside every shared lock, so a child
    /// that stops reading stalls neither this caller nor freeze /
    /// rename / kill contending for the transition afterwards.
    ///
    /// Ordering against lifecycle transitions is structural:
    /// - freeze (`suspend`) claims its origin under the same transition
    ///   guard and drains-or-refuses before signalling, so bytes
    ///   admitted before the claim land in the current phase or the
    ///   freeze is refused; admission after the claim rejects here
    ///   (manual always, pressure until a focus-resume clears it),
    ///   before any byte is accepted;
    /// - a supervisor phase change (suspended / shell fallback /
    ///   replacement child) cancels the queued suffix in place via
    ///   `cancel_pending_input`, keeping the queue open for future
    ///   input on the continuing pty;
    /// - agent rename / remove / reap kill this incarnation under the
    ///   transition guard, which closes its FIFO; bytes admitted just
    ///   before die with it (pending cancelled and reported) and can
    ///   never cross into the fresh session that reuses the name;
    /// - shell rename keeps the same incarnation, so its FIFO correctly
    ///   keeps delivering to the same child.
    ///
    /// Rejection (no such session, manually suspended, queue full,
    /// queue closed) is an explicit error and guarantees no byte of the
    /// frame was accepted.
    pub fn admit_input(
        &self,
        name: &str,
        bytes: &[u8],
    ) -> anyhow::Result<crate::input_queue::Ticket> {
        let session = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        let foreground_changed;
        let result;
        {
            let _transition = session.lock_suspend_transition();
            self.ensure_current_session(name, &session)?;
            foreground_changed = self.set_foreground_locked(name, &session)?;
            session.mark_user_activity();
            result = (|| {
                self.resume_for_focus_locked(name, &session)?;
                // Admission gate (P1): after the focus-resume attempt
                // above, ANY remaining suspend origin refuses input
                // explicitly. Manual never admits. Pressure admits
                // only by resuming first (origin cleared inside
                // `resume_for_focus_locked`); while a pressure park
                // is still pending — supervisor has not confirmed
                // `suspended` yet, or the initial suspend is not
                // ready — the bytes would cross the freeze into the
                // next phase, so they are refused whole, never queued.
                if session.is_paused() {
                    anyhow::bail!("session is paused: the machine is low on memory");
                }
                match session.suspend_origin() {
                    SuspendOrigin::Manual => {
                        anyhow::bail!("session is manually suspended: {name}")
                    }
                    SuspendOrigin::Pressure => anyhow::bail!(
                        "session {name} is suspended; input refused during suspend transition"
                    ),
                    SuspendOrigin::None => session.enqueue_input(bytes),
                }
            })();
        }
        if foreground_changed {
            self.reconcile_cpu_weights();
        }
        result
    }

    /// Synchronous write: admit, then wait for the frame's honest
    /// outcome. Preserves the historical completed-write contract for
    /// callers that require it; the wait happens with no lock held, on
    /// this thread only. Partial/cancelled delivery is an explicit
    /// error — never a silent retry.
    pub fn write(&self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let ticket = self.admit_input(name, bytes)?;
        use crate::input_queue::TicketOutcome;
        match ticket.wait() {
            TicketOutcome::Written => Ok(()),
            TicketOutcome::Failed(error) => {
                anyhow::bail!("input write failed for session {name}: {error}")
            }
            TicketOutcome::Partial { written, error } => anyhow::bail!(
                "input write for session {name} partially delivered ({written} of {} bytes): {error}",
                bytes.len()
            ),
            TicketOutcome::Cancelled => {
                anyhow::bail!("input for session {name} cancelled before delivery")
            }
            TicketOutcome::Pending => {
                unreachable!("wait() returns only terminal outcomes")
            }
        }
    }

    pub fn resize(&self, name: &str, rows: u16, cols: u16) -> anyhow::Result<()> {
        let sess = self
            .session(name)
            .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
        // Serialize against admission and lifecycle transitions (P1):
        // the resize lands on the exact incarnation current under the
        // transition guard, never on a handle a rename/kill is about
        // to swap out from under the name. The ioctl itself is short;
        // queued input is NOT drained for a resize (the queue worker
        // owns ordering of the byte stream, a resize is not bytes).
        let _transition = sess.lock_suspend_transition();
        self.ensure_current_session(name, &sess)?;
        sess.resize(rows, cols)
    }

    /// Remove sessions whose child has exited ("child exits -> session
    /// ends", spec §6.1), deleting their persisted artifacts so they are not
    /// respawned on the next daemon start. Returns the reaped names.
    pub fn reap(&self) -> anyhow::Result<Vec<String>> {
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        let dead: Vec<(String, Arc<PtySession>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, session)| !session.is_alive())
            .map(|(name, session)| (name.clone(), Arc::clone(session)))
            .collect();
        let mut reaped = Vec::new();
        for (name, session) in dead {
            let exit_code = session.exit_code();
            let result = (|| -> anyhow::Result<()> {
                let _transition = session.lock_suspend_transition();
                let meta = self
                    .effective_meta_for(&name, &session)?
                    .ok_or_else(|| anyhow::anyhow!("dead session {name} has no metadata"))?;
                self.stop_session_locked(meta.slot, Some(&session))?;
                self.store.remove_session(&name)?;
                self.sessions.lock().unwrap().remove(&name);
                self.clear_foreground_slot(meta.slot);
                Ok(())
            })();
            match result {
                Ok(()) => {
                    self.clear_persist_state(&name);
                    self.record_recovery_event(
                        "warning", "session.exited", Some(&name),
                        "session child exited and was reaped", exit_code,
                    );
                    reaped.push(name);
                }
                Err(error) => {
                    eprintln!("amber daemon: could not reap session {name}: {error}");
                }
            }
        }
        if !reaped.is_empty() {
            self.reconcile_cpu_weights();
        }
        Ok(reaped)
    }

    /// Rename a session — the daemon-side half of a cross-tab pane move (the
    /// tab lives in the session name, core rule #2, so a move IS a rename).
    /// Returns the renamed session's fresh [`SessionInfo`].
    ///
    /// A **shell** moves in place: same pty, same child, same scrollback — only
    /// the key and the store files change. Its already-running shell keeps a now
    /// stale `AMBER_SESSION` env; that only matters to a claude the user starts
    /// BY HAND inside it (its SessionStart hook records under the old name until
    /// the shell restarts) — accepted edge case.
    ///
    /// A **claude** session is respawned under the new name: its supervisor is
    /// env-bound to its name (`amber run <name>`, fixed at spawn), so the child
    /// is killed and re-spawned via the normal restore path. The migrated
    /// `claude/<to>.json` makes it `--resume` the SAME conversation; claude is a
    /// full-screen TUI, so the redraw is the only visible cost.
    ///
    pub fn rename(&self, from: &str, to: &str) -> anyhow::Result<SessionInfo> {
        Self::validate_name(to)?;
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        if self.sessions.lock().unwrap().contains_key(to) || self.store.read_session(to)?.is_some()
        {
            anyhow::bail!("session already exists: {to}");
        }
        let sess = self
            .sessions
            .lock()
            .unwrap()
            .get(from)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no such session: {from}"))?;
        let old_meta = self
            .effective_meta_for(from, &sess)?
            .ok_or_else(|| anyhow::anyhow!("session {from} vanished from the store"))?;
        let size = sess.size();
        let _transition = old_meta
            .kind
            .is_agent()
            .then(|| sess.lock_suspend_transition());
        let suspension = (sess.suspend_origin() != SuspendOrigin::None)
            .then(|| (sess.suspend_origin(), sess.memory_suspend_started_ms()));

        // If this fails the pane still says that it is paused.
        let _ = self.thaw_paused(old_meta.slot, &sess);
        if old_meta.kind.is_agent() {
            self.stop_session_locked(old_meta.slot, Some(&sess))?;
        }
        if let Err(error) = self.store.rename_session(from, to) {
            if old_meta.kind.is_agent() {
                let rollback =
                    self.rollback_agent_rename(from, to, &old_meta, size, suspension, false);
                drop(_transition);
                self.reconcile_cpu_weights();
                if let Err(rollback) = rollback {
                    anyhow::bail!("{error}; rename rollback failed: {rollback}");
                }
            }
            return Err(error);
        }

        let meta = SessionMeta {
            name: to.to_string(),
            ..old_meta.clone()
        };
        let sess = if meta.kind.is_agent() {
            // The respawned handle is a new incarnation: drop both names'
            // saved stamps BEFORE the restore, which re-seeds `to` from
            // the exact durable scrollback it loads (when it can).
            self.clear_persist_state(from);
            self.clear_persist_state(to);
            let fresh = match self
                .cgroups
                .prepare_session(meta.slot)
                .map_err(anyhow::Error::from)
                .and_then(|_| {
                    self.apply_pane_limit(meta.slot, meta.memory_limit_mb);
                    self.restore_one_with_suspension(&meta, suspension)
                })
            {
                Ok(fresh) => fresh,
                Err(error) => {
                    let rollback =
                        self.rollback_agent_rename(from, to, &old_meta, size, suspension, true);
                    drop(_transition);
                    self.reconcile_cpu_weights();
                    if let Err(rollback) = rollback {
                        anyhow::bail!("{error}; rename rollback failed: {rollback}");
                    }
                    return Err(error);
                }
            };
            if let Some((rows, cols)) = size {
                let _ = fresh.resize(rows, cols);
            }
            fresh
        } else {
            // Only the name baked into the activity hook's closure is stale.
            if let Some(watchers) = &self.watchers {
                let watchers = Arc::clone(watchers);
                let name = to.to_string();
                sess.set_activity_hook(Box::new(move || {
                    watchers.broadcast(&ControlMsg::Activity { name: name.clone() });
                }));
            }
            Arc::clone(&sess)
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            sessions.remove(from);
            sessions.insert(to.to_string(), Arc::clone(&sess));
        }
        // Identity-bound persist state followed the OLD name/handle. For a
        // shell rename the ring survives but the stamp is keyed to the old
        // name (the moved file will be rewritten once under `to` — safe);
        // for an agent rename the restore already re-seeded `to` from the
        // durable bytes it loaded, so only `from` is cleared here.
        self.clear_persist_state(from);
        if !meta.kind.is_agent() {
            self.clear_persist_state(to);
        }
        drop(_transition);
        self.reconcile_cpu_weights();
        let title = Self::safe_title(&meta);

        Ok(SessionInfo {
            name: meta.name,
            cwd: meta.cwd.to_string_lossy().into_owned(),
            kind: meta.kind.as_str().to_string(),
            alive: sess.is_alive(),
            updated: meta.updated,
            branch: self.branch_for(&meta.cwd),
            title,
            run_state: sess.run_state(),
            claude_id: self
                .store
                .read_claude(to)
                .ok()
                .flatten()
                .map(|c| c.session_id),
            cols: sess.size().map(|(_, c)| c).unwrap_or(0),
            rows: sess.size().map(|(r, _)| r).unwrap_or(0),
            // A rename carries the slot across unchanged (spec §2): the slot
            // keys off the session, not its name.
            slot: meta.slot,
            protected: meta.protected,
            memory_limit_kb: self.pane_limit_in_force_kb(meta.slot),
            memory_limit_custom: meta.memory_limit_mb.is_some(),
            paused: sess.pause_info(),
        })
    }

    /// Kill and forget a session, removing its persisted artifacts.
    pub fn remove(&self, name: &str) -> anyhow::Result<()> {
        // Held across the whole removal so a snapshot that is mid-write cannot
        // recreate the artifacts this is deleting (lock order: maintenance
        // before sessions, matching `snapshot_inner`).
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        let sess = self.sessions.lock().unwrap().get(name).cloned();
        let meta = match &sess {
            Some(session) => self.effective_meta_for(name, session)?,
            None => self.store.read_session(name)?,
        };
        // Archive before the child stops and before artifacts are deleted. A
        // journal failure leaves the live session untouched so the user can
        // retry. An in-memory orphan with no metadata is killed without a
        // history row — there is nothing honest to reopen.
        if let Some(ref meta) = meta {
            self.archive_removed(meta)?;
        }
        {
            let _transition = sess
                .as_ref()
                .map(|session| session.lock_suspend_transition());
            if let Some(ref meta) = meta {
                self.stop_session_locked(meta.slot, sess.as_ref())?;
            } else if let Some(sess) = &sess {
                sess.kill()?;
                if !sess.wait_for_exit(CHILD_EXIT_TIMEOUT) {
                    anyhow::bail!("session child {name} did not exit after termination");
                }
            }
            self.store.remove_session(name)?;
            self.sessions.lock().unwrap().remove(name);
            if let Some(ref meta) = meta {
                self.clear_foreground_slot(meta.slot);
            }
        }
        // Removal succeeded: discard the dead incarnation's stamp/clocks so
        // a later session reusing this name cannot inherit its saved
        // verdict (the epoch in the stamp would not match anyway — this
        // keeps the maps from carrying a corpse either way).
        self.clear_persist_state(name);
        self.reconcile_cpu_weights();
        Ok(())
    }

    fn archive_removed(&self, meta: &SessionMeta) -> anyhow::Result<()> {
        let recording = if meta.kind.is_agent() {
            self.store.read_claude(&meta.name)?
        } else {
            None
        };
        let mut bytes = [0u8; 16];
        crate::platform::random_bytes(&mut bytes)?;
        let id = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let (session_id, session_file, agent_kind) = match recording {
            Some(recording) => (
                usable_resume_id(&recording.session_id),
                usable_session_file(recording.session_file),
                recording.agent_kind,
            ),
            None => (None, None, None),
        };
        let record = ClosedSession {
            id,
            closed_at: Self::now(),
            name: meta.name.clone(),
            cwd: meta.cwd.clone(),
            kind: meta.kind,
            title: Self::validate_title(meta.title.as_deref()).unwrap_or(None),
            session_id,
            session_file,
            agent_kind,
        };
        self.store.archive_closed(&record)
    }

    /// Rows whose original name is still a live or stored session stay hidden.
    /// That covers the crash window after a successful archive and a failed
    /// delete: the pane is still there, so history must not offer a duplicate.
    pub fn list_closed(&self) -> anyhow::Result<Vec<ClosedSessionInfo>> {
        let stored = self.store.list_sessions()?;
        let live: HashSet<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        Ok(self
            .store
            .list_closed()?
            .into_iter()
            .filter(|row| !live.contains(&row.name) && stored.iter().all(|meta| meta.name != row.name))
            .map(|row| ClosedSessionInfo {
                id: row.id,
                closed_at: row.closed_at,
                name: row.name,
                cwd: row.cwd.to_string_lossy().into_owned(),
                kind: row.kind.as_str().to_string(),
                title: row.title,
                resumable: row.kind.is_agent() && row.session_id.is_some(),
            })
            .collect())
    }

    pub fn forget_closed(&self, id: &str) -> anyhow::Result<()> {
        self.store.forget_closed(id)
    }

    /// Consume one archived pane and create `name` from it. The maintenance
    /// lock is held across the take and the create, so a second reopen cannot
    /// consume the same row. A failed create puts the row back.
    pub fn reopen_closed(&self, id: &str, name: &str) -> anyhow::Result<Arc<PtySession>> {
        Self::validate_name(name)?;
        let _maint = self.maintenance.lock().unwrap();
        self.finish_pending_rename()?;
        let Some(record) = self.store.take_closed(id)? else {
            anyhow::bail!("no closed session {id}");
        };
        match self.reopen_taken(name, &record) {
            Ok(session) => Ok(session),
            Err(error) => {
                if let Err(restore) = self.store.restore_closed(&record) {
                    eprintln!(
                        "amber daemon: reopen failed and the closed session could not be restored: {restore}"
                    );
                }
                Err(error)
            }
        }
    }

    fn reopen_taken(&self, name: &str, record: &ClosedSession) -> anyhow::Result<Arc<PtySession>> {
        let cwd = Self::resolve_cwd(&record.cwd);
        let title = Self::validate_title(record.title.as_deref())?;
        let resume = if record.kind.is_agent() {
            record.session_id.as_ref().map(|session_id| ClaudeMeta {
                session_id: session_id.clone(),
                cwd: cwd.clone(),
                updated: Self::now(),
                session_file: record.session_file.clone(),
                agent_kind: record.agent_kind,
            })
        } else {
            None
        };
        self.create_with_title_locked(name, &cwd, record.kind, title, resume)
    }
}

fn usable_resume_id(id: &str) -> Option<String> {
    if id.is_empty()
        || id.len() > 200
        || id.chars().any(|ch| ch.is_control() || ch == '/' || ch == '\\')
    {
        None
    } else {
        Some(id.to_string())
    }
}

fn usable_session_file(path: Option<PathBuf>) -> Option<PathBuf> {
    let path = path?;
    let text = path.to_string_lossy();
    if text.is_empty() || text.len() > 4096 || text.chars().any(char::is_control) {
        None
    } else {
        Some(path)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cgroup::CgroupManager;
    use crate::pty::SuspendOrigin;
    #[cfg(unix)]
    use portable_pty::CommandBuilder;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    #[cfg(unix)]
    use std::sync::mpsc;
    use std::sync::{Barrier, Condvar};
    use tempfile::tempdir;

    fn with_fake_cgroups(state: &Path, cgroup_root: &Path) -> SessionManager {
        SessionManager::new_with_cgroups(
            state,
            Config::default(),
            CgroupManager::test_root(cgroup_root),
        )
        .unwrap()
    }

    fn with_fake_cpu_cgroups(state: &Path, cgroup_root: &Path) -> SessionManager {
        SessionManager::new_with_cgroups(
            state,
            Config::default(),
            CgroupManager::test_root_with_cpu(cgroup_root),
        )
        .unwrap()
    }

    #[test]
    fn budget_change_keeps_settings_edited_on_disk() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let store = StateStore::new(dir.path());
        // Someone edits config.toml while the daemon is running.
        let mut edited = store.load_config().unwrap();
        edited.memory.emergency_pause = false;
        store.save_config(&edited).unwrap();

        mgr.set_memory_budget(Some(4096)).unwrap();

        let after = store.load_config().unwrap().memory;
        assert!(!after.emergency_pause, "a budget change must not undo the edit");
        assert_eq!(after.budget_mb, Some(4096));
    }

    #[test]
    #[cfg(unix)]
    fn set_memory_budget_persists_and_moves_the_live_handle_but_not_pane_limits() {
        // A budget change survives (config write) AND takes effect immediately
        // (guardian handle), without a daemon restart. It must not bring back
        // a soft limit on the panes.
        let dir = tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let cgroup_root = dir.path().join("cg");
        std::fs::create_dir_all(&cgroup_root).unwrap();
        let shell = dir.path().join("quiet-shell");
        std::fs::write(&shell, "#!/bin/sh\nprintf READY\\n\nsleep 60\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = SessionManager::new_with_cgroups(
            &state,
            Config::default(),
            CgroupManager::test_root(&cgroup_root),
        )
        .unwrap()
        .with_test_shell(shell.into_os_string());
        mgr.store_effective_budget_kb(Some(4 * 1024 * 1024));

        let sess = mgr
            .create("amber-1-1-0-a", "/tmp", SessionKind::Shell)
            .unwrap();
        wait_for_output(&sess, b"READY");
        let high = cgroup_root.join("session-1").join("memory.high");
        assert!(high.exists(), "prepare_session must have written the leaf");
        assert_eq!(std::fs::read_to_string(&high).unwrap().trim(), "max");

        let status = mgr.set_memory_budget(Some(20_480)).unwrap();
        assert_eq!(status.configured_mb, Some(20_480));
        assert_eq!(
            mgr.effective_budget_kb(),
            status.effective_budget_kb,
            "the guardian handle must move with the set"
        );
        assert_eq!(std::fs::read_to_string(&high).unwrap().trim(), "max");
        assert_eq!(
            status.session_high_kb,
            crate::pane_limit::configured_pane_max_kb(
                &MemoryConfig::default(),
                crate::procinfo::total_memory_kb()
            )
            .unwrap_or(0)
        );

        // Persisted: a fresh manager loads the same configured value.
        let reloaded = SessionManager::new(&state).unwrap();
        assert_eq!(
            reloaded.get_memory_budget().unwrap().configured_mb,
            Some(20_480)
        );

        // Auto clears the override.
        let auto = mgr.set_memory_budget(None).unwrap();
        assert_eq!(auto.configured_mb, None);
    }

    #[cfg(unix)]
    fn wait_for_output(session: &PtySession, needle: &[u8]) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session
            .scrollback()
            .windows(needle.len())
            .any(|bytes| bytes == needle)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "missing output {needle:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn search_manager(dir: &Path) -> SessionManager {
        let shell = dir.join("search-shell.sh");
        std::fs::write(&shell, "#!/bin/sh\nprintf READY\\n\nsleep 60\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        SessionManager::new(dir).unwrap().with_test_shell(shell.into_os_string())
    }

    #[cfg(unix)]
    fn search_session(mgr: &SessionManager, name: &str, preload: &[u8]) -> Arc<PtySession> {
        let sess = mgr.create(name, "/tmp", SessionKind::Shell).unwrap();
        wait_for_output(&sess, b"READY");
        // Start on a fresh line: the READY newline may not have landed in the
        // ring yet when the wait above returns.
        let mut bytes = b"\n".to_vec();
        bytes.extend_from_slice(preload);
        sess.preload(&bytes);
        sess
    }

    #[test]
    #[cfg(unix)]
    fn early_limit_copies_one_ring() {
        // The alphabetically-first pane alone fills the limit. A marker
        // written into the later pane's live ring *during* the first pane's
        // scan must not appear in the results: once the limit is reached the
        // later ring is never captured at all.
        let dir = tempdir().unwrap();
        let mgr = search_manager(dir.path());
        search_session(&mgr, "aaa", b"needle a1\nneedle a2\nneedle a3\n");
        let zzz = search_session(&mgr, "zzz", b"needle z1\n");

        let calls = std::cell::Cell::new(0);
        let wrote = std::cell::Cell::new(false);
        let cancelled = || {
            calls.set(calls.get() + 1);
            if calls.get() >= 2 && !wrote.replace(true) {
                zzz.preload(b"needle LATE\n");
            }
            false
        };
        let hits = mgr
            .search_scrollback_cancellable("needle", &[], 2, &cancelled)
            .unwrap()
            .expect("not cancelled");
        assert_eq!(
            hits.iter().map(|h| h.preview.as_str()).collect::<Vec<_>>(),
            ["needle a1", "needle a2"],
        );
        assert!(hits.iter().all(|h| h.name == "aaa"));
        // The marker really landed in the live ring; it was simply never copied.
        assert!(zzz.scrollback().windows(11).any(|w| w == b"needle LATE"));
    }

    #[test]
    #[cfg(unix)]
    fn search_captures_each_ring_when_its_turn_comes() {
        // Per-pane snapshot semantics, made explicit: a pane's ring is
        // captured when its turn arrives, so output appended while earlier
        // panes were scanning IS visible in the later pane's snapshot. (The
        // old copy-everything-first flow could not see it.)
        let dir = tempdir().unwrap();
        let mgr = search_manager(dir.path());
        search_session(&mgr, "aaa", b"needle a1\nneedle a2\n");
        let zzz = search_session(&mgr, "zzz", b"needle z1\n");

        let calls = std::cell::Cell::new(0);
        let wrote = std::cell::Cell::new(false);
        let cancelled = || {
            calls.set(calls.get() + 1);
            if calls.get() >= 2 && !wrote.replace(true) {
                zzz.preload(b"needle LATE\n");
            }
            false
        };
        let hits = mgr
            .search_scrollback_cancellable("needle", &[], 10, &cancelled)
            .unwrap()
            .expect("not cancelled");
        assert!(
            hits.iter().any(|h| h.name == "zzz" && h.preview == "needle LATE"),
            "late-appended output missing from later pane snapshot: {hits:?}",
        );
        assert_eq!(hits.iter().filter(|h| h.name == "aaa").count(), 2);
    }

    #[test]
    #[cfg(unix)]
    fn cancellation_releases_scratch() {
        let dir = tempdir().unwrap();
        let mgr = search_manager(dir.path());
        search_session(&mgr, "aaa", b"needle a1\nneedle a2\n");
        search_session(&mgr, "zzz", b"needle z1\n");

        let calls = std::cell::Cell::new(0);
        let cancelled = || {
            calls.set(calls.get() + 1);
            calls.get() >= 2
        };
        let result = mgr.search_scrollback_cancellable("needle", &[], 10, &cancelled).unwrap();
        assert_eq!(result, None);
        // No partial results and no retained scratch leak into the next search.
        let hits = mgr.search_scrollback("needle", &[], 10).unwrap();
        assert_eq!(
            hits.iter().map(|h| (h.name.as_str(), h.preview.as_str())).collect::<Vec<_>>(),
            [("aaa", "needle a1"), ("aaa", "needle a2"), ("zzz", "needle z1")],
        );
    }

    #[test]
    #[cfg(unix)]
    fn search_rejects_bad_query_before_copying_any_ring() {
        let dir = tempdir().unwrap();
        let mgr = search_manager(dir.path());
        search_session(&mgr, "aaa", b"needle a1\n");
        let calls = std::cell::Cell::new(0);
        let cancelled = || {
            calls.set(calls.get() + 1);
            false
        };
        assert!(mgr.search_scrollback_cancellable("   ", &[], 10, &cancelled).is_err());
        assert!(mgr.search_scrollback_cancellable(&"x".repeat(257), &[], 10, &cancelled).is_err());
        assert_eq!(calls.get(), 0, "cancellation must not be consulted for a rejected query");
    }

    #[test]
    #[cfg(unix)]
    fn search_equivalence_for_inverted_scope() {
        let dir = tempdir().unwrap();
        let mgr = search_manager(dir.path());
        search_session(&mgr, "aaa", b"needle a1\nplain\nNEEDLE a2\n");
        search_session(&mgr, "zzz", b"other\nneedle z1\n");

        let snapshots: Vec<(String, Vec<u8>)> = ["aaa", "zzz"]
            .iter()
            .map(|name| (name.to_string(), mgr.session(name).unwrap().scrollback()))
            .collect();
        for names in [vec!["zzz".to_string()], vec!["aaa".to_string()], Vec::new()] {
            assert_eq!(
                mgr.search_scrollback("needle", &names, 10).unwrap(),
                crate::search::search_snapshots("needle", &snapshots, &names, 10).unwrap(),
                "scope {names:?}",
            );
        }
        // Unsorted scope order changes nothing; the two singletons partition the full set.
        let both = mgr.search_scrollback("needle", &["zzz".into(), "aaa".into()], 10).unwrap();
        let all = mgr.search_scrollback("needle", &[], 10).unwrap();
        assert_eq!(both, all);
        let only_a = mgr.search_scrollback("needle", &["aaa".into()], 10).unwrap();
        let only_z = mgr.search_scrollback("needle", &["zzz".into()], 10).unwrap();
        assert_eq!(only_a.len() + only_z.len(), all.len());
        assert!(all.windows(2).all(|pair| pair[0].name <= pair[1].name), "results name-sorted: {all:?}");
    }

    #[cfg(unix)]
    fn fake_agent(mgr: &SessionManager, name: &str) -> Arc<PtySession> {
        fake_agent_with_slot(mgr, name, 1)
    }

    #[cfg(unix)]
    fn fake_agent_with_slot(mgr: &SessionManager, name: &str, slot: u32) -> Arc<PtySession> {
        fake_supervisor(mgr, name, slot, "")
    }

    /// Stands in for `amber run`. `start` runs first, for its child processes.
    #[cfg(unix)]
    pub(crate) fn fake_supervisor(
        mgr: &SessionManager,
        name: &str,
        slot: u32,
        start: &str,
    ) -> Arc<PtySession> {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg(format!(
            "trap 'printf RESUME_SIGNAL\\n' USR2; \
             trap 'printf SUSPEND_SIGNAL\\n' USR1; \
             {start} printf READY\\n; \
             while :; do \
               if IFS= read -r line; then printf 'INPUT:%s\\n' \"$line\"; \
               else sleep 0.05; fi; \
             done",
        ));
        let session = Arc::new(PtySession::spawn(cmd, 24, 80, 4096).unwrap());
        wait_for_output(&session, b"READY");
        mgr.store
            .write_session(&SessionMeta {
                name: name.to_string(),
                cwd: PathBuf::from("/tmp"),
                kind: SessionKind::Claude,
                updated: 1,
                title: None,
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        session.set_run_state(Some("claude".into()));
        mgr.sessions
            .lock()
            .unwrap()
            .insert(name.to_string(), Arc::clone(&session));
        session
    }

    /// Run `body` while nobody can use the session table.
    pub(crate) fn while_sessions_are_locked(mgr: &SessionManager, body: impl FnOnce()) {
        let _sessions = mgr.sessions.lock().unwrap();
        body();
    }

    fn record_resume_id(mgr: &SessionManager, name: &str, cwd: &Path) {
        mgr.store
            .write_claude(
                name,
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: format!("resume-{name}"),
                    cwd: cwd.to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();
    }

    fn write_rename_journal(root: &Path, from: &str, to: &str, mut source: SessionMeta) {
        source.name = from.to_string();
        std::fs::write(
            root.join("rename.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "from": from,
                "to": to,
                "source": source,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    /// Codex (and other image-capable CLIs) decide from the environment alone
    /// whether to draw images: `KITTY_WINDOW_ID` turns Kitty graphics on, and a
    /// `TERM_PROGRAM` naming amber stops them treating the pane as real Kitty
    /// for everything else. `TERM` must stay a terminfo entry that exists.
    #[test]
    fn terminal_env_advertises_kitty_graphics_without_claiming_to_be_kitty() {
        let env = terminal_env(7);
        let get = |k: &str| env.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str());
        assert_eq!(get("TERM"), Some("xterm-256color"));
        assert_eq!(get("COLORTERM"), Some("truecolor"));
        assert_eq!(get("TERM_PROGRAM"), Some("amber"));
        assert_eq!(get("KITTY_WINDOW_ID"), Some("7"));
    }

    /// The display allowlist: takes only the wanted keys, unquotes a systemd
    /// quoted value, and drops an empty one (a blank `DISPLAY=` fails
    /// differently — and worse — than no `DISPLAY` at all).
    #[cfg(target_os = "linux")]
    #[test]
    fn picks_display_env_from_a_manager_block() {
        let block = "LANG=en_US.UTF-8\n\
                     DISPLAY=:1\n\
                     XAUTHORITY=\"/run/user/1000/.mutter-Xwaylandauth.ABC123\"\n\
                     WAYLAND_DISPLAY=\n\
                     PATH=/usr/bin\n\
                     not-an-assignment\n";
        let got = pick_env(block, &["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"]);
        assert_eq!(
            got,
            vec![
                ("DISPLAY".to_string(), ":1".to_string()),
                (
                    "XAUTHORITY".to_string(),
                    "/run/user/1000/.mutter-Xwaylandauth.ABC123".to_string()
                ),
            ]
        );
    }

    /// Persist a shell session's metadata directly (no live spawn) with an
    /// unreadable scrollback file, so the restore worker fails on the read step —
    /// a real, spawn-independent way to force a restore loss.
    #[cfg(unix)]
    fn seed_unrestorable_session(root: &Path, name: &str) {
        let store = StateStore::new(root);
        store
            .write_session(&SessionMeta {
                name: name.to_string(),
                cwd: PathBuf::from("/"),
                kind: SessionKind::Shell,
                updated: 0,
                title: None,
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        store.write_scrollback(name, b"junk").unwrap();
        let path = root.join("scrollback").join(format!("{name}.bin"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn restore_writes_crash_report_after_unclean_shutdown_with_losses() {
        let dir = tempdir().unwrap();
        seed_unrestorable_session(dir.path(), "victim");

        let mgr = SessionManager::new(dir.path()).unwrap();
        // No mark_clean_shutdown() call — this boot looks like a crash.
        mgr.restore().unwrap();

        let report = dir.path().join("last-crash-report.json");
        let body = std::fs::read_to_string(&report).expect("crash report written");
        assert!(body.contains("victim"));
    }

    #[test]
    #[cfg(unix)]
    fn restore_stays_silent_after_a_clean_shutdown() {
        let dir = tempdir().unwrap();
        seed_unrestorable_session(dir.path(), "victim");

        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.mark_clean_shutdown().unwrap();
        mgr.restore().unwrap();

        // A loss right after a CLEAN shutdown isn't a crash — don't cry wolf.
        assert!(!dir.path().join("last-crash-report.json").exists());
    }

    /// A shell that prints its `DISPLAY` once, so tests can observe which
    /// display-env snapshot a spawn received.
    #[cfg(unix)]
    fn display_echo_shell(dir: &Path) -> PathBuf {
        let shell = dir.join("display-shell.sh");
        std::fs::write(
            &shell,
            "#!/bin/sh\nprintf 'DISPLAY=%s READY\\n' \"$DISPLAY\"\nsleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        shell
    }

    /// Seed restorable shell sessions through a real create+snapshot on a
    /// throwaway manager, returning a fresh manager on the same root to
    /// restore them with.
    #[cfg(unix)]
    fn seeded_restore_manager(dir: &Path, shell: &Path, names: &[&str]) -> SessionManager {
        let mgr = SessionManager::new(dir)
            .unwrap()
            .with_test_shell(shell.as_os_str().to_os_string());
        for name in names {
            mgr.create(name, "/tmp", SessionKind::Shell).unwrap();
        }
        mgr.snapshot().unwrap();
        drop(mgr);
        SessionManager::new(dir)
            .unwrap()
            .with_test_shell(shell.as_os_str().to_os_string())
    }

    #[test]
    #[cfg(unix)]
    fn restore_accounts_for_panicked_worker() {
        let dir = tempdir().unwrap();
        let shell = display_echo_shell(dir.path());
        let names = ["panic-a", "panic-b", "panic-c"];
        let mgr = seeded_restore_manager(dir.path(), &shell, &names);
        // One worker panics on its first session (test hook in the restore
        // path). Every assigned session must still be accounted exactly
        // once — restored live, or lost and reported — never silently
        // dropped with the dead worker, and never spawned twice.
        std::fs::write(dir.path().join(".panic-restore"), "").unwrap();
        mgr.restore().unwrap();

        let live = mgr.names();
        let mut deduped = live.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(live.len(), deduped.len(), "duplicate restored sessions: {live:?}");
        let lost: Vec<&str> = names.iter().copied().filter(|n| !live.iter().any(|l| l == n)).collect();
        assert_eq!(
            live.len() + lost.len(),
            names.len(),
            "every seeded session accounted for exactly once: live={live:?} lost={lost:?}",
        );
        assert!(!lost.is_empty(), "the panicked worker's sessions must be reported lost");
        let report = std::fs::read_to_string(dir.path().join("last-crash-report.json"))
            .expect("crash report written for panicked-worker losses");
        for name in &lost {
            assert!(report.contains(name), "crash report missing {name}: {report}");
        }
        for name in &live {
            mgr.remove(name).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn login_path_ignores_what_the_startup_files_print() {
        for startup in ["echo 'Welcome back!'", "trap 'echo goodbye' EXIT"] {
            let home = tempdir().unwrap();
            std::fs::write(home.path().join(".profile"), format!("PATH=/opt/tools:/usr/bin:/bin\n{startup}\n")).unwrap();
            let env = [("HOME".to_string(), home.path().display().to_string())];
            let path = login_path_from("sh".as_ref(), &env);
            assert_eq!(path.as_deref(), Some("/opt/tools:/usr/bin:/bin"), "startup file: {startup}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn display_env_scoped_to_restore_wave() {
        let dir = tempdir().unwrap();
        let shell = display_echo_shell(dir.path());
        let names = ["wave-a", "wave-b"];
        let mgr = seeded_restore_manager(dir.path(), &shell, &names);
        // The wave's one shared snapshot reaches every restored pane...
        let wave = vec![
            ("DISPLAY".to_string(), ":99-wave".to_string()),
            ("WAYLAND_DISPLAY".to_string(), "wayland-wave".to_string()),
        ];
        mgr.restore_wave(&wave).unwrap();
        for name in names {
            let sess = mgr.session(name).expect("restored with the wave snapshot");
            wait_for_output(&sess, b"DISPLAY=:99-wave READY");
        }
        // ...but a create after the wave resolves current values again and
        // must not inherit the wave's snapshot.
        let later = mgr.create("later-one", "/tmp", SessionKind::Shell).unwrap();
        wait_for_output(&later, b"READY");
        let sentinel: &[u8] = b":99-wave";
        assert!(
            !later.scrollback().windows(sentinel.len()).any(|w| w == sentinel),
            "later create inherited the restore wave's display env: {:?}",
            String::from_utf8_lossy(&later.scrollback()),
        );
        for name in names {
            mgr.remove(name).unwrap();
        }
        mgr.remove("later-one").unwrap();
    }

    #[test]
    fn clean_shutdown_marker_is_single_use() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.mark_clean_shutdown().unwrap();
        assert!(dir.path().join("clean-shutdown").exists());
        mgr.restore().unwrap();
        assert!(!dir.path().join("clean-shutdown").exists());
    }

    #[test]
    fn repair_deleted_exe_strips_suffix_when_path_reappears() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("amber");
        std::fs::write(&real, b"stand-in binary").unwrap();
        let ghost = PathBuf::from(format!("{} (deleted)", real.display()));
        assert_eq!(repair_deleted_exe(&ghost), Some(real));
    }

    #[test]
    fn repair_deleted_exe_none_when_path_never_comes_back() {
        let dir = tempdir().unwrap();
        let ghost = PathBuf::from(format!("{}/amber (deleted)", dir.path().display()));
        assert_eq!(repair_deleted_exe(&ghost), None);
    }

    #[test]
    fn repair_deleted_exe_none_without_the_suffix() {
        // A path that just plain doesn't exist (no reinstall race) must not
        // be misread as a deleted-and-reinstalled binary.
        let dir = tempdir().unwrap();
        let missing = dir.path().join("amber");
        assert_eq!(repair_deleted_exe(&missing), None);
    }

    #[test]
    fn daemon_executable_uses_adjacent_cli_for_commands() {
        let dir = tempdir().unwrap();
        assert_eq!(
            command_executable_for(&dir.path().join("amberd.exe")),
            dir.path().join("amber.exe")
        );
        assert_eq!(
            command_executable_for(&dir.path().join("AMBERD.EXE")),
            dir.path().join("amber.exe")
        );
        assert_eq!(
            command_executable_for(&dir.path().join("amber.exe")),
            dir.path().join("amber.exe")
        );
    }

    #[test]
    fn hook_command_quotes_executable_paths_with_spaces() {
        assert_eq!(
            hook_command(Path::new(r"C:\Users\Ada Lovelace\amber.exe")),
            r#""C:\Users\Ada Lovelace\amber.exe" hook"#
        );
        let expected = if cfg!(windows) {
            r#""/usr/local/bin/amber" hook"#
        } else {
            "/usr/local/bin/amber hook"
        };
        assert_eq!(hook_command(Path::new("/usr/local/bin/amber")), expected);
    }

    #[test]
    fn decide_resume_upgrades_immediately_on_detection() {
        // claude seen => true, streak reset — from either prior state.
        assert_eq!(decide_resume(false, true, 0, 2), (true, 0));
        assert_eq!(decide_resume(true, true, 1, 2), (true, 0));
    }

    #[test]
    fn decide_resume_holds_through_one_transient_miss() {
        // A live claude pane (current=true) that misses ONCE stays true (streak 1).
        assert_eq!(decide_resume(true, false, 0, 2), (true, 1));
        // The SECOND consecutive miss reaches the threshold and downgrades.
        assert_eq!(decide_resume(true, false, 1, 2), (false, 0));
    }

    #[test]
    fn decide_resume_stays_false_when_never_claude() {
        // A plain shell that was never claude stays false, streak stays 0.
        assert_eq!(decide_resume(false, false, 0, 2), (false, 0));
    }

    #[test]
    fn session_infos_reports_the_branch_of_each_session_cwd() {
        // Two panes in one repository are indistinguishable by project, kind
        // and slot; the branch is the only field that separates them.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();

        mgr.create("amber-1-1-0-a", &repo, SessionKind::Shell).unwrap();
        mgr.create("amber-1-1-1-b", &plain, SessionKind::Shell).unwrap();

        let infos = mgr.session_infos().unwrap();
        let branch = |name: &str| {
            infos.iter().find(|i| i.name == name).unwrap().branch.clone()
        };
        assert_eq!(branch("amber-1-1-0-a"), Some("feat/x".to_string()));
        assert_eq!(branch("amber-1-1-1-b"), None, "a non-repo cwd must not invent a branch");

        // A checkout rewrites HEAD; the stat-validated cache must not serve the
        // stale branch afterwards.
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
        filetime_bump(&repo.join(".git/HEAD"));
        assert_eq!(
            mgr.session_infos().unwrap().iter().find(|i| i.name == "amber-1-1-0-a").unwrap().branch,
            Some("other".to_string())
        );
    }

    /// Force a distinct mtime so the cache check is exercised on filesystems
    /// with coarse timestamps.
    fn filetime_bump(path: &Path) {
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        let _ = std::fs::File::open(path).map(|f| f.set_modified(later));
    }

    #[test]
    fn session_infos_projects_metadata_for_live_sessions() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let shell_cwd = dir.path().join("shell-cwd");
        std::fs::create_dir(&shell_cwd).unwrap();
        mgr.create("amber-1-1-0-a", &shell_cwd, SessionKind::Shell)
            .unwrap();
        mgr.create("amber-1-1-1-b", dir.path(), SessionKind::Claude)
            .unwrap();

        let mut infos = mgr.session_infos().unwrap();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "amber-1-1-0-a");
        assert_eq!(infos[0].kind, "shell");
        assert_eq!(Path::new(&infos[0].cwd), shell_cwd);
        assert!(infos[0].alive);
        assert_eq!(infos[1].kind, "claude");
    }

    #[test]
    fn create_rejects_names_that_escape_the_state_dir() {
        // Session names become file paths (`sessions/<name>.json`,
        // `scrollback/<name>.bin`); a hostile name must never write outside
        // the state root or spawn anything.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        for bad in ["../evil", "a/b", "/abs", "", ".", "..", "nul\0byte"] {
            assert!(
                mgr.create(bad, "/tmp", SessionKind::Shell).is_err(),
                "name {bad:?} should be rejected"
            );
        }
        assert!(mgr.names().is_empty(), "no session may be tracked");
        assert!(
            !dir.path().parent().unwrap().join("evil.json").exists(),
            "traversal name escaped the state dir"
        );
    }

    #[test]
    fn create_refuses_an_existing_name_and_leaves_the_live_session_alone() {
        // Creating over a live name used to overwrite the table entry, orphaning
        // the running child — reachable without meaning to now that bare `amber`
        // picks its own `s<n>` from a listing (two racing invocations can choose
        // the same one). A duplicate must be an error, and the ORIGINAL session
        // must still be the one in the table.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("s1", "/tmp", SessionKind::Shell).unwrap();
        let first = mgr.session("s1").unwrap();

        assert!(mgr.create("s1", "/tmp", SessionKind::Shell).is_err());
        let still = mgr.session("s1").unwrap();
        assert!(Arc::ptr_eq(&first, &still), "the live session was replaced");
        assert_eq!(mgr.names().len(), 1);
    }

    fn stored_meta(name: &str, cwd: &Path, kind: SessionKind, title: Option<&str>) -> SessionMeta {
        SessionMeta {
            name: name.to_string(),
            cwd: cwd.to_path_buf(),
            kind,
            updated: 1,
            title: title.map(str::to_string),
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot: 4,
            protected: false,
            memory_limit_mb: None,
        }
    }

    fn archived(id: &str, name: &str, cwd: &Path, kind: SessionKind, session_id: Option<&str>) -> ClosedSession {
        ClosedSession {
            id: id.to_string(),
            closed_at: 10,
            name: name.to_string(),
            cwd: cwd.to_path_buf(),
            kind,
            title: Some("Kept".to_string()),
            session_id: session_id.map(str::to_string),
            session_file: Some(cwd.join("session.jsonl")),
            agent_kind: kind.is_agent().then_some(kind),
        }
    }

    #[test]
    fn remove_archives_the_resume_record_and_does_not_keep_scrollback_bytes() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("proj");
        std::fs::create_dir(&folder).unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let name = "amber-1-1-0-pi";
        mgr.store.write_session(&stored_meta(name, &folder, SessionKind::Pi, Some("notes"))).unwrap();
        let session_file = folder.join("session.jsonl");
        std::fs::write(&session_file, b"{}\n").unwrap();
        mgr.store
            .write_claude(
                name,
                &ClaudeMeta {
                    session_id: "ses_keep".to_string(),
                    cwd: folder.clone(),
                    updated: 1,
                    session_file: Some(session_file.clone()),
                    agent_kind: Some(SessionKind::Pi),
                },
            )
            .unwrap();
        let junk = vec![b'Z'; 1000];
        mgr.store.write_scrollback(name, &junk).unwrap();

        mgr.remove(name).unwrap();

        assert!(mgr.store.read_session(name).unwrap().is_none());
        assert!(mgr.store.read_claude(name).unwrap().is_none());
        assert!(mgr.store.read_scrollback(name).unwrap().is_none());
        let closed = mgr.store.list_closed().unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].kind, SessionKind::Pi);
        assert_eq!(closed[0].cwd, folder);
        assert_eq!(closed[0].title.as_deref(), Some("notes"));
        assert_eq!(closed[0].session_id.as_deref(), Some("ses_keep"));
        assert_eq!(closed[0].session_file.as_deref(), Some(session_file.as_path()));
        assert_eq!(closed[0].agent_kind, Some(SessionKind::Pi));
        let journal = std::fs::read(dir.path().join("closed-sessions.json")).unwrap();
        assert!(
            !journal.windows(1000).any(|window| window == junk.as_slice()),
            "closed history stored the scrollback"
        );
        let listed = mgr.list_closed().unwrap();
        assert!(listed[0].resumable);
        assert_eq!(listed[0].kind, "pi");
    }

    #[test]
    fn remove_of_a_shell_drops_a_stale_resume_id_and_an_unusable_agent_id() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("proj");
        std::fs::create_dir(&folder).unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.store
            .write_session(&stored_meta("amber-1-1-0-sh", &folder, SessionKind::Shell, None))
            .unwrap();
        mgr.store
            .write_claude(
                "amber-1-1-0-sh",
                &ClaudeMeta {
                    session_id: "stale".to_string(),
                    cwd: folder.clone(),
                    updated: 1,
                    session_file: None,
                    agent_kind: Some(SessionKind::Claude),
                },
            )
            .unwrap();
        mgr.remove("amber-1-1-0-sh").unwrap();
        let shell = &mgr.store.list_closed().unwrap()[0];
        assert_eq!(shell.kind, SessionKind::Shell);
        assert!(shell.session_id.is_none());
        assert!(shell.agent_kind.is_none());

        mgr.store
            .write_session(&stored_meta("amber-1-1-1-pi", &folder, SessionKind::Pi, None))
            .unwrap();
        mgr.store
            .write_claude(
                "amber-1-1-1-pi",
                &ClaudeMeta {
                    session_id: "bad/id".to_string(),
                    cwd: folder,
                    updated: 1,
                    session_file: None,
                    agent_kind: Some(SessionKind::Pi),
                },
            )
            .unwrap();
        mgr.remove("amber-1-1-1-pi").unwrap();
        let agent = mgr.store.list_closed().unwrap().into_iter().find(|row| row.name == "amber-1-1-1-pi").unwrap();
        assert!(agent.session_id.is_none());
        assert_eq!(agent.agent_kind, Some(SessionKind::Pi));
        assert!(!mgr.list_closed().unwrap().iter().find(|row| row.name == "amber-1-1-1-pi").unwrap().resumable);
    }

    #[test]
    fn list_closed_hides_a_name_that_is_still_stored() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let folder = std::env::temp_dir();
        mgr.store
            .write_session(&stored_meta("amber-1-1-0-live", &folder, SessionKind::Shell, None))
            .unwrap();
        mgr.store
            .archive_closed(&archived("aa".repeat(16).as_str(), "amber-1-1-0-live", &folder, SessionKind::Shell, None))
            .unwrap();
        assert!(mgr.list_closed().unwrap().is_empty());
        assert_eq!(mgr.store.list_closed().unwrap().len(), 1);
    }

    #[test]
    fn reopen_of_a_live_name_restores_the_archive_and_writes_no_seed() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("proj");
        std::fs::create_dir(&folder).unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let id = "ab".repeat(16);
        mgr.store
            .archive_closed(&archived(&id, "amber-1-1-0-gone", &folder, SessionKind::Pi, Some("ses_seed")))
            .unwrap();
        mgr.store
            .write_session(&stored_meta("amber-1-1-1-live", &folder, SessionKind::Shell, None))
            .unwrap();

        assert!(mgr.reopen_closed(&id, "amber-1-1-1-live").is_err());
        let closed = mgr.store.list_closed().unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, id);
        assert_eq!(closed[0].session_id.as_deref(), Some("ses_seed"));
        assert!(mgr.store.read_claude("amber-1-1-1-live").unwrap().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn reopen_shell_starts_a_new_process_in_the_saved_folder() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("work");
        std::fs::create_dir(&folder).unwrap();
        let shell = dir.path().join("ready.sh");
        std::fs::write(&shell, "#!/bin/sh\nprintf READY\\n\nsleep 30\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap().with_test_shell(shell.into_os_string());
        let old = "amber-1-1-0-old";
        mgr.store
            .write_session(&stored_meta(old, &folder, SessionKind::Shell, Some("Kept")))
            .unwrap();
        mgr.store.write_scrollback(old, &vec![b'Z'; 1000]).unwrap();
        mgr.remove(old).unwrap();
        let id = mgr.store.list_closed().unwrap()[0].id.clone();

        let sess = mgr.reopen_closed(&id, "amber-1-1-1-new").unwrap();
        wait_for_output(&sess, b"READY");
        let meta = mgr.store.read_session("amber-1-1-1-new").unwrap().unwrap();
        assert_eq!(meta.cwd, folder);
        assert_eq!(meta.title.as_deref(), Some("Kept"));
        assert_eq!(meta.kind, SessionKind::Shell);
        assert!(mgr.store.list_closed().unwrap().is_empty());
        let bytes = mgr.store.read_scrollback("amber-1-1-1-new").unwrap().unwrap_or_default();
        assert!(!bytes.windows(100).any(|window| window.iter().all(|byte| *byte == b'Z')));
    }

    #[test]
    #[cfg(unix)]
    fn reopen_spawn_failure_restores_the_archive_and_deletes_the_seed() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("work");
        std::fs::create_dir(&folder).unwrap();
        let missing = dir.path().join("missing-probe");
        let mgr = SessionManager::new(dir.path())
            .unwrap()
            .with_reopen_probe(missing.into_os_string());
        let id = "cd".repeat(16);
        mgr.store
            .archive_closed(&archived(&id, "amber-1-1-0-old", &folder, SessionKind::Pi, Some("ses_probe")))
            .unwrap();

        assert!(mgr.reopen_closed(&id, "amber-1-1-2-new").is_err());
        assert_eq!(mgr.store.list_closed().unwrap()[0].id, id);
        assert!(mgr.store.read_claude("amber-1-1-2-new").unwrap().is_none());
        assert!(mgr.session("amber-1-1-2-new").is_none());
    }

    #[test]
    #[cfg(unix)]
    fn reopen_probe_reads_the_resume_file_before_it_prints_ready() {
        let dir = tempdir().unwrap();
        let folder = dir.path().join("work");
        std::fs::create_dir(&folder).unwrap();
        let shell = dir.path().join("probe.sh");
        std::fs::write(
            &shell,
            "#!/bin/sh\nfile=\"$AMBER_STATE_DIR/claude/$AMBER_SESSION.json\"\nif grep -q ses_probe \"$file\"; then printf READY\\n; else printf MISSING\\n; fi\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap().with_reopen_probe(shell.into_os_string());
        let id = "ef".repeat(16);
        let mut record = archived(&id, "amber-1-1-0-old", &folder, SessionKind::Pi, Some("ses_probe"));
        record.session_file = Some(folder.join("exact.jsonl"));
        mgr.store.archive_closed(&record).unwrap();

        let sess = mgr.reopen_closed(&id, "amber-1-1-3-new").unwrap();
        wait_for_output(&sess, b"READY");
        let text = String::from_utf8_lossy(&sess.scrollback()).into_owned();
        assert!(!text.contains("MISSING"));
        assert!(mgr.store.list_closed().unwrap().is_empty());
        let recording = mgr.store.read_claude("amber-1-1-3-new").unwrap().unwrap();
        assert_eq!(recording.session_id, "ses_probe");
        assert_eq!(recording.agent_kind, Some(SessionKind::Pi));
        assert_eq!(recording.session_file.as_deref(), Some(folder.join("exact.jsonl").as_path()));
        assert_eq!(recording.cwd, folder);
    }

    #[test]
    #[cfg(unix)]
    fn snapshot_persists_a_shells_live_cwd_after_cd() {
        // A `cd` inside a shell must survive restart: snapshot reads the child's
        // live /proc/<pid>/cwd and updates the stored cwd.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("sh", "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session("sh").unwrap();

        let target = std::fs::canonicalize(dir.path()).unwrap();
        sess.write(format!("cd '{}'\n", target.display()).as_bytes())
            .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sess.live_cwd() != Some(target.clone()) {
            assert!(std::time::Instant::now() < deadline, "shell never cd'd");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        mgr.snapshot().unwrap();
        let meta = mgr.store.read_session("sh").unwrap().unwrap();
        assert_eq!(meta.cwd, target, "snapshot did not capture the cd'd dir");
    }

    #[test]
    #[cfg(unix)]
    fn periodic_snapshot_does_not_mutate_metadata_while_rename_cleanup_is_pending() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "amber-1-1-0-snapshot";
        let to = "amber-1-2-0-snapshot";
        mgr.create(to, "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session(to).unwrap();
        let expected = mgr.store.read_session(to).unwrap().unwrap();
        mgr.store
            .write_session(&SessionMeta {
                name: from.to_string(),
                ..expected.clone()
            })
            .unwrap();
        write_rename_journal(dir.path(), from, to, expected.clone());
        let obstruction = dir.path().join(format!("claude/{from}.json"));
        std::fs::create_dir_all(&obstruction).unwrap();

        let target = std::fs::canonicalize(dir.path()).unwrap();
        sess.write(format!("cd '{}'\n", target.display()).as_bytes())
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sess.live_cwd() != Some(target.clone()) {
            assert!(std::time::Instant::now() < deadline, "shell never cd'd");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        assert!(
            mgr.snapshot().is_err(),
            "snapshot ignored pending rename cleanup"
        );
        assert_eq!(mgr.store.read_session(to).unwrap(), Some(expected));
        assert!(dir.path().join("rename.json").exists());

        std::fs::remove_dir(obstruction).unwrap();
        mgr.snapshot().unwrap();
        assert_eq!(mgr.store.read_session(to).unwrap().unwrap().cwd, target);
        assert!(!dir.path().join("rename.json").exists());
    }

    #[test]
    #[cfg(unix)]
    fn snapshot_skips_a_session_whose_scrollback_did_not_change() {
        // The snapshot ran every 10 s and unconditionally cloned + rewrote every
        // ring. Measured live: 18 sessions all at their 2 MiB cap = 36 MiB of
        // transient allocation AND 36 MiB of disk writes every tick (~3.6 MB/s
        // forever) for panes that were idle. An unchanged ring must cost nothing.
        //
        // Observed directly rather than via mtime (too coarse to be non-flaky):
        // an atomic rewrite replaces the file (new inode), so an unchanged
        // inode after a quiet snapshot proves the skip. A DELETED file, by
        // contrast, must be rewritten even though the ring did not change —
        // the old counter-only cache reported success with the file missing.
        let dir = tempdir().unwrap();
        let shell = dir.path().join("quiet-shell");
        std::fs::write(&shell, "#!/bin/sh\nprintf READY\\n\nsleep 60\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = SessionManager::new(dir.path())
            .unwrap()
            .with_test_shell(shell.into_os_string());
        mgr.create("idle", "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session("idle").unwrap();
        wait_for_output(&sess, b"READY");
        // Wait for the shell's startup output (prompt, rc-file noise) to STOP,
        // rather than sleeping a fixed span: under a loaded parallel test run a
        // slow shell can emit its prompt after any constant we would pick, and
        // then the second snapshot is *correctly* not a skip. Poll the ring's
        // write counter until it holds still.
        let mut last = sess.scrollback_written();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let now = sess.scrollback_written();
            if now == last {
                break;
            }
            last = now;
            assert!(
                std::time::Instant::now() < deadline,
                "shell never went quiet"
            );
        }

        mgr.snapshot().unwrap();
        let path = dir.path().join("scrollback").join("idle.bin");
        assert!(path.exists(), "first snapshot must write the scrollback");
        let inode = |p: &Path| {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(p).unwrap().ino()
        };
        let first_inode = inode(&path);

        // Quiet ring + existing file: the snapshot must SKIP the rewrite
        // (same inode). Precondition checked explicitly so a late byte
        // reports itself instead of masquerading as a failure of the skip.
        let before = sess.scrollback_written();
        mgr.snapshot().unwrap();
        assert_eq!(
            before,
            sess.scrollback_written(),
            "the session emitted output between the two snapshots — not an idle window"
        );
        assert_eq!(
            inode(&path),
            first_inode,
            "an idle session's unchanged scrollback was rewritten"
        );

        // Missing file + unchanged ring: the stamp describes a file that
        // is no longer there, so the snapshot must recapture and rewrite.
        std::fs::remove_file(&path).unwrap();
        mgr.snapshot().unwrap();
        assert_eq!(
            before,
            sess.scrollback_written(),
            "the session emitted output during the missing-file snapshot"
        );
        assert!(
            path.exists(),
            "a deleted scrollback file was not rewritten for a quiet ring"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            sess.scrollback(),
            "the recreated scrollback does not hold the quiet ring's bytes"
        );

        // ...and real output must still be persisted: the skip is keyed on the
        // ring's monotonic write counter, not on a timer.
        let before = sess.scrollback_written();
        sess.write(b"printf SNAPSHOT_MARKER\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sess.scrollback_written() == before {
            assert!(
                std::time::Instant::now() < deadline,
                "no output reached the ring"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        mgr.snapshot().unwrap();
        assert!(
            path.exists(),
            "a changed scrollback must still be persisted"
        );
    }

    /// Quiet-shell fixture shared by the stamp/component tests below: a
    /// script that prints READY once and sleeps, so ring contents are
    /// exactly `"READY\n"` plus anything a test preloads, and the write
    /// counter holds still once startup output lands.
    #[cfg(unix)]
    fn quiet_shell_manager(dir: &Path) -> SessionManager {
        let shell = dir.join("quiet-shell");
        std::fs::write(&shell, "#!/bin/sh\nprintf READY\\n\nsleep 60\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        SessionManager::new(dir).unwrap().with_test_shell(shell.into_os_string())
    }

    #[cfg(unix)]
    fn wait_ring_quiet(sess: &PtySession) {
        wait_for_output(sess, b"READY");
        let mut last = sess.scrollback_written();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let now = sess.scrollback_written();
            if now == last {
                return;
            }
            last = now;
            assert!(
                std::time::Instant::now() < deadline,
                "shell never went quiet"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn skipped_history_stamp_is_rechecked_when_the_file_vanishes_during_the_skip() {
        // The skip verdict is only as good as the file it describes: if
        // the scrollback file is deleted after the persist pass's first
        // existence check but before `capture_history` answers "unchanged",
        // trusting the stamp would report a successful snapshot with the
        // history gone. The recheck after the skip verdict must force a
        // recapture instead.
        let dir = tempdir().unwrap();
        let mgr = quiet_shell_manager(dir.path());
        let sess = mgr.create("sh", "/tmp", SessionKind::Shell).unwrap();
        wait_ring_quiet(&sess);
        mgr.snapshot().unwrap();
        let path = dir.path().join("scrollback").join("sh.bin");
        assert!(path.exists(), "precondition: first snapshot wrote the scrollback");
        let saved = sess.history_stamp();

        // File still present at recheck: the skip verdict is trusted.
        assert!(
            SessionManager::capture_history_rechecking_existence(&sess, Some(saved), || true)
                .is_none(),
            "an unchanged ring with its file present must still skip"
        );

        // File deleted during the skip: recapture unconditionally.
        let gone = path.clone();
        let capture = SessionManager::capture_history_rechecking_existence(
            &sess,
            Some(saved),
            move || {
                std::fs::remove_file(&gone).unwrap();
                false
            },
        )
        .expect("a file vanishing during the skip must force a recapture");
        assert_eq!(capture.0, saved);
        assert_eq!(capture.1, sess.scrollback());
        mgr.remove("sh").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn same_name_same_length_new_epoch_persists() {
        // The reused-name trap: incarnation A pushes N bytes and is saved;
        // A is removed; incarnation B reuses the name and pushes a
        // DIFFERENT N bytes. A byte-count-only cache calls B "unchanged"
        // and never writes — leaving A's file (or, after remove deleted
        // it, nothing) in place. The epoch in the stamp must force B's
        // first write, and B's own second snapshot must then skip.
        let dir = tempdir().unwrap();
        let mgr = quiet_shell_manager(dir.path());
        let scrollback_path = dir.path().join("scrollback").join("dup.bin");

        let sess_a = mgr.create("dup", "/tmp", SessionKind::Shell).unwrap();
        wait_ring_quiet(&sess_a);
        sess_a.preload(b"aaa");
        let expected_a = sess_a.scrollback();
        assert!(expected_a.ends_with(b"aaa"), "precondition: preload landed");
        mgr.snapshot().unwrap();
        assert_eq!(std::fs::read(&scrollback_path).unwrap(), expected_a);
        let stamp_a = sess_a.history_stamp();
        mgr.remove("dup").unwrap();
        assert!(!scrollback_path.exists(), "remove must delete the old file");

        let sess_b = mgr.create("dup", "/tmp", SessionKind::Shell).unwrap();
        wait_ring_quiet(&sess_b);
        sess_b.preload(b"xyz"); // same total pushed bytes as A, new epoch
        let expected_b = sess_b.scrollback();
        assert!(expected_b.ends_with(b"xyz"), "precondition: preload landed");
        assert_eq!(expected_a.len(), expected_b.len(), "precondition: same length");
        assert_ne!(expected_a, expected_b, "precondition: different bytes");
        assert_eq!(sess_b.scrollback_written(), stamp_a.written);
        assert_ne!(sess_b.history_stamp().epoch, stamp_a.epoch);
        mgr.snapshot().unwrap();
        assert_eq!(
            std::fs::read(&scrollback_path).unwrap(),
            expected_b,
            "the new incarnation's same-length scrollback was never written"
        );
        assert_eq!(
            mgr.persisted_scrollback.lock().unwrap().get("dup").copied(),
            Some(sess_b.history_stamp()),
            "the saved stamp must describe incarnation B, not A"
        );

        // Second snapshot of the quiet incarnation: verified skip (the
        // atomic replacement would have changed the inode).
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(&scrollback_path).unwrap().ino();
        mgr.snapshot().unwrap();
        assert_eq!(
            std::fs::metadata(&scrollback_path).unwrap().ino(),
            inode,
            "a quiet re-snapshot rewrote the scrollback"
        );
        mgr.remove("dup").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn failed_history_still_saves_cwd() {
        // Component isolation inside one pane: when the scrollback write
        // fails, the live-cwd metadata must STILL persist (the old code
        // aborted the pane at the first `?`), the snapshot must report
        // failure overall, and a later retry must repair the history.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("sh", "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session("sh").unwrap();
        let target = std::fs::canonicalize(dir.path()).unwrap();
        sess.write(format!("cd '{}'\n", target.display()).as_bytes())
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sess.live_cwd() != Some(target.clone()) {
            assert!(std::time::Instant::now() < deadline, "shell never cd'd");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        mgr.snapshot().unwrap();
        assert_eq!(mgr.store.read_session("sh").unwrap().unwrap().cwd, target);

        // Break ONLY the history write: a directory squatting on the
        // scrollback path makes the atomic rename fail deterministically.
        let scrollback_path = dir.path().join("scrollback").join("sh.bin");
        std::fs::remove_file(&scrollback_path).unwrap();
        std::fs::create_dir(&scrollback_path).unwrap();
        let other = std::fs::canonicalize("/tmp").unwrap();
        sess.write(format!("cd '{}'\n", other.display()).as_bytes())
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sess.live_cwd() != Some(other.clone()) {
            assert!(std::time::Instant::now() < deadline, "shell never cd'd back");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let err = mgr.snapshot().unwrap_err();
        assert!(err.to_string().contains("sh"), "aggregate must name the pane: {err}");
        assert_eq!(
            mgr.store.read_session("sh").unwrap().unwrap().cwd,
            other,
            "cwd was not saved when the history write failed"
        );
        // Component health: metadata clock advanced, history did not, and
        // the outstanding error explains the pane's state.
        let health = mgr.snapshot_health();
        let comp = &health.components["sh"];
        assert!(comp.metadata > 0, "metadata component clock must advance");
        assert!(comp.error.is_some(), "outstanding error must be recorded: {comp:?}");
        assert_eq!(health.last_pass_failed_sessions, vec!["sh".to_string()]);
        // No temp file leaked by the failed history attempt.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("scrollback"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "failed history write left temps: {leftovers:?}");

        // Repair + retry: history lands now, cwd untouched (only the dirty
        // component is rewritten — then a quiet snapshot skips history).
        std::fs::remove_dir(&scrollback_path).unwrap();
        mgr.snapshot().unwrap();
        assert!(scrollback_path.exists(), "retry did not repair the history");
        assert_eq!(
            mgr.store.read_session("sh").unwrap().unwrap().cwd,
            other,
            "retry clobbered the saved cwd"
        );
        let health = mgr.snapshot_health();
        let comp = &health.components["sh"];
        assert!(comp.history > 0, "history clock must advance after repair");
        assert!(comp.error.is_none(), "error must clear after a full success");
        mgr.remove("sh").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn corrupt_live_meta_fails_snapshot() {
        // A live session whose stored metadata no longer parses is corrupt
        // REQUIRED state: the snapshot must fail for that pane (never
        // overwrite the corrupt record with defaults, never trust a
        // guessed identity) — while still attempting its history.
        let dir = tempdir().unwrap();
        let mgr = quiet_shell_manager(dir.path());
        mgr.create("victim", "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session("victim").unwrap();
        wait_ring_quiet(&sess);
        mgr.snapshot().unwrap();

        let meta_path = dir.path().join("sessions").join("victim.json");
        let garbage = b"{ this is not session metadata at all, deliberately long";
        std::fs::write(&meta_path, garbage).unwrap();
        let scrollback_path = dir.path().join("scrollback").join("victim.bin");
        std::fs::remove_file(&scrollback_path).unwrap();

        let err = mgr.snapshot().unwrap_err();
        assert!(err.to_string().contains("victim"), "aggregate must name the pane: {err}");
        assert_eq!(
            std::fs::read(&meta_path).unwrap(),
            garbage,
            "corrupt metadata was overwritten with defaults"
        );
        assert!(
            scrollback_path.exists(),
            "history was not attempted despite the corrupt metadata"
        );
        let health = mgr.snapshot_health();
        assert!(
            health.components["victim"].error.is_some(),
            "the corrupt-metadata failure must be visible in health"
        );
        assert!(
            !health.sessions.contains_key("victim")
                || health.last_pass_failed_sessions.contains(&"victim".to_string()),
            "a corrupt-meta pane must not read as cleanly persisted"
        );
    }

    #[test]
    #[cfg(unix)]
    fn one_bad_pane_does_not_block_siblings() {
        // Per-pane isolation across the pass: one pane's corrupt metadata
        // fails that pane (counted + named), while its sibling persists
        // fully and shows fresh in health.
        let dir = tempdir().unwrap();
        let mgr = quiet_shell_manager(dir.path());
        mgr.create("bad", "/tmp", SessionKind::Shell).unwrap();
        mgr.create("good", "/tmp", SessionKind::Shell).unwrap();
        let good = mgr.session("good").unwrap();
        wait_ring_quiet(&good);
        let bad_sess = mgr.session("bad").unwrap();
        wait_ring_quiet(&bad_sess);

        std::fs::write(
            dir.path().join("sessions").join("bad.json"),
            b"{ nope, corrupt metadata, definitely seventeen bytes longer than valid",
        )
        .unwrap();

        let err = mgr.snapshot().unwrap_err();
        assert!(err.to_string().contains("bad"), "aggregate must name the bad pane: {err}");
        let good_path = dir.path().join("scrollback").join("good.bin");
        assert_eq!(
            std::fs::read(&good_path).unwrap(),
            good.scrollback(),
            "the healthy sibling was not persisted"
        );
        let health = mgr.snapshot_health();
        assert!(health.sessions.contains_key("good"), "good pane must be fresh in health");
        assert_eq!(health.last_pass_failed_sessions, vec!["bad".to_string()]);
        assert!(health.components["good"].error.is_none());
        assert!(health.components["bad"].error.is_some());
        mgr.remove("bad").ok();
        mgr.remove("good").ok();
    }

    #[test]
    #[cfg(unix)]
    fn partial_final_snapshot_has_no_clean_marker() {
        // Marker semantics end-to-end (manager half): a final snapshot with
        // a failing pane must NOT arm the clean marker; the next boot then
        // treats the shutdown as incomplete. A repaired retry marks clean.
        let dir = tempdir().unwrap();
        let mgr = quiet_shell_manager(dir.path());
        mgr.create("pane", "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session("pane").unwrap();
        wait_ring_quiet(&sess);
        mgr.snapshot().unwrap();

        let scrollback_path = dir.path().join("scrollback").join("pane.bin");
        std::fs::remove_file(&scrollback_path).unwrap();
        std::fs::create_dir(&scrollback_path).unwrap();
        sess.preload(b"zz"); // dirty the ring so the write is truly attempted
        let marker = dir.path().join("clean-shutdown");
        assert!(
            mgr.shutdown_after_final_snapshot().is_err(),
            "a partial final snapshot must fail"
        );
        assert!(
            !marker.exists(),
            "clean marker written after a partial final snapshot"
        );
        std::fs::remove_dir(&scrollback_path).unwrap();
        mgr.shutdown_after_final_snapshot().unwrap();
        assert!(marker.exists(), "a successful final snapshot must mark clean");
        mgr.remove("pane").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn advisory_health_write_failure_is_visible() {
        // The health file is advisory: its write failure must not fail the
        // snapshot, but it must be COUNTED (live + carried into the next
        // successful write) — the file cannot attest to its own failure.
        let dir = tempdir().unwrap();
        let mgr = quiet_shell_manager(dir.path());
        mgr.create("pane", "/tmp", SessionKind::Shell).unwrap();
        let sess = mgr.session("pane").unwrap();
        wait_ring_quiet(&sess);

        let health_path = dir.path().join("snapshot-health.json");
        std::fs::create_dir(&health_path).unwrap();
        mgr.snapshot().unwrap();
        assert!(
            mgr.snapshot_health().health_write_failures >= 1,
            "health write failure was swallowed without a trace"
        );
        assert!(
            mgr.store.read_snapshot_health().is_none(),
            "no readable health file may appear while its path is a directory"
        );

        std::fs::remove_dir(&health_path).unwrap();
        mgr.snapshot().unwrap();
        let on_disk = mgr.store.read_snapshot_health().expect("health must land after repair");
        assert!(
            on_disk.health_write_failures >= 1,
            "the next successful health write must carry the failure count"
        );
        mgr.remove("pane").unwrap();
    }

    #[test]
    fn create_stores_absolute_cwd_for_relative_input() {
        // A relative `.` would resolve against the daemon's launch dir (which
        // differs between hand-start and systemd), breaking claude resume.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("amber-1-1-0-a", ".", SessionKind::Shell)
            .unwrap();
        let cwd = mgr.session_infos().unwrap()[0].cwd.clone();
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(cwd, home, "'.' must resolve to an absolute, stable $HOME");
        assert!(Path::new(&cwd).is_absolute());
    }

    #[test]
    fn reap_and_remove_clear_session_cgroups() {
        // "Child exits -> session ends" (spec §6.1): a dead session must
        // leave the live table and the state store, while live ones stay.
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.create("removed", "/tmp", SessionKind::Shell).unwrap();
        let removed_slot = mgr.store.read_session("removed").unwrap().unwrap().slot;
        assert!(cgroups
            .path()
            .join(format!("session-{removed_slot}"))
            .exists());
        mgr.remove("removed").unwrap();
        assert!(!cgroups
            .path()
            .join(format!("session-{removed_slot}"))
            .exists());

        mgr.create("dies", "/tmp", SessionKind::Shell).unwrap();
        mgr.create("lives", "/tmp", SessionKind::Shell).unwrap();
        let dead_slot = mgr.store.read_session("dies").unwrap().unwrap().slot;

        #[cfg(windows)]
        let exit_command = b"exit\r\n";
        #[cfg(not(windows))]
        let exit_command = b"exit\n";
        mgr.write("dies", exit_command).unwrap();
        let sess = mgr.session("dies").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sess.is_alive() {
            assert!(std::time::Instant::now() < deadline, "shell never exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let reaped = mgr.reap().unwrap();
        assert_eq!(reaped, vec!["dies".to_string()]);
        assert_eq!(mgr.names(), vec!["lives".to_string()]);
        assert!(!dir.path().join("sessions/dies.json").exists());
        assert!(dir.path().join("sessions/lives.json").exists());
        assert!(!cgroups.path().join(format!("session-{dead_slot}")).exists());
    }

    #[test]
    fn reap_removes_session_after_terminal_wait_error() {
        struct KillChildOnDrop(Arc<PtySession>);

        impl Drop for KillChildOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
            }
        }

        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = mgr
            .create("wait-error", "/tmp", SessionKind::Shell)
            .unwrap();
        // The injector models a `child.wait()` ownership error: no exit code
        // exists, but the waiter has completed its authoritative teardown.
        let _cleanup = KillChildOnDrop(Arc::clone(&session));
        session.record_wait_error_after_teardown_for_test("child was already reaped");

        let started = std::time::Instant::now();
        assert_eq!(mgr.reap().unwrap(), vec!["wait-error".to_string()]);
        assert!(
            started.elapsed() < CHILD_EXIT_TIMEOUT,
            "terminal wait error must not wait for the child-exit timeout"
        );
        assert!(mgr.session("wait-error").is_none());
        assert!(mgr.store.read_session("wait-error").unwrap().is_none());
    }

    #[test]
    fn cpu_weight_failures_do_not_block_session_create_or_focus() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cpu_cgroups(dir.path(), cgroups.path());

        mgr.create("background", "/tmp", SessionKind::Shell)
            .unwrap();
        mgr.create("foreground", "/tmp", SessionKind::Shell)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(cgroups.path().join("session-1/cpu.weight")).unwrap(),
            "100",
            "new sessions must start with background CPU priority",
        );

        assert!(!mgr.focus_session("foreground").unwrap());
        assert_eq!(
            std::fs::read_to_string(cgroups.path().join("session-2/cpu.weight")).unwrap(),
            "1000",
            "the focused stable slot gets the foreground CPU priority",
        );

        std::fs::remove_file(cgroups.path().join("session-2/cpu.weight")).unwrap();
        assert!(
            mgr.focus_session("background").is_ok(),
            "a missing optional cpu.weight must not break focus",
        );
        assert_eq!(mgr.foreground_slot(), 1);
        mgr.remove("background").unwrap();
        mgr.remove("foreground").unwrap();
    }

    #[test]
    fn concurrent_focus_reconciliation_uses_latest_slot_without_holding_transition_lock() {
        // Regression: two Focus handlers used to scan/write the cgroup tree
        // concurrently. This hook holds the slot-1 scan until the slot-2 scan
        // finishes, which deterministically left the older slot promoted.
        #[derive(Default)]
        struct RaceState {
            first_started: bool,
            second_finished: bool,
        }

        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = Arc::new(with_fake_cpu_cgroups(dir.path(), cgroups.path()));
        mgr.create("first", dir.path(), SessionKind::Shell)
            .unwrap();
        mgr.create("second", dir.path(), SessionKind::Shell)
            .unwrap();
        let first_session = mgr.session("first").unwrap();
        let coordination = Arc::new((Mutex::new(RaceState::default()), Condvar::new()));
        let transition_was_held = Arc::new(AtomicBool::new(false));
        let events = Arc::new(Mutex::new(Vec::new()));
        mgr.set_cpu_reconcile_hook({
            let cgroup_root = cgroups.path().to_path_buf();
            let coordination = Arc::clone(&coordination);
            let first_session = Arc::clone(&first_session);
            let transition_was_held = Arc::clone(&transition_was_held);
            let events = Arc::clone(&events);
            Arc::new(move |point, foreground_slot| {
                events.lock().unwrap().push((point, foreground_slot));
                if point == CpuReconcilePoint::Start {
                    // Regular fake files retain the trailing byte when "100"
                    // overwrites "1000"; real cgroup control files do not.
                    // Clear them at each pass boundary so assertions model the
                    // kernel control-file semantics rather than regular-file
                    // overwrite semantics.
                    for slot in [1, 2] {
                        let path = cgroup_root.join(format!("session-{slot}/cpu.weight"));
                        if path.exists() {
                            std::fs::write(path, "").unwrap();
                        }
                    }
                }
                let (state, changed) = &*coordination;
                match (point, foreground_slot) {
                    (CpuReconcilePoint::Start, 1) => {
                        transition_was_held.store(
                            first_session.suspend_transition_locked_for_test(),
                            Ordering::SeqCst,
                        );
                        let mut state = state.lock().unwrap();
                        state.first_started = true;
                        changed.notify_all();
                        let _ = changed
                            .wait_timeout_while(
                                state,
                                Duration::from_millis(500),
                                |state| !state.second_finished,
                            )
                            .unwrap();
                    }
                    (CpuReconcilePoint::Finish, 2) => {
                        let mut state = state.lock().unwrap();
                        state.second_finished = true;
                        changed.notify_all();
                    }
                    _ => {}
                }
            })
        });

        let first_start = Arc::new(Barrier::new(2));
        let first_focus = {
            let mgr = Arc::clone(&mgr);
            let first_start = Arc::clone(&first_start);
            std::thread::spawn(move || {
                first_start.wait();
                mgr.focus_session("first")
            })
        };
        first_start.wait();
        {
            let (state, changed) = &*coordination;
            let state = state.lock().unwrap();
            let (state, timeout) = changed
                .wait_timeout_while(state, Duration::from_secs(5), |state| {
                    !state.first_started
                })
                .unwrap();
            assert!(state.first_started && !timeout.timed_out());
        }
        let second_focus = {
            let mgr = Arc::clone(&mgr);
            std::thread::spawn(move || mgr.focus_session("second"))
        };

        assert!(!second_focus.join().unwrap().unwrap());
        assert!(!first_focus.join().unwrap().unwrap());
        assert_eq!(mgr.foreground_slot(), 2);
        assert_eq!(
            *events.lock().unwrap(),
            [
                (CpuReconcilePoint::Start, 1),
                (CpuReconcilePoint::Finish, 1),
                (CpuReconcilePoint::Start, 2),
                (CpuReconcilePoint::Finish, 2),
            ],
            "reconciliation passes must not overlap",
        );
        assert_eq!(
            std::fs::read_to_string(cgroups.path().join("session-1/cpu.weight")).unwrap(),
            "100",
            "an older concurrent reconciliation must not leave its slot promoted",
        );
        assert_eq!(
            std::fs::read_to_string(cgroups.path().join("session-2/cpu.weight")).unwrap(),
            "1000",
            "the latest foreground slot must own the final weight set",
        );
        assert!(
            !transition_was_held.load(Ordering::SeqCst),
            "the O(session-count) scan must run after releasing the per-session transition lock",
        );
        mgr.remove("first").unwrap();
        mgr.remove("second").unwrap();
    }

    #[test]
    fn repeated_input_on_the_foreground_slot_skips_cpu_reconciliation() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cpu_cgroups(dir.path(), cgroups.path());
        mgr.create("foreground", dir.path(), SessionKind::Shell)
            .unwrap();
        assert!(!mgr.focus_session("foreground").unwrap());

        let reconciliations = Arc::new(AtomicUsize::new(0));
        mgr.set_cpu_reconcile_hook({
            let reconciliations = Arc::clone(&reconciliations);
            Arc::new(move |point, _| {
                if point == CpuReconcilePoint::Start {
                    reconciliations.fetch_add(1, Ordering::SeqCst);
                }
            })
        });

        for input in [b"one\n".as_slice(), b"two\n", b"three\n"] {
            mgr.write("foreground", input).unwrap();
        }
        assert_eq!(
            reconciliations.load(Ordering::SeqCst),
            0,
            "input in the already-foreground pane must stay O(1)",
        );
    }

    #[test]
    #[cfg(unix)]
    fn reap_returns_successes_while_failed_cleanup_stays_retryable() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        for name in ["blocked", "clean"] {
            mgr.create(name, "/tmp", SessionKind::Shell).unwrap();
        }
        for name in ["blocked", "clean"] {
            let session = mgr.session(name).unwrap();
            session.kill().unwrap();
            session.wait_exit().unwrap();
        }
        let blocked_slot = mgr.store.read_session("blocked").unwrap().unwrap().slot;
        let clean_slot = mgr.store.read_session("clean").unwrap().unwrap().slot;
        let obstruction = cgroups
            .path()
            .join(format!("session-{blocked_slot}/workload/obstruction"));
        std::os::unix::fs::symlink(dir.path(), &obstruction).unwrap();

        let reaped = mgr.reap().unwrap();
        assert_eq!(reaped, vec!["clean".to_string()]);
        assert_eq!(mgr.names(), vec!["blocked".to_string()]);
        assert!(mgr.store.read_session("blocked").unwrap().is_some());
        assert!(cgroups
            .path()
            .join(format!("session-{blocked_slot}"))
            .exists());
        assert!(!cgroups
            .path()
            .join(format!("session-{clean_slot}"))
            .exists());

        std::fs::remove_file(obstruction).unwrap();
        assert_eq!(mgr.reap().unwrap(), vec!["blocked".to_string()]);
        assert!(mgr.names().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn create_allocates_slot_before_spawn_and_rolls_back_cgroup_on_persist_failure() {
        // If the state store is unwritable, create must error, track nothing,
        // and kill the just-spawned child rather than leaking it.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = mgr.create("orphan", "/tmp", SessionKind::Shell);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            result.is_err(),
            "create must fail when the store is unwritable"
        );
        assert!(mgr.names().is_empty(), "failed create must not be tracked");
        assert!(!dir.path().join("sessions/orphan.json").exists());
        assert!(!cgroups.path().join("session-1").exists());
    }

    #[test]
    fn missing_shell_is_reaped_without_a_cgroup_leak() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path())
            .with_test_shell(dir.path().join("missing-shell"));
        let created = mgr.create("missing", "/tmp", SessionKind::Shell);

        if let Ok(session) = created {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while session.is_alive() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "missing shell stayed alive"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            mgr.reap().unwrap();
        }
        assert!(mgr.names().is_empty());
        assert!(!dir.path().join("sessions/missing.json").exists());
        assert!(!cgroups.path().join("session-1").exists());
    }

    #[test]
    fn concurrent_creates_get_unique_slots_without_persisted_reservations() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = Arc::new(with_fake_cgroups(dir.path(), cgroups.path()));
        let barrier = Arc::new(Barrier::new(3));
        let mut threads = Vec::new();
        for name in ["one", "two"] {
            let mgr = Arc::clone(&mgr);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                mgr.create(name, "/tmp", SessionKind::Shell).unwrap();
            }));
        }
        barrier.wait();
        for thread in threads {
            thread.join().unwrap();
        }
        let slots: BTreeSet<u32> = mgr
            .session_infos()
            .unwrap()
            .into_iter()
            .map(|i| i.slot)
            .collect();
        assert_eq!(slots.len(), 2);
        assert!(!slots.contains(&0));
        assert_eq!(
            StateStore::new(dir.path()).list_sessions().unwrap().len(),
            2
        );
        for name in ["one", "two"] {
            mgr.remove(name).unwrap();
        }
    }

    #[test]
    fn restore_reuses_the_persisted_slot() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let slot = {
            let mgr = with_fake_cgroups(dir.path(), cgroups.path());
            mgr.create("restored", "/tmp", SessionKind::Shell).unwrap();
            let slot = mgr.store.read_session("restored").unwrap().unwrap().slot;
            mgr.snapshot().unwrap();
            slot
        };

        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.restore().unwrap();
        assert_eq!(
            mgr.store.read_session("restored").unwrap().unwrap().slot,
            slot
        );
        assert!(cgroups.path().join(format!("session-{slot}")).is_dir());
    }

    #[test]
    fn manual_restore_suspension_is_only_a_recorded_agent_freeze() {
        let base = SessionMeta {
            name: "pane".into(),
            cwd: PathBuf::from("/tmp"),
            kind: SessionKind::Pi,
            updated: 1,
            title: None,
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: Some("suspended".into()),
            slot: 1,
            protected: false,
            memory_limit_mb: None,
        };
        assert_eq!(
            SessionManager::manual_restore_suspension(&base),
            Some((SuspendOrigin::Manual, 0))
        );
        assert_eq!(
            SessionManager::manual_restore_suspension(&SessionMeta { run_state: None, ..base.clone() }),
            None
        );
        assert_eq!(
            SessionManager::manual_restore_suspension(&SessionMeta {
                run_state: Some("resource-suspended".into()),
                ..base.clone()
            }),
            None
        );
        assert_eq!(
            SessionManager::manual_restore_suspension(&SessionMeta {
                kind: SessionKind::Shell,
                ..base
            }),
            None
        );
    }

    #[test]
    fn restore_parks_a_manually_frozen_agent_and_leaves_a_shell_running() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let write = |name: &str, kind: SessionKind, run_state: Option<&str>, slot: u32| {
            store.write_session(&SessionMeta {
                name: name.to_string(),
                cwd: dir.path().to_path_buf(),
                kind,
                updated: 1,
                title: None,
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: run_state.map(str::to_string),
                slot,
                protected: false,
                memory_limit_mb: None,
            }).unwrap();
        };
        write("parked-agent", SessionKind::Pi, Some("suspended"), 1);
        write("marked-shell", SessionKind::Shell, Some("suspended"), 2);
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore().unwrap();
        let parked = mgr.session("parked-agent").unwrap();
        assert_eq!(parked.run_state().as_deref(), Some("suspended"));
        assert_eq!(parked.suspend_origin(), SuspendOrigin::Manual);
        assert_eq!(
            mgr.store.read_session("parked-agent").unwrap().unwrap().run_state.as_deref(),
            Some("suspended")
        );
        let shell = mgr.session("marked-shell").unwrap();
        assert_eq!(shell.suspend_origin(), SuspendOrigin::None);
        assert_ne!(shell.run_state().as_deref(), Some("suspended"));
        mgr.remove("parked-agent").unwrap();
        mgr.remove("marked-shell").unwrap();
    }

    #[test]
    fn restore_starts_the_authoritative_name_while_rename_cleanup_is_pending() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let from = "amber-1-1-0-pending";
        let to = "amber-1-2-0-pending";
        let source = SessionMeta {
            name: from.to_string(),
            cwd: PathBuf::from("/tmp"),
            kind: SessionKind::Shell,
            updated: 1,
            title: None,
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot: 1,
            protected: false,
            memory_limit_mb: None,
        };
        store.write_session(&source).unwrap();
        store
            .write_session(&SessionMeta {
                name: to.to_string(),
                ..source.clone()
            })
            .unwrap();
        write_rename_journal(dir.path(), from, to, source);
        let obstruction = dir.path().join(format!("claude/{from}.json"));
        std::fs::create_dir_all(&obstruction).unwrap();

        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        let restored = mgr.restore();

        assert!(
            restored.is_ok(),
            "retryable cleanup prevented startup: {restored:?}"
        );
        assert_eq!(mgr.names(), vec![to.to_string()]);
        assert!(store.read_session(from).unwrap().is_none());
        assert!(store.read_session(to).unwrap().is_some());
        assert!(dir.path().join("rename.json").exists());

        std::fs::remove_dir(obstruction).unwrap();
        mgr.remove(to).unwrap();
        assert!(!dir.path().join("rename.json").exists());
    }

    #[test]
    fn second_restore_recovers_after_pending_cleanup_deferred_slot_repair() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let from = "amber-1-1-0-slot";
        let to = "amber-1-2-0-slot";
        let source = SessionMeta {
            name: from.to_string(),
            cwd: PathBuf::from("/tmp"),
            kind: SessionKind::Shell,
            updated: 1,
            title: None,
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot: 0,
            protected: false,
            memory_limit_mb: None,
        };
        store.write_session(&source).unwrap();
        store
            .write_session(&SessionMeta {
                name: to.to_string(),
                ..source.clone()
            })
            .unwrap();
        write_rename_journal(dir.path(), from, to, source);
        let obstruction = dir.path().join(format!("claude/{from}.json"));
        std::fs::create_dir_all(&obstruction).unwrap();

        let first = with_fake_cgroups(dir.path(), cgroups.path());
        first.restore().unwrap();
        assert_eq!(first.names(), vec![to.to_string()]);
        assert_eq!(store.read_session(to).unwrap().unwrap().slot, 0);
        let first_session = first.session(to).unwrap();
        first.stop_session(1, Some(&first_session)).unwrap();

        std::fs::remove_dir(obstruction).unwrap();
        let second = with_fake_cgroups(dir.path(), cgroups.path());
        second.restore().unwrap();
        assert_eq!(second.names(), vec![to.to_string()]);
        assert_eq!(store.read_session(to).unwrap().unwrap().slot, 1);
        assert!(!dir.path().join("rename.json").exists());
        second.remove(to).unwrap();
    }

    #[test]
    fn pending_repaired_slot_remains_live_authority_for_sampling_and_remove() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let other = "amber-1-1-0-other";
        let from = "amber-1-1-1-from";
        let to = "amber-1-2-0-moved";
        let source = SessionMeta {
            name: from.to_string(),
            cwd: PathBuf::from("/tmp"),
            kind: SessionKind::Shell,
            updated: 1,
            title: None,
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot: 1,
            protected: false,
            memory_limit_mb: None,
        };
        store
            .write_session(&SessionMeta {
                name: other.to_string(),
                ..source.clone()
            })
            .unwrap();
        store.write_session(&source).unwrap();
        store
            .write_session(&SessionMeta {
                name: to.to_string(),
                ..source.clone()
            })
            .unwrap();
        write_rename_journal(dir.path(), from, to, source);
        let obstruction = dir.path().join(format!("claude/{from}.json"));
        std::fs::create_dir_all(&obstruction).unwrap();

        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.restore().unwrap();
        let slots = mgr
            .session_infos()
            .unwrap()
            .into_iter()
            .map(|info| (info.name, info.slot))
            .collect::<HashMap<_, _>>();
        assert_eq!(slots.get(other), Some(&1));
        assert_eq!(slots.get(to), Some(&2));
        let moved = mgr.session(to).unwrap();
        assert_eq!(mgr.effective_meta_for(to, &moved).unwrap().unwrap().slot, 2);

        std::fs::remove_dir(obstruction).unwrap();
        mgr.finish_pending_rename().unwrap();
        assert_eq!(store.read_session(to).unwrap().unwrap().slot, 2);
        assert!(mgr.deferred_meta.lock().unwrap().is_empty());
        mgr.remove(to).unwrap();

        assert!(mgr.session(other).is_some());
        assert!(cgroups.path().join("session-1").exists());
        assert!(!cgroups.path().join("session-2").exists());
        assert_eq!(store.read_session(to).unwrap(), None);
        mgr.remove(other).unwrap();
    }

    #[test]
    fn second_restore_recovers_after_pending_cleanup_deferred_resume_normalization() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let from = "amber-1-1-0-resume";
        let to = "amber-1-2-0-resume";
        let source = SessionMeta {
            name: from.to_string(),
            cwd: dir.path().to_path_buf(),
            kind: SessionKind::Shell,
            updated: 1,
            title: None,
            resume_as_claude: true,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot: 1,
            protected: false,
            memory_limit_mb: None,
        };
        store.write_session(&source).unwrap();
        store
            .write_session(&SessionMeta {
                name: to.to_string(),
                ..source.clone()
            })
            .unwrap();
        write_rename_journal(dir.path(), from, to, source);
        let obstruction = dir.path().join(format!("claude/{from}.json"));
        std::fs::create_dir_all(&obstruction).unwrap();

        let first = with_fake_cgroups(dir.path(), cgroups.path());
        first.restore().unwrap();
        assert_eq!(first.names(), vec![to.to_string()]);
        let unchanged = store.read_session(to).unwrap().unwrap();
        assert_eq!(unchanged.kind, SessionKind::Shell);
        assert!(unchanged.resume_as_claude);
        assert_eq!(first.session_infos().unwrap()[0].kind, "claude");
        assert_eq!(first.session_kind(to), Some(SessionKind::Claude));
        assert!(first.set_run_state(to, "claude").is_ok());
        assert!(
            first
                .memory_candidates(&HashMap::from([(to.to_string(), 1)]))
                .into_iter()
                .next()
                .unwrap()
                .is_agent
        );
        std::fs::remove_dir(obstruction).unwrap();
        first.finish_pending_rename().unwrap();
        let flushed = store.read_session(to).unwrap().unwrap();
        assert_eq!(flushed.kind, SessionKind::Claude);
        assert!(!flushed.resume_as_claude);
        assert!(first.deferred_meta.lock().unwrap().is_empty());
        let first_session = first.session(to).unwrap();
        first.stop_session(1, Some(&first_session)).unwrap();

        let second = with_fake_cgroups(dir.path(), cgroups.path());
        second.restore().unwrap();
        assert_eq!(second.names(), vec![to.to_string()]);
        let normalized = store.read_session(to).unwrap().unwrap();
        assert_eq!(normalized.kind, SessionKind::Claude);
        assert!(!normalized.resume_as_claude);
        assert!(!dir.path().join("rename.json").exists());
        second.remove(to).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn deferred_metadata_does_not_follow_a_reused_name() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let name = "reused";
        let old = fake_agent(&mgr, name);
        let mut repaired = mgr.store.read_session(name).unwrap().unwrap();
        repaired.slot = 9;
        repaired.kind = SessionKind::Grok;
        mgr.deferred_meta.lock().unwrap().insert(
            name.to_string(),
            LiveMetaOverride {
                session: Arc::downgrade(&old),
                meta: repaired,
            },
        );

        let replacement = fake_agent(&mgr, name);
        let effective = mgr.effective_meta_for(name, &replacement).unwrap().unwrap();

        assert_eq!(effective.slot, 1);
        assert_eq!(effective.kind, SessionKind::Claude);
        assert!(!mgr.deferred_meta.lock().unwrap().contains_key(name));
        old.kill().unwrap();
        replacement.kill().unwrap();
    }

    #[test]
    fn restore_normalizes_a_hand_started_claude_to_persisted_agent_truth() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let name = "restored-agent";
        store
            .write_session(&SessionMeta {
                name: name.to_string(),
                cwd: dir.path().to_path_buf(),
                kind: SessionKind::Shell,
                updated: 1,
                title: None,
                resume_as_claude: true,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();

        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore().unwrap();

        let restored = mgr.store.read_session(name).unwrap().unwrap();
        assert_eq!(restored.kind, SessionKind::Claude);
        assert!(!restored.resume_as_claude);
        assert_eq!(mgr.session_infos().unwrap()[0].kind, "claude");
    }

    #[test]
    fn restore_normalizes_a_hand_started_codex_with_its_recorded_cwd() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let project = dir.path().join("codex-project");
        std::fs::create_dir(&project).unwrap();
        let meta: SessionMeta = serde_json::from_value(serde_json::json!({
            "name": "manual-codex", "cwd": dir.path(), "kind": "shell",
            "updated": 1, "resume_as_codex": true
        })).unwrap();
        mgr.store.write_session(&meta).unwrap();
        mgr.store.write_claude("manual-codex", &amber_core::state::ClaudeMeta {
            session_id: "exact-codex-conversation".into(), cwd: project.clone(),
            updated: 2, session_file: None, agent_kind: None,
        }).unwrap();
        let restored = mgr.normalize_restored_meta(meta, true).unwrap();
        assert_eq!(restored.kind, SessionKind::Codex);
        assert_eq!(restored.cwd, project);
        assert_eq!(mgr.store.read_session("manual-codex").unwrap(), Some(restored));
        assert_eq!(mgr.store.read_claude("manual-codex").unwrap().unwrap().session_id,
            "exact-codex-conversation");
    }

    #[test]
    #[cfg(unix)]
    fn periodic_snapshot_flags_only_primary_codex_and_preserves_shutdown_truth() {
        use crate::procinfo::ProcEntry;
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let sess = mgr.create("manual-codex", dir.path(), SessionKind::Shell).unwrap();
        let root = sess.pid().unwrap();
        let shell = || ProcEntry { pid: root, ppid: 1, comm: "bash".into(), rss_kb: 0 };
        let table = vec![shell(), ProcEntry {
            pid: u32::MAX - 1, ppid: root, comm: "codex".into(), rss_kb: 0
        }];
        let flag = || serde_json::to_value(mgr.store.read_session("manual-codex")
            .unwrap().unwrap()).unwrap()["resume_as_codex"].as_bool();
        mgr.persist_live_cwd("manual-codex", &sess, false, &table);
        assert_eq!(flag(), Some(true), "hand-started Codex must survive restart");
        assert!(!mgr.store.read_session("manual-codex").unwrap().unwrap().resume_as_claude);
        assert_eq!(mgr.session_kind("manual-codex"), Some(SessionKind::Shell));
        mgr.persist_live_cwd("manual-codex", &sess, true, &[]);
        assert_eq!(flag(), Some(true), "final snapshot must not redetect dying processes");
        let gone = vec![shell()];
        mgr.persist_live_cwd("manual-codex", &sess, false, &gone);
        assert_eq!(flag(), Some(true), "one transient miss must not downgrade");
        mgr.persist_live_cwd("manual-codex", &sess, false, &gone);
        assert_eq!(flag(), Some(false), "a deliberate exit must return to shell recovery");
        mgr.persist_live_cwd("manual-codex", &sess, false, &table);
        assert_eq!(flag(), Some(true));
        let nested = vec![shell(),
            ProcEntry { pid: u32::MAX - 2, ppid: root, comm: "claude".into(), rss_kb: 0 },
            ProcEntry { pid: u32::MAX - 1, ppid: u32::MAX - 2, comm: "codex".into(), rss_kb: 0 }];
        mgr.persist_live_cwd("manual-codex", &sess, false, &nested);
        assert_eq!(flag(), Some(false), "a nested Codex worker must not own the pane");
        mgr.remove("manual-codex").unwrap();
    }

    #[test]
    fn restore_normalizes_a_hand_started_opencode_with_its_recorded_cwd() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let project = dir.path().join("opencode-project");
        std::fs::create_dir(&project).unwrap();
        // An id of another agent says nothing about OpenCode's folder.
        for (name, id, cwd) in [
            ("manual-opencode", "ses_fd7e5d02cffefF3GKwbD3I7tSX", project.as_path()),
            ("older-claude-id", "91b9f942-914d-4ea0-8c29-cef2c8b3b984", dir.path()),
        ] {
            let meta: SessionMeta = serde_json::from_value(serde_json::json!({
                "name": name, "cwd": dir.path(), "kind": "shell",
                "updated": 1, "resume_as_opencode": true
            })).unwrap();
            mgr.store.write_session(&meta).unwrap();
            mgr.store.write_claude(name, &amber_core::state::ClaudeMeta {
                session_id: id.into(), cwd: project.clone(),
                updated: 2, session_file: None, agent_kind: None,
            }).unwrap();
            let restored = mgr.normalize_restored_meta(meta, true).unwrap();
            assert_eq!(restored.kind, SessionKind::OpenCode);
            assert_eq!(restored.cwd, cwd, "{name}");
            assert!(!restored.resume_as_opencode);
            assert_eq!(mgr.store.read_session(name).unwrap(), Some(restored));
        }
    }

    #[test]
    #[cfg(unix)]
    fn periodic_snapshot_flags_only_primary_opencode_and_preserves_shutdown_truth() {
        use crate::procinfo::ProcEntry;
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let sess = mgr.create("manual-opencode", dir.path(), SessionKind::Shell).unwrap();
        let root = sess.pid().unwrap();
        let entry = |pid, ppid, comm: &str| ProcEntry { pid, ppid, comm: comm.into(), rss_kb: 0 };
        let running = vec![entry(root, 1, "bash"), entry(u32::MAX - 1, root, "opencode")];
        let gone = vec![entry(root, 1, "bash")];
        let nested = vec![entry(root, 1, "bash"), entry(u32::MAX - 2, root, "claude"),
            entry(u32::MAX - 1, u32::MAX - 2, "opencode")];
        let flag = |is_final, table: &[ProcEntry]| {
            mgr.persist_live_cwd("manual-opencode", &sess, is_final, table);
            mgr.store.read_session("manual-opencode").unwrap().unwrap().resume_as_opencode
        };
        assert!(flag(false, &running), "hand-started OpenCode must survive restart");
        assert_eq!(mgr.session_kind("manual-opencode"), Some(SessionKind::Shell));
        assert!(flag(true, &[]), "final snapshot must not redetect dying processes");
        assert!(flag(false, &gone), "one transient miss must not downgrade");
        assert!(!flag(false, &gone), "a deliberate exit must return to shell recovery");
        assert!(flag(false, &running));
        assert!(!flag(false, &nested), "a nested OpenCode worker must not own the pane");
        mgr.remove("manual-opencode").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn shell_fallback_recaptures_a_manually_started_replacement_agent() {
        use crate::procinfo::ProcEntry;
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        // A supervised Claude pane (fake_agent stores kind=Claude).
        let sess = fake_agent(&mgr, "agent");
        let root = sess.pid().unwrap();
        let table = vec![
            ProcEntry { pid: root, ppid: 1, comm: "bash".into(), rss_kb: 0 },
            ProcEntry { pid: u32::MAX - 1, ppid: root, comm: "codex".into(), rss_kb: 0 },
        ];
        // While the supervised agent runs, a snapshot must NOT recapture:
        // the nearest agent is the supervisor's own child, not a manual start.
        sess.set_run_state(Some("claude".into()));
        mgr.persist_live_cwd("agent", &sess, false, &table);
        let meta = mgr.store.read_session("agent").unwrap().unwrap();
        assert!(!meta.resume_as_codex, "a running supervised pane is not recaptured");

        // Ctrl-C quit: the supervisor dropped this pane to a shell, and the
        // user started Codex by hand in it. The snapshot must flag Codex, and
        // restore must switch the kind — not resume the old Claude recording.
        sess.set_run_state(Some("shell-fallback".into()));
        mgr.persist_live_cwd("agent", &sess, false, &table);
        let meta = mgr.store.read_session("agent").unwrap().unwrap();
        assert!(meta.resume_as_codex, "manual Codex in a fallback shell must be flagged");
        assert!(!meta.resume_as_claude);
        assert_eq!(meta.kind, SessionKind::Claude, "the live kind does not change mid-session");
        let restored = mgr.normalize_restored_meta(meta, true).unwrap();
        assert_eq!(restored.kind, SessionKind::Codex);
        assert!(!restored.resume_as_codex && !restored.resume_as_claude);
        sess.kill().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn switching_agents_in_a_shell_clears_the_old_flag_immediately() {
        use crate::procinfo::ProcEntry;
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let sess = mgr.create("switcher", dir.path(), SessionKind::Shell).unwrap();
        let mut meta = mgr.store.read_session("switcher").unwrap().unwrap();
        meta.resume_as_claude = true;
        mgr.store.write_session(&meta).unwrap();
        let root = sess.pid().unwrap();
        // The user quit Claude and started Codex: one snapshot with Codex as
        // the primary agent must clear the Claude flag at once, not after
        // the absence hysteresis — otherwise a quick reboot restores Claude.
        let table = vec![
            ProcEntry { pid: root, ppid: 1, comm: "bash".into(), rss_kb: 0 },
            ProcEntry { pid: u32::MAX - 1, ppid: root, comm: "codex".into(), rss_kb: 0 },
        ];
        mgr.persist_live_cwd("switcher", &sess, false, &table);
        let meta = mgr.store.read_session("switcher").unwrap().unwrap();
        assert!(!meta.resume_as_claude, "a replacement agent clears the old flag at once");
        assert!(meta.resume_as_codex);
        let restored = mgr.normalize_restored_meta(meta, true).unwrap();
        assert_eq!(restored.kind, SessionKind::Codex);
        mgr.remove("switcher").unwrap();
    }

    #[test]
    fn snapshot_session_captures_one_session_and_records_health() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("solo", dir.path(), SessionKind::Shell).unwrap();
        // The event-driven path: no periodic snapshot has run, yet this one
        // session is persisted and the health file proves it.
        mgr.snapshot_session("solo").unwrap();
        let health = mgr.store.read_snapshot_health().expect("health must be written");
        assert!(health.sessions.contains_key("solo"));
        assert_eq!(health.failures, 0);
        assert!(mgr.snapshot_session("nope").is_err());
        mgr.remove("solo").unwrap();
    }

    #[test]
    fn snapshot_session_coalesces_a_concurrent_hook_burst() {
        // Real concurrent hook callers (duplicate rotations of one pane
        // included): every caller gets its own truthful result, each
        // pane is captured, and one shared health publish names them all.
        let dir = tempdir().unwrap();
        let mgr = Arc::new(SessionManager::new(dir.path()).unwrap());
        for name in ["burst-a", "burst-b", "burst-c"] {
            mgr.create(name, dir.path(), SessionKind::Shell).unwrap();
        }
        let barrier = Arc::new(Barrier::new(6));
        let mut threads = Vec::new();
        for name in ["burst-a", "burst-b", "burst-c", "burst-a", "burst-a", "burst-b"] {
            let mgr = Arc::clone(&mgr);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                mgr.snapshot_session(name)
            }));
        }
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        let health = mgr.store.read_snapshot_health().expect("health must be written");
        assert_eq!(health.failures, 0);
        for name in ["burst-a", "burst-b", "burst-c"] {
            assert!(health.sessions.contains_key(name), "health must name {name}");
            assert!(mgr.store.scrollback_exists(name), "scrollback must land for {name}");
            mgr.remove(name).unwrap();
        }
    }

    #[test]
    fn coalesced_capture_isolates_one_failing_pane() {
        // One pane's write failure inside a coalesced batch fails only
        // its own waiters; the sibling capture still lands and acks.
        let dir = tempdir().unwrap();
        let mgr = Arc::new(SessionManager::new(dir.path()).unwrap());
        mgr.create("good", dir.path(), SessionKind::Shell).unwrap();
        mgr.create("bad", dir.path(), SessionKind::Shell).unwrap();
        std::fs::create_dir_all(dir.path().join("scrollback/bad.bin")).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for name in ["good", "bad"] {
            let mgr = Arc::clone(&mgr);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                (name, mgr.snapshot_session(name))
            }));
        }
        let mut results: HashMap<&str, anyhow::Result<()>> = HashMap::new();
        for thread in threads {
            let (name, result) = thread.join().unwrap();
            results.insert(name, result);
        }
        assert!(results["good"].is_ok(), "good pane must ack: {:?}", results["good"]);
        assert!(results["bad"].is_err(), "bad pane must not ack a partial capture");
        let health = mgr.store.read_snapshot_health().expect("health must be written");
        assert!(health.sessions.contains_key("good"), "good pane must persist despite bad");
        assert!(!health.sessions.contains_key("bad"));
        assert!(health.failures >= 1, "the failure must be counted");
        mgr.remove("good").unwrap();
        std::fs::remove_dir_all(dir.path().join("scrollback/bad.bin")).unwrap();
        mgr.remove("bad").unwrap();
    }

    #[test]
    fn coalesced_capture_refuses_a_replaced_incarnation() {
        // A batch anchored to a dead incarnation must reject before
        // publishing anything: it cannot ack, and it must not persist
        // the replacement session that reused the name.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let old = mgr.create("dup", dir.path(), SessionKind::Shell).unwrap();
        let old_epoch = old.scrollback_epoch();
        mgr.remove("dup").unwrap();
        let new = mgr.create("dup", dir.path(), SessionKind::Shell).unwrap();
        assert_ne!(new.scrollback_epoch(), old_epoch);
        let stale = crate::capture_queue::CapturedItem {
            key: crate::capture_queue::CaptureKey {
                incarnation: old_epoch,
                generation: 1,
            },
            distinct: ("dup".to_string(), old_epoch),
            payload: ("dup".to_string(), Arc::clone(&old), old_epoch),
        };
        let results = {
            let _maint = mgr.maintenance.lock().unwrap();
            mgr.execute_capture_batch(&[stale])
        };
        let error = results[&1].clone().unwrap_err();
        assert!(error.contains("incarnation"), "stale batch must refuse: {error}");
        assert!(
            !mgr.store.scrollback_exists("dup"),
            "stale batch must not persist the replacement incarnation"
        );
        // The live incarnation captures normally afterwards.
        mgr.snapshot_session("dup").unwrap();
        assert!(mgr.store.scrollback_exists("dup"));
        mgr.remove("dup").unwrap();
    }

    #[test]
    fn a_failing_session_does_not_block_the_rest_of_a_snapshot() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("good", dir.path(), SessionKind::Shell).unwrap();
        mgr.create("bad", dir.path(), SessionKind::Shell).unwrap();
        // Make bad's scrollback target a directory: the atomic rename over
        // it must fail, while good's persist must still land.
        std::fs::create_dir_all(dir.path().join("scrollback/bad.bin")).unwrap();
        let error = mgr.snapshot().unwrap_err().to_string();
        assert!(error.contains("bad"), "aggregate error must name the failure: {error}");
        let health = mgr.store.read_snapshot_health().expect("health must be written");
        assert!(health.sessions.contains_key("good"), "good pane must persist despite bad");
        assert!(!health.sessions.contains_key("bad"));
        assert!(health.failures >= 1, "the failure must be counted");
        mgr.remove("good").unwrap();
        std::fs::remove_dir_all(dir.path().join("scrollback/bad.bin")).unwrap();
        mgr.remove("bad").unwrap();
    }

    #[test]
    fn restore_normalizes_a_hand_started_muse_to_persisted_agent_truth() {
        // The promotion half of `resume_as_muse` (see
        // `restore_normalizes_a_hand_started_claude_to_persisted_agent_truth`):
        // exercised directly — no spawn, so no real Muse TUI is launched.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let write = |name: &str, kind: SessionKind, flag: bool| {
            store
                .write_session(&SessionMeta {
                    name: name.to_string(),
                    cwd: dir.path().to_path_buf(),
                    kind,
                    updated: 1,
                    title: None,
                    resume_as_claude: false,
                    resume_as_muse: flag,
                    resume_as_codex: false,
                    resume_as_opencode: false,
                    run_state: None,
                    slot: 1,
                    protected: false,
                    memory_limit_mb: None,
                })
                .unwrap();
        };
        write("promote-me", SessionKind::Shell, true);
        write("already-muse", SessionKind::Muse, true);

        let mgr = SessionManager::new(dir.path()).unwrap();
        let promoted = mgr
            .normalize_restored_meta(store.read_session("promote-me").unwrap().unwrap(), true)
            .unwrap();
        assert_eq!(promoted.kind, SessionKind::Muse);
        assert!(!promoted.resume_as_muse);
        assert_eq!(
            mgr.store.read_session("promote-me").unwrap().unwrap().kind,
            SessionKind::Muse
        );

        // An already-Muse pane keeps its kind; the flag still clears.
        let kept = mgr
            .normalize_restored_meta(store.read_session("already-muse").unwrap().unwrap(), true)
            .unwrap();
        assert_eq!(kept.kind, SessionKind::Muse);
        assert!(!kept.resume_as_muse);
    }

    #[test]
    #[cfg(unix)]
    fn periodic_snapshot_flags_a_hand_started_muse_without_touching_claude() {
        use crate::procinfo::ProcEntry;

        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("shell-with-muse", dir.path(), SessionKind::Shell)
            .unwrap();
        let sess = mgr.session("shell-with-muse").unwrap();
        let root = sess.pid().expect("a live shell has a pid");
        // A hand-started `muse` (versioned binary) under the shell; the pid
        // is absurd on purpose so `persist_muse_recording` (not under test
        // here) could never match it against the real Muse store.
        let table = vec![
            ProcEntry { pid: root, ppid: 1, comm: "bash".into(), rss_kb: 0 },
            ProcEntry { pid: u32::MAX - 1, ppid: root, comm: "muse-bin-1.1.1-R2514.1".into(), rss_kb: 0 },
        ];
        assert!(sess.is_running_muse_in(&table));
        assert!(!sess.is_running_claude_in(&table));

        mgr.persist_live_cwd("shell-with-muse", &sess, false, &table);
        let meta = mgr.store.read_session("shell-with-muse").unwrap().unwrap();
        assert!(meta.resume_as_muse, "hand-started muse must promote on restore");
        assert!(!meta.resume_as_claude, "muse detection must not flip the claude flag");

        // One transient miss holds (hysteresis), a sustained absence clears.
        let gone = vec![ProcEntry { pid: root, ppid: 1, comm: "bash".into(), rss_kb: 0 }];
        mgr.persist_live_cwd("shell-with-muse", &sess, false, &gone);
        let meta = mgr.store.read_session("shell-with-muse").unwrap().unwrap();
        assert!(meta.resume_as_muse, "one transient miss must not downgrade");
        mgr.persist_live_cwd("shell-with-muse", &sess, false, &gone);
        let meta = mgr.store.read_session("shell-with-muse").unwrap().unwrap();
        assert!(!meta.resume_as_muse, "sustained absence downgrades");
    }

    /// Serializes the `XDG_DATA_HOME`-pointing Muse tests below: the env
    /// var is process-wide, so two of them running in parallel would scan
    /// each other's synthetic stores.
    #[cfg(unix)]
    static MUSE_STORE_ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Point Muse's session-store discovery (`XDG_DATA_HOME`) at a
    /// synthetic fixture for one test, restoring the previous value on
    /// drop — including on panic.
    #[cfg(unix)]
    struct MuseStoreEnv(Option<OsString>);

    #[cfg(unix)]
    impl MuseStoreEnv {
        fn point_at(path: &Path) -> Self {
            let previous = std::env::var_os("XDG_DATA_HOME");
            std::env::set_var("XDG_DATA_HOME", path);
            Self(previous)
        }
    }

    #[cfg(unix)]
    impl Drop for MuseStoreEnv {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("XDG_DATA_HOME", value),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
        }
    }

    /// Write one synthetic Muse store entry under
    /// `$XDG_DATA_HOME/muse/sessions/YYYY/MM/DD/<id>/session.jsonl`, bound
    /// to `workspace_root` and the CLI `pid` — the two facts the recording
    /// scan matches on (see `crate::muse::find_session_for_pids`).
    #[cfg(unix)]
    fn write_muse_store_session(xdg: &Path, workspace_root: &Path, pid: u32, id: &str) {
        let day = xdg
            .join("muse")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("20");
        let session_dir = day.join(id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let root = workspace_root.to_string_lossy().into_owned();
        let lines = [
            serde_json::json!({
                "schema_version": 1,
                "stream": {"kind": "session", "id": id},
                "sequence": 3,
                "recorded_at": 1000,
                "payload_type": "runtime.session.metadata",
                "payload": {"kind": "metadata", "record": {"workspace_root": root}},
            }),
            serde_json::json!({
                "schema_version": 1,
                "stream": {"kind": "session", "id": id},
                "sequence": 4,
                "recorded_at": 1001,
                "payload_type": "runtime.session.route_facts",
                "payload": {"kind": "route_facts", "record": {"pid": pid}},
            }),
        ];
        let body = lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(session_dir.join("session.jsonl"), body).unwrap();
    }

    /// A shell pane that has just `cd`ed to `target` (canonical), plus the
    /// fake process table of a hand-started Muse under it. The Muse pid
    /// is absurd on purpose: discovery runs against the synthetic table
    /// and store, so no real Muse process can collide.
    #[cfg(unix)]
    fn shell_after_cd_with_fake_muse(
        mgr: &SessionManager,
        name: &str,
        target: &Path,
    ) -> (Arc<PtySession>, Vec<crate::procinfo::ProcEntry>, u32) {
        use crate::procinfo::ProcEntry;

        let sess = mgr.create(name, "/tmp", SessionKind::Shell).unwrap();
        sess.write(format!("cd '{}'\n", target.display()).as_bytes())
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sess.live_cwd() != Some(target.to_path_buf()) {
            assert!(std::time::Instant::now() < deadline, "shell never cd'd");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let root = sess.pid().expect("a live shell has a pid");
        let muse_pid = u32::MAX - 1;
        let table = vec![
            ProcEntry { pid: root, ppid: 1, comm: "bash".into(), rss_kb: 0 },
            ProcEntry {
                pid: muse_pid,
                ppid: root,
                comm: "muse-bin-1.1.1-R2514.1".into(),
                rss_kb: 0,
            },
        ];
        (sess, table, muse_pid)
    }

    #[test]
    #[cfg(unix)]
    fn muse_recording_uses_the_cwd_captured_in_the_same_pass() {
        // The same-tick trap: the user `cd`s and hand-starts Muse inside
        // one snapshot interval. The metadata component updates the stored
        // cwd in this pass, but the meta it started from still names the
        // old folder — a recording scan bound to that stale cwd misses the
        // conversation (bound to the new folder) and, because final
        // snapshots never scan, a shutdown right after loses the id for
        // good. The scan must use the cwd captured in this pass.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let name = "shell-with-muse-same-pass";
        let target = std::fs::canonicalize(dir.path()).unwrap();
        let (sess, table, muse_pid) = shell_after_cd_with_fake_muse(&mgr, name, &target);

        let xdg = tempdir().unwrap();
        let session_id = "01a08f86-013a-7a13-9a1f-6298f3efe1d1";
        write_muse_store_session(xdg.path(), &target, muse_pid, session_id);
        let _lock = MUSE_STORE_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = MuseStoreEnv::point_at(xdg.path());

        let outcome = mgr.persist_one(name, &sess, false, &table);
        assert_eq!(outcome.metadata, ComponentOutcome::Saved);
        assert_eq!(
            outcome.recording,
            ComponentOutcome::Saved,
            "cd + hand-started Muse in one tick must record in that tick: {outcome:?}"
        );
        let recording = mgr
            .store
            .read_claude(name)
            .unwrap()
            .expect("the recording must land in the same pass");
        assert_eq!(recording.session_id, session_id);
        assert_eq!(recording.agent_kind, Some(SessionKind::Muse));
        assert_eq!(recording.cwd, target);
        let meta = mgr.store.read_session(name).unwrap().unwrap();
        assert_eq!(meta.cwd, target);
        assert!(meta.resume_as_muse);
        mgr.remove(name).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn muse_recording_survives_a_failed_metadata_write_in_the_same_pass() {
        // Component independence with the coherent cwd: when the metadata
        // write itself fails, the recording component must still run —
        // and still bind by the cwd captured in this pass, not the stale
        // pre-update `meta.cwd`. The failure is the outcome; it neither
        // skips nor mis-binds the recording.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let name = "shell-with-muse-metadata-fails";
        let target = std::fs::canonicalize(dir.path()).unwrap();
        let (sess, table, muse_pid) = shell_after_cd_with_fake_muse(&mgr, name, &target);

        let xdg = tempdir().unwrap();
        let session_id = "01a08f86-013a-7a13-9a1f-6298f3efe1d1";
        write_muse_store_session(xdg.path(), &target, muse_pid, session_id);
        let _lock = MUSE_STORE_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = MuseStoreEnv::point_at(xdg.path());

        // Break ONLY the metadata write: the sessions dir goes read-only
        // (reads still work; the atomic temp creation cannot).
        let sessions_dir = dir.path().join("sessions");
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let outcome = mgr.persist_one(name, &sess, false, &table);
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            matches!(outcome.metadata, ComponentOutcome::Failed(_)),
            "the metadata write must fail: {outcome:?}"
        );
        assert_eq!(
            outcome.recording,
            ComponentOutcome::Saved,
            "a failed metadata write must not skip or mis-bind the recording: {outcome:?}"
        );
        let recording = mgr
            .store
            .read_claude(name)
            .unwrap()
            .expect("the recording must land despite the metadata failure");
        assert_eq!(recording.session_id, session_id);
        assert_eq!(recording.agent_kind, Some(SessionKind::Muse));
        assert_eq!(recording.cwd, target);
        mgr.remove(name).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn restore_does_not_spawn_when_kind_normalization_cannot_be_persisted() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "blocked-normalize".to_string(),
                cwd: dir.path().to_path_buf(),
                kind: SessionKind::Shell,
                updated: 1,
                title: None,
                resume_as_claude: true,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        let sessions_dir = dir.path().join("sessions");
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore().unwrap();
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(mgr.names().is_empty());
        let meta = store.read_session("blocked-normalize").unwrap().unwrap();
        assert_eq!(meta.kind, SessionKind::Shell);
        assert!(meta.resume_as_claude);
    }

    #[test]
    fn live_resume_flag_does_not_change_a_shells_runtime_kind() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "live-shell";
        let to = "renamed-shell";
        mgr.create(from, dir.path(), SessionKind::Shell).unwrap();
        let mut meta = mgr.store.read_session(from).unwrap().unwrap();
        meta.resume_as_claude = true;
        mgr.store.write_session(&meta).unwrap();
        let before = mgr.session(from).unwrap();

        assert_eq!(mgr.session_infos().unwrap()[0].kind, "shell");
        assert!(mgr.set_run_state(from, "claude").is_err());
        assert!(mgr.set_run_state(from, "suspend-failed").is_err());
        assert!(mgr.suspend(from, SuspendOrigin::Manual).is_err());
        let info = mgr.rename(from, to).unwrap();
        let after = mgr.session(to).unwrap();
        assert_eq!(info.kind, "shell");
        assert_eq!(before.pid(), after.pid());
        assert!(Arc::ptr_eq(&before, &after));
    }

    #[test]
    #[cfg(unix)]
    fn shell_fallback_and_retrying_sessions_refuse_suspend() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");

        for state in ["claude-retrying", "shell-fallback"] {
            session.set_run_state(Some(state.into()));
            let error = mgr.suspend("agent", SuspendOrigin::Manual).unwrap_err();
            assert!(error.to_string().contains(state));
            assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        }
    }

    #[test]
    #[cfg(unix)]
    fn memory_suspend_tracks_pending_until_manual_override_and_resume() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");

        mgr.suspend("agent", SuspendOrigin::Pressure).unwrap();
        wait_for_output(&session, b"SUSPEND_SIGNAL");
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
        assert_ne!(session.memory_suspend_started_ms(), 0);
        assert!(
            mgr.store.read_session("agent").unwrap().unwrap().run_state.is_none(),
            "a pressure park must not become a durable user freeze"
        );

        session.set_run_state(Some("suspended".into()));
        mgr.suspend("agent", SuspendOrigin::Manual).unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
        assert_eq!(session.memory_suspend_started_ms(), 0);
        assert_eq!(
            mgr.store.read_session("agent").unwrap().unwrap().run_state.as_deref(),
            Some("suspended")
        );
        mgr.snapshot().unwrap();
        assert_eq!(
            mgr.store.read_session("agent").unwrap().unwrap().run_state.as_deref(),
            Some("suspended"),
            "a later snapshot must keep the manual freeze"
        );

        assert!(mgr.resume("agent", ResumeCause::Manual).unwrap());
        wait_for_output(&session, b"RESUME_SIGNAL");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert!(mgr.store.read_session("agent").unwrap().unwrap().run_state.is_none());
    }

    #[test]
    #[cfg(unix)]
    fn memory_candidates_join_live_state_persisted_identity_and_charge() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        mgr.store
            .write_claude(
                "agent",
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "resume-id".into(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();

        let candidates = mgr.memory_candidates(&HashMap::from([("agent".to_string(), 321)]));
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(
            (candidate.name.as_str(), candidate.memory_kb),
            ("agent", 321)
        );
        assert!(candidate.is_agent && candidate.running && candidate.has_resume_id);
        assert!(!candidate.suspended);
        assert_eq!(candidate.last_used_ms, session.last_used_ms());

        session.claim_suspend(SuspendOrigin::Manual).unwrap();
        assert!(mgr.memory_candidates(&HashMap::new())[0].suspended);
    }

    #[test]
    #[cfg(unix)]
    fn host_pressure_candidates_ignore_output_but_protect_recent_user_input() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent_with_slot(&mgr, "background", 1);
        record_resume_id(&mgr, "background", dir.path());

        let eligible_at = session.last_user_ms() + RECENT_USE_MS;
        session.write(b"noisy-background-output\n").unwrap();
        wait_for_output(&session, b"INPUT:noisy-background-output");
        assert_eq!(
            mgr.host_pressure_candidates(
                eligible_at,
                &HashMap::from([("background".to_string(), 321)]),
            )
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect::<Vec<_>>(),
            vec!["background"],
            "PTY output must not refresh host-pressure recency",
        );

        mgr.write("background", b"actual-user-input\n").unwrap();
        wait_for_output(&session, b"INPUT:actual-user-input");
        mgr.create("foreground-shell", dir.path(), SessionKind::Shell)
            .unwrap();
        mgr.focus_session("foreground-shell").unwrap();
        let too_recent = session.last_user_ms() + RECENT_USE_MS - 1;
        assert!(
            mgr.host_pressure_candidates(
                too_recent,
                &HashMap::from([("background".to_string(), 321)]),
            )
            .is_empty(),
            "actual user input must retain the 120-second protection",
        );
    }

    #[test]
    fn foreground_slot_remains_excluded_after_rename() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "foreground-before-rename";
        let to = "foreground-after-rename";
        mgr.create(from, dir.path(), SessionKind::Shell).unwrap();
        assert!(!mgr.focus_session(from).unwrap());
        let slot = mgr.store.read_session(from).unwrap().unwrap().slot;

        mgr.rename(from, to).unwrap();
        let session = mgr.session(to).unwrap();
        session.set_run_state(Some("claude".into()));
        let mut meta = mgr.store.read_session(to).unwrap().unwrap();
        meta.kind = SessionKind::Claude;
        mgr.store.write_session(&meta).unwrap();
        record_resume_id(&mgr, to, dir.path());

        assert_eq!(mgr.store.read_session(to).unwrap().unwrap().slot, slot);
        assert!(
            mgr.host_pressure_candidates(
                session.last_user_ms() + RECENT_USE_MS,
                &HashMap::from([(to.to_string(), 321)]),
            )
            .is_empty(),
            "the stable foreground slot must survive a name change",
        );
        mgr.remove(to).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn host_pressure_candidates_keep_existing_automatic_safety_exclusions() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let eligible = fake_agent_with_slot(&mgr, "eligible", 1);
        let manual = fake_agent_with_slot(&mgr, "manual", 2);
        let retrying = fake_agent_with_slot(&mgr, "retrying", 3);
        let missing_id = fake_agent_with_slot(&mgr, "missing-id", 4);
        mgr.create("shell", dir.path(), SessionKind::Shell).unwrap();
        record_resume_id(&mgr, "eligible", dir.path());
        record_resume_id(&mgr, "manual", dir.path());
        record_resume_id(&mgr, "retrying", dir.path());
        manual.claim_suspend(SuspendOrigin::Manual).unwrap();
        retrying.set_run_state(Some("claude-retrying".into()));

        let now_ms = [
            eligible.last_user_ms(),
            manual.last_user_ms(),
            retrying.last_user_ms(),
            missing_id.last_user_ms(),
        ]
        .into_iter()
        .max()
        .unwrap()
            + RECENT_USE_MS;
        assert_eq!(
            mgr.host_pressure_candidates(
                now_ms,
                &HashMap::from([
                    ("eligible".to_string(), 1),
                    ("manual".to_string(), 2),
                    ("retrying".to_string(), 3),
                    ("missing-id".to_string(), 4),
                    ("shell".to_string(), 5),
                ]),
            )
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect::<Vec<_>>(),
            vec!["eligible"],
        );
    }

    #[test]
    #[cfg(unix)]
    fn protected_sessions_are_never_automatic_suspend_candidates() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let guarded = fake_agent_with_slot(&mgr, "guarded", 1);
        let open = fake_agent_with_slot(&mgr, "open", 2);
        let manual = fake_agent_with_slot(&mgr, "manual-check", 3);
        record_resume_id(&mgr, "guarded", dir.path());
        record_resume_id(&mgr, "open", dir.path());
        record_resume_id(&mgr, "manual-check", dir.path());

        // Unknown sessions are refused before anything is written.
        assert!(mgr.set_protected("missing", true).is_err());

        mgr.set_protected("guarded", true).unwrap();
        mgr.set_protected("manual-check", true).unwrap();
        assert!(
            mgr.session_infos().unwrap().into_iter().find(|info| info.name == "guarded").unwrap().protected,
            "protection must ride the authoritative SessionInfo",
        );
        assert!(
            mgr.store.read_session("guarded").unwrap().unwrap().protected,
            "protection must persist across daemon restarts",
        );

        let now_ms = guarded
            .last_user_ms()
            .max(open.last_user_ms())
            .max(manual.last_user_ms())
            + RECENT_USE_MS;
        let mem = HashMap::from([
            ("guarded".to_string(), 999),
            ("open".to_string(), 1),
            ("manual-check".to_string(), 1),
        ]);
        // The flag stays visible on the candidate so guardians can report why
        // they skipped it; selection itself must exclude it.
        assert!(
            mgr.memory_candidates(&mem).iter().any(|candidate| candidate.name == "guarded" && candidate.protected),
        );
        assert_eq!(
            mgr.host_pressure_candidates(now_ms, &mem)
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect::<Vec<_>>(),
            vec!["open"],
            "a protected pane must never be an automatic suspend candidate",
        );

        let error = mgr.suspend_for_memory("guarded", now_ms).unwrap_err();
        assert!(error.to_string().contains("protected"), "{error}");
        let error = mgr.suspend_for_pressure_with_clock("guarded", || now_ms).unwrap_err();
        assert!(error.to_string().contains("protected"), "{error}");
        assert_eq!(guarded.suspend_origin(), SuspendOrigin::None);

        // Protection only blocks the automatic path: an explicit freeze still
        // parks the pane.
        mgr.suspend("manual-check", SuspendOrigin::Manual).unwrap();
        assert_eq!(manual.suspend_origin(), SuspendOrigin::Manual);

        // Clearing protection re-admits the pane to the automatic path.
        mgr.set_protected("guarded", false).unwrap();
        assert!(
            !mgr.session_infos().unwrap().into_iter().find(|info| info.name == "guarded").unwrap().protected,
        );
        let mut names = mgr
            .host_pressure_candidates(now_ms, &mem)
            .iter()
            .map(|candidate| candidate.name.clone())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, vec!["guarded".to_string(), "open".to_string()]);
    }

    #[test]
    #[cfg(unix)]
    fn automatic_pressure_suspend_rechecks_liveness_under_the_transition_lock() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());

        session.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session.is_alive() {
            assert!(std::time::Instant::now() < deadline, "agent never exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let error = mgr.suspend_for_pressure("agent").unwrap_err();
        assert!(error.to_string().contains("no such session"));
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert_eq!(session.memory_suspend_started_ms(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn memory_policy_preserves_the_foreground_at_selection_and_recheck() {
        // The host policy already preserved the foreground slot; the memory
        // policy must too, both when candidates are snapshot and when the
        // final recheck runs after any snapshot delay.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());

        mgr.focus_session("agent").unwrap();
        let eligible_at = session.last_used_ms() + RECENT_USE_MS;
        let candidates = mgr.memory_candidates(&HashMap::from([("agent".to_string(), 10)]));
        assert!(candidates[0].foreground, "the focused slot is reported");
        assert!(
            crate::memory_guardian::select_candidate(eligible_at, &candidates).is_none(),
            "selection must skip the foreground pane",
        );

        let error = mgr.suspend_for_memory("agent", eligible_at).unwrap_err();
        assert!(error.to_string().contains("foreground"), "{error}");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        // Manual freeze of the foreground pane is a different path and
        // stays available.
        mgr.suspend("agent", SuspendOrigin::Manual).unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
    }

    #[test]
    #[cfg(unix)]
    fn bound_suspend_rejects_a_replaced_incarnation() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());
        let eligible_at = session.last_used_ms() + RECENT_USE_MS;

        let selected = mgr.memory_candidates(&HashMap::from([("agent".to_string(), 10)]));
        let bound = BoundCandidate {
            name: selected[0].name.clone(),
            slot: selected[0].slot,
            incarnation: selected[0].incarnation,
            pid: selected[0].pid,
            pid_start_time: selected[0].pid_start_time,
        };

        // A new live session reusing the same name and slot is a different
        // incarnation: the stale bound selection must not park it.
        let replacement = fake_agent_with_slot(&mgr, "agent", 1);
        let error = mgr.suspend_for_memory_bound(&bound, eligible_at).unwrap_err();
        assert!(error.to_string().contains("incarnation"), "{error}");
        assert_eq!(replacement.suspend_origin(), SuspendOrigin::None);
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        // Even a forged bound matching the replacement's name, slot and
        // child pid must fail on the incarnation alone: a recreated
        // session can reuse all three (and the freed allocation address
        // a raw-pointer identity would have compared).
        let forged = BoundCandidate {
            pid: replacement.pid(),
            ..bound.clone()
        };
        let error = mgr.suspend_for_memory_bound(&forged, eligible_at).unwrap_err();
        assert!(error.to_string().contains("incarnation"), "{error}");
        assert_eq!(replacement.suspend_origin(), SuspendOrigin::None);
    }

    #[test]
    #[cfg(unix)]
    fn bound_suspend_parks_the_unchanged_incarnation() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());
        let eligible_at = session.last_used_ms() + RECENT_USE_MS;

        let selected = mgr.memory_candidates(&HashMap::from([("agent".to_string(), 10)]));
        let bound = BoundCandidate {
            name: selected[0].name.clone(),
            slot: selected[0].slot,
            incarnation: selected[0].incarnation,
            pid: selected[0].pid,
            pid_start_time: selected[0].pid_start_time,
        };
        mgr.suspend_for_memory_bound(&bound, eligible_at).unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
    }

    #[test]
    #[cfg(unix)]
    fn bound_suspend_refuses_unbound_and_stale_pid_start_identity() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());
        let eligible_at = session.last_used_ms() + RECENT_USE_MS;

        let selected = mgr.memory_candidates(&HashMap::from([("agent".to_string(), 10)]));
        let bound = BoundCandidate {
            name: selected[0].name.clone(),
            slot: selected[0].slot,
            incarnation: selected[0].incarnation,
            pid: selected[0].pid,
            pid_start_time: selected[0].pid_start_time,
        };

        // An unbound selection (no proved incarnation) never parks, even
        // when every other field matches the live session.
        let unbound = BoundCandidate {
            incarnation: 0,
            ..bound.clone()
        };
        let error = mgr.suspend_for_memory_bound(&unbound, eligible_at).unwrap_err();
        assert!(error.to_string().contains("incarnation"), "{error}");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        // A pid start identity from a previous holder of the pid number
        // refuses the park under the same incarnation.
        let stale_pid = BoundCandidate {
            pid_start_time: Some(u64::MAX),
            ..bound.clone()
        };
        let error = mgr.suspend_for_memory_bound(&stale_pid, eligible_at).unwrap_err();
        assert!(error.to_string().contains("incarnation"), "{error}");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        // Control: the unchanged bound selection still parks, so both
        // refusals above were the identity recheck, not a broken setup.
        mgr.suspend_for_memory_bound(&bound, eligible_at).unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
    }

    #[test]
    #[cfg(unix)]
    fn shadow_candidates_fail_closed_without_an_idleness_signal() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());

        let candidates = mgr.shadow_candidates(
            &HashMap::from([("agent".to_string(), 10)]),
            true,
        );
        assert_eq!(candidates.len(), 1);
        assert!(!candidates[0].agent_idle_verified);
        assert!(candidates[0].child_work_outstanding);
        assert!(candidates[0].reading_complete);
        assert!(candidates[0].recording_valid);

        // Even hours later the advisory policy names nothing: silence is
        // not verified idleness, and shadow computation never signals.
        let recommendations = crate::memory_guardian::recommend(
            session.last_used_ms() + 2 * 60 * 60 * 1000,
            9_000,
            1_000,
            &candidates,
            &crate::memory_guardian::ShadowHistory::default(),
        );
        assert!(recommendations.is_empty());
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
    }

    #[test]
    #[cfg(unix)]
    fn output_waiting_on_a_saturated_subscriber_blocks_memory_suspend() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        mgr.store
            .write_claude(
                "agent",
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "resume-id".into(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();

        // Never drain this receiver. Queue-capacity separately-flushed frames
        // fill the bounded subscriber queue; the next reaches the ring and then
        // blocks in fan-out. The final guardian check must still see that output.
        let (_id, _backlog, saturated_rx) = session.subscribe();
        for i in 0..crate::pty::SUBSCRIBER_QUEUE_DEPTH {
            let before_written = session.scrollback_written();
            session.write(format!("fill-{i}\n").as_bytes()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while session.scrollback_written() == before_written {
                assert!(
                    std::time::Instant::now() < deadline,
                    "fill frame {i} never flushed"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        session.write(b"blocked-fanout\n").unwrap();
        wait_for_output(&session, b"INPUT:blocked-fanout");

        // The batcher is now stuck delivering the preceding frame. A later
        // pty read must still publish activity before it queues behind that
        // batcher; otherwise a long-lived wedged subscriber can make genuinely
        // fresh output look idle to the guardian.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let before_queued_output = session.last_used_ms();
        session.write(b"queued-behind-fanout\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session.last_used_ms() <= before_queued_output {
            assert!(
                std::time::Instant::now() < deadline,
                "raw pty output queued behind fan-out never published activity"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let error = mgr
            .suspend_for_memory("agent", before_queued_output + RECENT_USE_MS)
            .expect_err("output queued behind fan-out must defeat the final suspend claim");
        assert!(error.to_string().contains("recent activity"));
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        drop(saturated_rx);
    }

    #[test]
    #[cfg(unix)]
    fn memory_pending_reports_the_earliest_unconfirmed_memory_suspend() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let first = fake_agent(&mgr, "first");
        let second = fake_agent(&mgr, "second");
        first.claim_suspend(SuspendOrigin::Pressure).unwrap();
        first.set_memory_suspend_started_ms(20);
        second.claim_suspend(SuspendOrigin::Pressure).unwrap();
        second.set_memory_suspend_started_ms(10);
        assert_eq!(mgr.memory_suspend_pending_since(), Some(10));

        second.set_run_state(Some("suspended".into()));
        assert_eq!(mgr.memory_suspend_pending_since(), Some(20));
        first.claim_suspend(SuspendOrigin::Manual).unwrap();
        assert_eq!(mgr.memory_suspend_pending_since(), None);
    }

    #[test]
    fn cgroup_memory_sample_is_absent_when_containment_is_disabled() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        assert_eq!(mgr.cgroup_memory_sample().unwrap(), None);
    }

    #[test]
    fn memory_details_on_empty_manager_is_unavailable_not_zeroed() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let report = mgr.memory_details().unwrap();
        assert_eq!(report.source, amber_core::proto::MEMORY_SOURCE_UNAVAILABLE);
        assert_eq!(report.sessions_total, 0);
        assert!(report.sessions.is_empty());
        assert_eq!(report.charged_kib, None);
        assert_eq!(report.anon_kib, None);
        assert!(report.sampled_at_ms > 0);
    }

    #[test]
    fn enabled_cgroup_requires_an_aggregate_memory_sample() {
        let error = require_cgroup_aggregate(None).unwrap_err();
        assert!(error.to_string().contains("aggregate memory.current"));
        assert_eq!(require_cgroup_aggregate(Some(321)).unwrap(), 321);
    }

    #[test]
    #[cfg(unix)]
    fn focus_resumes_memory_origin_but_not_manual_origin() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();

        assert!(mgr.focus_session("agent").unwrap());
        wait_for_output(&session, b"RESUME_SIGNAL");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        session.claim_suspend(SuspendOrigin::Manual).unwrap();
        assert!(!mgr.focus_session("agent").unwrap());
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
    }

    #[test]
    #[cfg(unix)]
    fn input_resumes_memory_but_is_rejected_while_manual() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();

        mgr.write("agent", b"memory-input\n").unwrap();
        wait_for_output(&session, b"RESUME_SIGNAL");
        wait_for_output(&session, b"INPUT:memory-input");

        session.claim_suspend(SuspendOrigin::Manual).unwrap();
        let error = mgr.write("agent", b"forbidden-input\n").unwrap_err();
        assert!(error.to_string().contains("manually suspended"));
        assert!(!session
            .scrollback()
            .windows(b"forbidden-input".len())
            .any(|bytes| bytes == b"forbidden-input"));
    }

    #[test]
    #[cfg(unix)]
    fn pressure_pending_rejects_input_instead_of_crossing_the_freeze() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        // A pressure park has been claimed but the supervisor has not
        // reported `suspended` yet (run_state is still `claude`): the
        // phase is in flight, so admission must refuse whole rather
        // than queue bytes for the next phase.
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();

        let error = mgr.admit_input("agent", b"too-early\n").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("suspended"), "unexpected error: {message}");
        assert!(!message.contains("manually"), "pressure refusal mislabelled: {message}");
        assert!(session.input_outstanding_bytes() == 0, "refused bytes were queued anyway");
    }

    /// A `fake_agent` whose pty slave the child itself switches to raw
    /// mode (`stty raw -echo`) before announcing READY. A canonical
    /// ldisc silently discards overlong input, so master writes
    /// complete against any reader, stopped or not — no wedge. In raw
    /// mode a stopped reader leaves the master's blocking `write`
    /// parked mid-chunk, which is the deterministic queue wedge these
    /// tests need. Running `stty` inside the pane (rather than flipping
    /// termios through `/proc/<pid>/fd/0`) keeps the fixture portable
    /// to macOS, and READY is printed only after `stty` succeeds, so
    /// waiting for it proves raw mode is live; a `stty` failure
    /// surfaces as a loud wait timeout, never a silent skip.
    #[cfg(all(test, unix))]
    fn fake_raw_agent(mgr: &SessionManager, name: &str) -> Arc<PtySession> {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-c");
        cmd.arg(
            "stty raw -echo || exit 99; \
             trap 'printf RESUME_SIGNAL\\n' USR2; \
             trap 'printf SUSPEND_SIGNAL\\n' USR1; \
             printf READY\\n; \
             while :; do \
               if IFS= read -r line; then printf 'INPUT:%s\\n' \"$line\"; \
               else sleep 0.05; fi; \
             done",
        );
        let session = Arc::new(PtySession::spawn(cmd, 24, 80, 4096).unwrap());
        wait_for_output(&session, b"READY");
        mgr.store
            .write_session(&SessionMeta {
                name: name.to_string(),
                cwd: PathBuf::from("/tmp"),
                kind: SessionKind::Claude,
                updated: 1,
                title: None,
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        session.set_run_state(Some("claude".into()));
        mgr.sessions
            .lock()
            .unwrap()
            .insert(name.to_string(), Arc::clone(&session));
        session
    }

    /// The one-letter process state of `pid` (Linux `/proc` first, then
    /// `ps` so macOS needs no procfs). `None` only when the state cannot
    /// be read at all — callers assert on that instead of skipping.
    #[cfg(all(test, unix))]
    fn process_state(pid: u32) -> Option<String> {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            let state = stat
                .rsplit_once(") ")
                .map(|(_, rest)| rest.split_whitespace().next().unwrap_or_default().to_string());
            if state.as_deref().is_some_and(|s| !s.is_empty()) {
                return state;
            }
        }
        let out = std::process::Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .chars()
            .next()
            .map(|c| c.to_string())
    }

    /// Stop `pid` and wait until the stop has actually taken effect.
    /// `kill(SIGSTOP)` only queues the signal: admitting immediately
    /// can race a still-running reader, whose canonical line discipline
    /// happily discards overlong input and lets the queue "drain" into
    /// the void. Polling process state makes the wedge deterministic
    /// on Linux and macOS alike; an unreadable state is a loud failure,
    /// never a silent pass.
    #[cfg(all(test, unix))]
    fn stop_and_wait_stopped(pid: u32) {
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
        assert_eq!(rc, 0, "SIGSTOP failed for pid {pid}");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match process_state(pid) {
                Some(state) if state.starts_with('T') || state.starts_with('t') => return,
                Some(_) => {}
                None => panic!("cannot read the state of pid {pid} to confirm SIGSTOP"),
            }
            assert!(std::time::Instant::now() < deadline, "child {pid} never stopped");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Prove the wedge is real before a test asks for a freeze or a
    /// phase change: every admitted frame stays `Pending` and every
    /// admitted byte stays outstanding for a bounded settle window
    /// while the child is stopped. Polling (not one fixed sleep) so a
    /// late-starting queue worker cannot masquerade as wedged, and a
    /// frame that completes against the stopped child fails here at
    /// once — the `Pending` half of the `Partial`-vs-`Pending` proof
    /// in `phase_change_cancels_queued_suffix_but_keeps_queue_open`.
    #[cfg(all(test, unix))]
    fn assert_wedged_pending(
        session: &PtySession,
        expected_outstanding: usize,
        tickets: &[crate::input_queue::Ticket],
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let settle_until = std::time::Instant::now() + Duration::from_millis(300);
        loop {
            for ticket in tickets {
                assert_eq!(
                    ticket.outcome(),
                    crate::input_queue::TicketOutcome::Pending,
                    "frame completed against a stopped child: {ticket:?}"
                );
            }
            assert_eq!(
                session.input_outstanding_bytes(),
                expected_outstanding,
                "queued bytes drained against a stopped child"
            );
            if std::time::Instant::now() >= settle_until {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "input queue never settled into a wedge"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[cfg(unix)]
    fn suspend_refuses_while_input_queued_and_preserves_future_input() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_raw_agent(&mgr, "agent");
        let pid = session.pid().expect("fake agent pid");
        // READY (waited for inside `fake_raw_agent`, printed only after
        // `stty raw -echo` succeeded) proves the slave is raw. Stop the
        // reader, then queue a frame that cannot drain: in raw mode a
        // stopped reader leaves the master write parked mid-chunk, so
        // the frame stays queued/in-flight indefinitely — no platform
        // skip, on Linux or macOS.
        stop_and_wait_stopped(pid);
        let mut big = vec![b'x'; 128 * 1024];
        big.push(b'\n');
        let ticket = mgr.admit_input("agent", &big).unwrap();
        assert_eq!(session.input_outstanding_bytes(), big.len());
        // Let the worker reach its blocked write, then prove the wedge
        // is real (frame still Pending, nothing drained) before asking
        // for the freeze.
        assert_wedged_pending(&session, big.len(), std::slice::from_ref(&ticket));

        // The freeze must refuse atomically and visibly…
        let error = mgr.suspend("agent", SuspendOrigin::Manual).unwrap_err();
        assert!(
            error.to_string().contains("queued input"),
            "unexpected suspend error: {error}"
        );
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert_eq!(session.run_state().as_deref(), Some("claude"));

        // …the queued frame still lands in the phase it was admitted
        // to once the reader resumes…
        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
        assert_eq!(rc, 0, "SIGCONT to fake agent failed");
        assert_eq!(ticket.wait(), crate::input_queue::TicketOutcome::Written);

        // …and with the queue drained the same freeze now succeeds,
        // after which resume reopens future input on the same pty.
        mgr.suspend("agent", SuspendOrigin::Manual).unwrap();
        wait_for_output(&session, b"SUSPEND_SIGNAL");
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
        // The real supervisor confirms the park before a resume can
        // signal it back.
        assert!(mgr.set_run_state_report("agent", "suspended", 1).unwrap());
        assert!(mgr.resume("agent", ResumeCause::Manual).unwrap());
        wait_for_output(&session, b"RESUME_SIGNAL");
        mgr.write("agent", b"after-resume\n").unwrap();
        wait_for_output(&session, b"INPUT:after-resume");
    }

    #[test]
    #[cfg(unix)]
    fn manual_suspend_refuses_fast_while_input_busy_without_claim_or_write() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        // A frame far larger than the pty buffer: the queue worker
        // cannot have written it all before the freeze is requested,
        // so the queue is honestly busy without wedging the child.
        let mut big = vec![b'x'; 512 * 1024 - 1];
        big.push(b'\n');
        let ticket = mgr.admit_input("agent", &big).unwrap();
        assert!(
            session.input_outstanding_bytes() > 0,
            "frame already drained; busy-case setup invalid"
        );

        // The freeze must fail fast — never wait under the transition
        // guard for the queue to drain — and refuse before any claim
        // or persisted write, so nothing is left behind to signal a
        // stale pid or resurrect as a durable freeze.
        let started = std::time::Instant::now();
        let error = mgr.suspend("agent", SuspendOrigin::Manual).unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            error.to_string().contains("queued input"),
            "unexpected suspend error: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "busy freeze waited under the transition guard: {elapsed:?}"
        );
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert_eq!(session.memory_suspend_started_ms(), 0);
        assert_eq!(
            mgr.store.read_session("agent").unwrap().unwrap().run_state,
            None,
            "busy refusal must not persist a manual freeze"
        );
        assert!(
            !session
                .scrollback()
                .windows(b"SUSPEND_SIGNAL".len())
                .any(|bytes| bytes == b"SUSPEND_SIGNAL"),
            "busy refusal must not signal the supervisor"
        );

        // The queued frame still lands in its own phase…
        assert_eq!(ticket.wait(), crate::input_queue::TicketOutcome::Written);
        // …and the same freeze now succeeds on the drained queue. Success
        // here means kill(2) reached the live pid; the trap banner itself
        // is not asserted because the frame's echo flood can evict it
        // from the finite ring before a poll could see it.
        mgr.suspend("agent", SuspendOrigin::Manual).unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
    }

    #[test]
    #[cfg(unix)]
    fn automatic_suspend_refuses_fast_while_input_busy_without_claim() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());
        // Move the foreground away first; admission re-focuses this pane,
        // so focus is restored to the shell right after the frame lands
        // (a fast lock-only handoff, no spawn in the busy window).
        mgr.create("shell", dir.path(), SessionKind::Shell).unwrap();
        mgr.focus_session("shell").unwrap();
        let mut big = vec![b'x'; 512 * 1024 - 1];
        big.push(b'\n');
        let ticket = mgr.admit_input("agent", &big).unwrap();
        assert!(
            session.input_outstanding_bytes() > 0,
            "frame already drained; busy-case setup invalid"
        );
        // Admission focused this pane; move the foreground elsewhere
        // so the refusal below is the busy queue, not the foreground
        // gate.
        mgr.focus_session("shell").unwrap();
        let eligible_at = session.last_user_ms() + RECENT_USE_MS;

        let started = std::time::Instant::now();
        let error = mgr
            .suspend_for_pressure_with_clock("agent", || eligible_at)
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            error.to_string().contains("queued input"),
            "unexpected automatic suspend error: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "busy automatic freeze waited under the transition guard: {elapsed:?}"
        );
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert_eq!(session.memory_suspend_started_ms(), 0);
        assert!(
            !session
                .scrollback()
                .windows(b"SUSPEND_SIGNAL".len())
                .any(|bytes| bytes == b"SUSPEND_SIGNAL"),
            "busy refusal must not signal the supervisor"
        );

        assert_eq!(ticket.wait(), crate::input_queue::TicketOutcome::Written);
        // Success means kill(2) reached the live pid; the trap banner
        // itself is not asserted because the frame's echo flood can
        // evict it from the finite ring before a poll could see it.
        mgr.suspend_for_pressure_with_clock("agent", || eligible_at)
            .unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
    }

    #[test]
    #[cfg(unix)]
    fn host_candidate_identity_binds_incarnation_and_pid_start() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        record_resume_id(&mgr, "agent", dir.path());
        let eligible_at = session.last_user_ms() + RECENT_USE_MS;

        let candidates = mgr.host_pressure_candidates(
            eligible_at,
            &HashMap::from([("agent".to_string(), 10)]),
        );
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        // Explicit epoch + pid/start identity, captured exactly like
        // the memory candidate — no address cast anywhere.
        assert_eq!(candidate.incarnation, session.scrollback_epoch());
        assert_ne!(candidate.incarnation, 0);
        assert_eq!(candidate.pid, session.pid());
        assert_eq!(
            candidate.pid_start_time,
            session.pid().and_then(crate::procinfo::process_start_time),
        );

        let bound = BoundCandidate {
            name: candidate.name.clone(),
            slot: candidate.slot,
            incarnation: candidate.incarnation,
            pid: candidate.pid,
            pid_start_time: candidate.pid_start_time,
        };
        // A stale pid start identity (previous holder of the pid)
        // refuses the host-bound park under the same incarnation.
        let stale_pid_start = match candidate.pid_start_time {
            Some(start) => Some(start.wrapping_add(1)),
            None => Some(1),
        };
        let stale = BoundCandidate {
            pid_start_time: stale_pid_start,
            ..bound.clone()
        };
        let error = mgr
            .suspend_for_pressure_bound_with_clock(&stale, || eligible_at)
            .unwrap_err();
        assert!(error.to_string().contains("incarnation"), "{error}");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        // An unbound host selection (no proved incarnation) refuses too.
        let unbound = BoundCandidate {
            incarnation: 0,
            ..bound.clone()
        };
        let error = mgr
            .suspend_for_pressure_bound_with_clock(&unbound, || eligible_at)
            .unwrap_err();
        assert!(error.to_string().contains("incarnation"), "{error}");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        // Control: the unchanged bound selection still parks, so both
        // refusals above were the identity recheck, not a broken setup.
        mgr.suspend_for_pressure_bound_with_clock(&bound, || eligible_at)
            .unwrap();
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
    }

    #[test]
    #[cfg(unix)]
    fn phase_change_cancels_queued_suffix_but_keeps_queue_open() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_raw_agent(&mgr, "agent");
        assert!(mgr.set_run_state_report("agent", "claude", 1).unwrap());
        let pid = session.pid().expect("fake agent pid");
        // Raw mode is proven by the READY wait inside `fake_raw_agent`;
        // there is no platform skip on Linux or macOS.
        stop_and_wait_stopped(pid);
        let mut big = vec![b'y'; 256 * 1024];
        big.push(b'\n');
        let inflight = mgr.admit_input("agent", &big).unwrap();
        let pending = mgr.admit_input("agent", b"pending-suffix\n").unwrap();
        // Let the worker take the big frame in flight and block against
        // the stopped child, leaving the small frame behind it. Both
        // frames must still be Pending with every byte outstanding:
        // this is the Pending half of the proof — the phase change
        // below then aborts the in-flight frame between chunks
        // (`Partial`, some but not all bytes written) while the queued
        // frame is cancelled outright, never delivered.
        assert_wedged_pending(
            &session,
            big.len() + b"pending-suffix\n".len(),
            &[inflight.clone(), pending.clone()],
        );

        // The supervisor reports a phase change: the pending frame is
        // cancelled outright and the in-flight frame is aborted
        // between chunks — neither suffix crosses into the new phase.
        assert!(mgr.set_run_state_report("agent", "shell-fallback", 2).unwrap());
        assert_eq!(pending.wait(), crate::input_queue::TicketOutcome::Cancelled);

        let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
        assert_eq!(rc, 0, "SIGCONT to fake agent failed");
        match inflight.wait() {
            crate::input_queue::TicketOutcome::Partial { written, .. } => {
                // Partial, not Pending and not Written: the worker had
                // parked mid-write against the wedge (some chunks were
                // accepted by the pty) and the abort landed between
                // chunks, so the unwritten suffix never crossed.
                assert!(written > 0, "aborted frame wrote nothing before the phase change");
                assert!(written < big.len(), "suffix was fully delivered across the phase change");
            }
            other => panic!("expected Partial for the aborted frame, got {other:?}"),
        }

        // Future input on the continuing pty still flows (glued to
        // the aborted frame's raw residue, hence the loose needle),
        // and the cancelled pending frame never reached the child.
        mgr.write("agent", b"phase-after\n").unwrap();
        wait_for_output(&session, b"phase-after");
        assert!(!session
            .scrollback()
            .windows(b"pending-suffix".len())
            .any(|bytes| bytes == b"pending-suffix"));
    }

    #[test]
    #[cfg(unix)]
    fn failed_signal_restores_the_previous_origin_and_pending_clock() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();
        session.set_memory_suspend_started_ms(77);
        session.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session.is_alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "fake supervisor stayed alive"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert!(mgr.resume("agent", ResumeCause::Manual).is_err());
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
        assert_eq!(session.memory_suspend_started_ms(), 77);

        session.set_run_state(Some("claude".into()));
        assert!(mgr.suspend("agent", SuspendOrigin::Manual).is_err());
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
        assert_eq!(session.memory_suspend_started_ms(), 77);
    }

    #[test]
    #[cfg(unix)]
    fn focus_waits_for_an_in_progress_suspend_transition() {
        let dir = tempdir().unwrap();
        let mgr = Arc::new(SessionManager::new(dir.path()).unwrap());
        let session = fake_agent(&mgr, "agent");
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();
        let guard = session.lock_suspend_transition();
        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&mgr);
        std::thread::spawn(move || tx.send(worker.focus_session("agent")).unwrap());

        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err());
        drop(guard);
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap());
    }

    #[test]
    #[cfg(unix)]
    fn queued_focus_rechecks_identity_after_remove_finishes_teardown() {
        let dir = tempdir().unwrap();
        let mgr = Arc::new(SessionManager::new(dir.path()).unwrap());
        let session = fake_agent(&mgr, "agent");
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();

        // Hold the child-killer lock so remove owns the transition lock but
        // cannot finish. Focus then deterministically queues behind teardown.
        let killer = session.lock_killer_for_test();
        let (remove_tx, remove_rx) = mpsc::channel();
        let remover = Arc::clone(&mgr);
        std::thread::spawn(move || remove_tx.send(remover.remove("agent")).unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.suspend_transition_locked_for_test() {
            assert!(
                std::time::Instant::now() < deadline,
                "remove never entered teardown"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let exit_record = session.lock_exit_for_test();

        let (focus_tx, focus_rx) = mpsc::channel();
        let focuser = Arc::clone(&mgr);
        std::thread::spawn(move || focus_tx.send(focuser.focus_session("agent")).unwrap());
        assert!(focus_rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err());

        drop(killer);
        let premature_remove = remove_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .ok();
        let returned_early = premature_remove.is_some();
        drop(exit_record);
        match premature_remove {
            Some(result) => result.unwrap(),
            None => remove_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap(),
        }
        let error = focus_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap_err();

        assert!(
            !returned_early,
            "remove returned before child exit was confirmed"
        );
        assert!(
            error.to_string().contains("no such session"),
            "unexpected focus result: {error}"
        );
        assert!(mgr.session("agent").is_none());
        assert!(
            !session.is_alive(),
            "remove returned before the child exit was confirmed"
        );
    }

    #[test]
    #[cfg(unix)]
    fn session_infos_distinguishes_memory_from_manual_suspension() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();
        assert_eq!(
            mgr.session_infos().unwrap()[0].run_state.as_deref(),
            Some("resource-suspended")
        );

        session.claim_suspend(SuspendOrigin::Manual).unwrap();
        assert_eq!(
            mgr.session_infos().unwrap()[0].run_state.as_deref(),
            Some("suspended")
        );
    }

    #[test]
    fn restore_skips_a_poison_session_and_restores_the_healthy_ones() {
        // One unrestorable session (here: its scrollback path is a DIRECTORY,
        // so read_scrollback errors) must be logged and skipped — never abort
        // the whole restore, which would leave the daemon dead on startup
        // with zero sessions. Mirrors state.rs list_sessions' tolerance of
        // corrupt JSON.
        use amber_core::state::{SessionMeta, StateStore};
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        for name in ["good-a", "poison", "good-b"] {
            store
                .write_session(&SessionMeta {
                    name: name.to_string(),
                    cwd: PathBuf::from("/tmp"),
                    kind: SessionKind::Shell,
                    updated: 1,
                    title: None,
                    resume_as_claude: false,
                    resume_as_muse: false,
                    resume_as_codex: false,
                    resume_as_opencode: false,
                    run_state: None,
                    slot: 0,
                    protected: false,
                    memory_limit_mb: None,
                })
                .unwrap();
        }
        store.write_scrollback("good-a", b"history-a").unwrap();
        // The poison pill: a directory where the scrollback file should be.
        std::fs::create_dir_all(dir.path().join("scrollback/poison.bin")).unwrap();

        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore()
            .expect("restore must not abort on one bad session");
        assert_eq!(
            mgr.names(),
            vec!["good-a".to_string(), "good-b".to_string()],
            "healthy sessions restored, poison one skipped"
        );
        assert!(
            mgr.session("good-a")
                .unwrap()
                .scrollback()
                .windows(9)
                .any(|w| w == b"history-a"),
            "healthy session's scrollback preloaded"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn restore_skips_windows_unsafe_persisted_session_name_before_slot_repair() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "CON".to_string(),
                cwd: PathBuf::from("/tmp"),
                kind: SessionKind::Shell,
                updated: 1,
                title: None,
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 0,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();

        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore()
            .expect("invalid persisted name must be skipped, not abort restore");

        assert!(mgr.names().is_empty());
        assert_eq!(
            store.read_session("CON").unwrap().unwrap().slot,
            0,
            "validation happens before slot repair writes the unsafe record"
        );
    }

    #[test]
    fn set_run_state_stores_on_claude_and_surfaces_in_session_infos() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("amber-1-1-0-c", dir.path(), SessionKind::Claude)
            .unwrap();

        mgr.set_run_state("amber-1-1-0-c", "claude-retrying")
            .unwrap();
        let info = mgr
            .session_infos()
            .unwrap()
            .into_iter()
            .find(|i| i.name == "amber-1-1-0-c")
            .unwrap();
        assert_eq!(info.run_state.as_deref(), Some("claude-retrying"));
    }

    #[test]
    fn set_run_state_rejects_shell_unknown_and_bad_state() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("amber-1-1-0-s", "/tmp", SessionKind::Shell)
            .unwrap();
        mgr.create("amber-1-1-1-c", dir.path(), SessionKind::Claude)
            .unwrap();

        // Shell session: run_state does not apply.
        assert!(mgr.set_run_state("amber-1-1-0-s", "claude").is_err());
        // Unknown session.
        assert!(mgr.set_run_state("nope", "claude").is_err());
        // Invalid state string, even on a claude session.
        assert!(mgr.set_run_state("amber-1-1-1-c", "bogus").is_err());
    }

    #[test]
    fn shell_rename_keeps_pid_and_cgroup_slot() {
        // Spec §3.2: a shell moves tab in place — same pty, same child, same
        // scrollback; only the key and the store files change.
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.create("amber-1-1-0-a", "/tmp", SessionKind::Shell)
            .unwrap();
        let before = mgr.session("amber-1-1-0-a").unwrap();
        let slot = mgr
            .store
            .read_session("amber-1-1-0-a")
            .unwrap()
            .unwrap()
            .slot;

        let info = mgr.rename("amber-1-1-0-a", "amber-1-2-0-a").unwrap();

        assert_eq!(info.name, "amber-1-2-0-a");
        assert_eq!(mgr.names(), vec!["amber-1-2-0-a".to_string()]);
        let after = mgr.session("amber-1-2-0-a").unwrap();
        assert!(Arc::ptr_eq(&before, &after), "shell must keep its live pty");
        assert_eq!(before.pid(), after.pid(), "shell must keep its child");
        assert_eq!(info.slot, slot);
        assert!(cgroups.path().join(format!("session-{slot}")).is_dir());
        assert!(after.is_alive());
        assert!(dir.path().join("sessions/amber-1-2-0-a.json").exists());
        assert!(!dir.path().join("sessions/amber-1-1-0-a.json").exists());
    }

    #[test]
    fn agent_rename_respawns_but_keeps_cgroup_slot() {
        // Spec §3.2: a claude supervisor is env-bound to its name, so a rename
        // respawns it under the new name (same conversation resumes via the
        // migrated claude/<to>.json) — a NEW child, preserving cwd.
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.create("amber-1-1-0-c", dir.path(), SessionKind::Claude)
            .unwrap();
        let slot = mgr
            .store
            .read_session("amber-1-1-0-c")
            .unwrap()
            .unwrap()
            .slot;
        mgr.store
            .write_claude(
                "amber-1-1-0-c",
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "conv-42".to_string(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();
        let mut metadata = mgr.store.read_session("amber-1-1-0-c").unwrap().unwrap();
        metadata.title = Some("Agent build".into());
        mgr.store.write_session(&metadata).unwrap();
        let before = mgr.session("amber-1-1-0-c").unwrap();

        let info = mgr.rename("amber-1-1-0-c", "amber-1-2-0-c").unwrap();

        assert_eq!(info.name, "amber-1-2-0-c");
        assert_eq!(info.kind, "claude");
        assert_eq!(info.title.as_deref(), Some("Agent build"));
        assert_eq!(mgr.names(), vec!["amber-1-2-0-c".to_string()]);
        let after = mgr.session("amber-1-2-0-c").unwrap();
        assert!(!Arc::ptr_eq(&before, &after), "claude must be respawned");
        assert_ne!(before.pid(), after.pid(), "claude must get a fresh child");
        assert_eq!(info.slot, slot);
        assert_eq!(mgr.store.read_session("amber-1-2-0-c").unwrap().unwrap().title.as_deref(), Some("Agent build"));
        assert!(cgroups.path().join(format!("session-{slot}")).is_dir());
        assert_eq!(
            mgr.store
                .read_claude("amber-1-2-0-c")
                .unwrap()
                .unwrap()
                .session_id,
            "conv-42",
            "the conversation id must follow the rename so --resume still works"
        );
        assert_eq!(
            mgr.store
                .read_session("amber-1-2-0-c")
                .unwrap()
                .unwrap()
                .cwd,
            dir.path(),
            "cwd preserved"
        );
        mgr.remove("amber-1-2-0-c").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn agent_rename_keeps_manual_suspension_parked() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "amber-1-1-0-manual";
        let to = "amber-1-2-0-manual";
        let before = fake_agent(&mgr, from);
        before.set_run_state(Some("suspended".into()));
        before.claim_suspend(SuspendOrigin::Manual).unwrap();

        mgr.rename(from, to).unwrap();

        let after = mgr.session(to).unwrap();
        assert_eq!(after.suspend_origin(), SuspendOrigin::Manual);
        assert_eq!(after.memory_suspend_started_ms(), 0);
        assert!(
            !mgr.focus_session(to).unwrap(),
            "focus must not resume a manual park"
        );
    }

    #[test]
    #[cfg(unix)]
    fn agent_rename_keeps_memory_suspension_resumable_on_focus() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "amber-1-1-0-memory";
        let to = "amber-1-2-0-memory";
        let before = fake_agent(&mgr, from);
        before.set_run_state(Some("suspended".into()));
        before.claim_suspend(SuspendOrigin::Pressure).unwrap();
        before.set_memory_suspend_started_ms(77);

        mgr.rename(from, to).unwrap();

        let after = mgr.session(to).unwrap();
        assert_eq!(after.suspend_origin(), SuspendOrigin::Pressure);
        assert_eq!(after.memory_suspend_started_ms(), 77);
        assert!(
            mgr.focus_session(to).unwrap(),
            "memory suspension must resume on focus"
        );
        assert_eq!(
            after.suspend_origin(),
            SuspendOrigin::Pressure,
            "focus waits for the new supervisor"
        );
        assert!(after.pending_resume_for_test());
    }

    #[test]
    #[cfg(unix)]
    fn initial_parked_resume_waits_for_the_supervisor_ready_report() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();
        session.await_initial_suspend_ready();

        assert!(mgr.focus_session("agent").unwrap());
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
        assert!(session.pending_resume_for_test());

        mgr.set_run_state("agent", "suspended").unwrap();
        wait_for_output(&session, b"RESUME_SIGNAL");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert!(!session.pending_resume_for_test());
    }

    #[test]
    #[cfg(unix)]
    fn focus_waits_for_the_supervisor_to_confirm_suspension() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        session.claim_suspend(SuspendOrigin::Pressure).unwrap();

        assert!(mgr.focus_session("agent").unwrap());
        assert_eq!(session.suspend_origin(), SuspendOrigin::Pressure);
        assert!(session.pending_resume_for_test());
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !session
                .scrollback()
                .windows(b"RESUME_SIGNAL".len())
                .any(|bytes| bytes == b"RESUME_SIGNAL"),
            "the supervisor has not yet parked the agent"
        );

        assert!(mgr.set_run_state_report("agent", "suspended", 1).unwrap());
        wait_for_output(&session, b"RESUME_SIGNAL");
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);
        assert!(!session.pending_resume_for_test());
    }

    #[test]
    #[cfg(unix)]
    fn terminal_reports_release_an_inherited_initial_suspension() {
        for (report, expected_state) in [
            ("shell-fallback", "shell-fallback"),
            ("suspend-failed", "claude"),
        ] {
            for (origin, queue_resume) in [
                (SuspendOrigin::Manual, false),
                (SuspendOrigin::Manual, true),
                (SuspendOrigin::Pressure, false),
                (SuspendOrigin::Pressure, true),
            ] {
                let dir = tempdir().unwrap();
                let mgr = SessionManager::new(dir.path()).unwrap();
                let name = format!("{report}-{origin:?}-{queue_resume}");
                let session = fake_agent(&mgr, &name);
                session.set_run_state(Some("suspended".into()));
                session.claim_suspend(origin).unwrap();
                session.set_memory_suspend_started_ms(77);
                session.await_initial_suspend_ready();
                if queue_resume {
                    assert!(mgr.resume(&name, ResumeCause::Manual).unwrap());
                    assert!(session.pending_resume_for_test());
                }

                assert!(mgr.set_run_state_report(&name, report, 1).unwrap());
                assert!(session.initial_suspend_ready());
                assert!(!session.pending_resume_for_test());
                assert_eq!(session.suspend_origin(), SuspendOrigin::None);
                assert_eq!(session.memory_suspend_started_ms(), 0);
                assert_eq!(session.run_state().as_deref(), Some(expected_state));
                assert!(!mgr.resume(&name, ResumeCause::Manual).unwrap());
                mgr.write(&name, b"after-terminal-report\n").unwrap();
                wait_for_output(&session, b"INPUT:after-terminal-report");
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn ordinary_or_stale_reports_do_not_release_manual_suspension() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        assert!(mgr.set_run_state_report("agent", "claude", 7).unwrap());
        session.set_run_state(Some("suspended".into()));
        session.claim_suspend(SuspendOrigin::Manual).unwrap();

        assert!(mgr.set_run_state_report("agent", "claude", 8).unwrap());
        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
        assert_eq!(session.memory_suspend_started_ms(), 0);
        let error = mgr.write("agent", b"still-parked\n").unwrap_err();
        assert!(error.to_string().contains("manually suspended"));

        for report in ["shell-fallback", "suspend-failed"] {
            assert!(!mgr.set_run_state_report("agent", report, 8).unwrap());
            assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
            assert_eq!(session.run_state().as_deref(), Some("claude"));
        }
    }

    #[test]
    #[cfg(unix)]
    fn suspended_after_failed_reclaim_recovers_as_manual() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let session = fake_agent(&mgr, "agent");
        assert!(mgr
            .set_run_state_report("agent", "suspend-failed", 1)
            .unwrap());
        assert_eq!(session.suspend_origin(), SuspendOrigin::None);

        assert!(mgr.set_run_state_report("agent", "suspended", 2).unwrap());

        assert_eq!(session.suspend_origin(), SuspendOrigin::Manual);
        assert_eq!(session.run_state().as_deref(), Some("suspended"));
        assert!(!mgr.focus_session("agent").unwrap());
        assert!(mgr.resume("agent", ResumeCause::Manual).unwrap());
    }

    #[test]
    fn agent_rename_rolls_back_a_partial_store_move() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        let from = "amber-1-1-0-partial";
        let to = "amber-1-2-0-partial";
        mgr.create(from, dir.path(), SessionKind::Claude).unwrap();
        let slot = mgr.store.read_session(from).unwrap().unwrap().slot;
        mgr.store
            .write_claude(
                from,
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "conv-partial".to_string(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();
        let old_settings = dir.path().join(format!("claude/{from}.settings.json"));
        std::fs::write(&old_settings, b"{}").unwrap();
        // A conflicting target artifact must abort before mutating any source
        // artifact; the stopped agent must still be restored under `from`.
        std::fs::create_dir(dir.path().join(format!("claude/{to}.settings.json"))).unwrap();

        assert!(mgr.rename(from, to).is_err());
        assert!(mgr.session(from).is_some());
        assert!(mgr.session(to).is_none());
        assert_eq!(mgr.store.read_session(from).unwrap().unwrap().slot, slot);
        assert_eq!(
            mgr.store.read_claude(from).unwrap().unwrap().session_id,
            "conv-partial"
        );
        assert!(old_settings.is_file());
        assert!(mgr.store.read_session(to).unwrap().is_none());
        assert!(cgroups.path().join(format!("session-{slot}")).is_dir());
        mgr.remove(from).unwrap();
    }

    #[test]
    fn agent_rename_rolls_back_after_prepare_failure() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        let from = "amber-1-1-0-prepare";
        let to = "amber-1-2-0-prepare";
        mgr.create(from, dir.path(), SessionKind::Claude).unwrap();
        let slot = mgr.store.read_session(from).unwrap().unwrap().slot;
        mgr.store
            .write_claude(
                from,
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "conv-prepare".to_string(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();
        std::fs::write(cgroups.path().join(format!(".fail-prepare-{slot}")), b"").unwrap();

        assert!(mgr.rename(from, to).is_err());
        assert!(mgr.session(from).is_some());
        assert!(mgr.session(to).is_none());
        assert_eq!(mgr.store.read_session(from).unwrap().unwrap().slot, slot);
        assert_eq!(
            mgr.store.read_claude(from).unwrap().unwrap().session_id,
            "conv-prepare"
        );
        assert!(mgr.store.read_session(to).unwrap().is_none());
        assert!(cgroups.path().join(format!("session-{slot}")).is_dir());
        mgr.remove(from).unwrap();
    }

    #[test]
    fn agent_rename_rolls_back_after_restore_failure() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        let from = "amber-1-1-0-restore";
        let to = "amber-1-2-0-restore";
        mgr.create(from, dir.path(), SessionKind::Claude).unwrap();
        let slot = mgr.store.read_session(from).unwrap().unwrap().slot;
        mgr.store
            .write_claude(
                from,
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "conv-restore".to_string(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();
        std::fs::write(dir.path().join(".fail-restore"), b"").unwrap();

        assert!(mgr.rename(from, to).is_err());
        assert!(mgr.session(from).is_some());
        assert!(mgr.session(to).is_none());
        assert_eq!(mgr.store.read_session(from).unwrap().unwrap().slot, slot);
        assert_eq!(
            mgr.store.read_claude(from).unwrap().unwrap().session_id,
            "conv-restore"
        );
        assert!(mgr.store.read_session(to).unwrap().is_none());
        assert!(cgroups.path().join(format!("session-{slot}")).is_dir());
        mgr.remove(from).unwrap();
    }

    fn workload_max(cgroup_root: &Path, slot: u32) -> String {
        let path = cgroup_root.join(format!("session-{slot}/workload/memory.max"));
        std::fs::read_to_string(path).unwrap().trim().to_string()
    }

    fn default_limit_kb() -> u64 {
        crate::pane_limit::default_pane_max_kb(crate::procinfo::total_memory_kb().unwrap())
    }

    fn info_of(mgr: &SessionManager, name: &str) -> SessionInfo {
        mgr.session_infos().unwrap().into_iter().find(|info| info.name == name).unwrap()
    }

    fn limit_events(mgr: &SessionManager, event: &str) -> usize {
        let events = mgr.recovery_events(100).unwrap();
        let levels: Vec<_> =
            events.iter().filter(|record| record.event == event).map(|r| &r.level).collect();
        assert!(levels.iter().all(|level| *level == "warning"), "{levels:?}");
        levels.len()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn every_way_of_starting_a_pane_applies_its_limit() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let expected = (default_limit_kb() * 1024).to_string();
        let slot;
        {
            let mgr = with_fake_cgroups(dir.path(), cgroups.path());
            let sess = mgr.create("amber-1-1-0-lim", dir.path(), SessionKind::Claude).unwrap();
            slot = mgr.store.read_session("amber-1-1-0-lim").unwrap().unwrap().slot;
            assert_eq!(workload_max(cgroups.path(), slot), expected, "create");
            let info = info_of(&mgr, "amber-1-1-0-lim");
            assert_eq!(info.memory_limit_kb, default_limit_kb());
            assert!(!info.memory_limit_custom);
            sess.kill().unwrap();
        }
        // A fresh group starts without a limit, as after a reboot.
        std::fs::remove_dir_all(cgroups.path().join(format!("session-{slot}"))).unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.restore().unwrap();
        assert_eq!(workload_max(cgroups.path(), slot), expected, "restore");

        mgr.rename("amber-1-1-0-lim", "amber-1-2-0-lim").unwrap();
        assert_eq!(workload_max(cgroups.path(), slot), expected, "agent rename");

        std::fs::write(dir.path().join(".fail-restore"), b"").unwrap();
        assert!(mgr.rename("amber-1-2-0-lim", "amber-1-3-0-lim").is_err());
        assert_eq!(workload_max(cgroups.path(), slot), expected, "rename rollback");
        assert_eq!(info_of(&mgr, "amber-1-2-0-lim").memory_limit_kb, default_limit_kb());
        mgr.remove("amber-1-2-0-lim").unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_custom_limit_survives_rename_and_restart_and_default_clears_it() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        const THREE_GIB: &str = "3221225472";
        let slot;
        {
            let mgr = with_fake_cgroups(dir.path(), cgroups.path());
            mgr.create("amber-1-1-0-own", dir.path(), SessionKind::Shell).unwrap();
            slot = mgr.store.read_session("amber-1-1-0-own").unwrap().unwrap().slot;
            let updated = mgr.store.read_session("amber-1-1-0-own").unwrap().unwrap().updated;
            let info = mgr.set_pane_memory_limit("amber-1-1-0-own", Some(3072)).unwrap();
            assert_eq!(info.memory_limit_kb, 3 * 1024 * 1024);
            assert!(info.memory_limit_custom);
            assert_eq!(info.updated, updated, "a limit change is not session activity");
            assert_eq!(workload_max(cgroups.path(), slot), THREE_GIB);
            let renamed = mgr.rename("amber-1-1-0-own", "amber-1-2-0-own").unwrap();
            assert_eq!(renamed.memory_limit_kb, 3 * 1024 * 1024);
            assert!(renamed.memory_limit_custom);
            mgr.session("amber-1-2-0-own").unwrap().kill().unwrap();
        }
        std::fs::remove_dir_all(cgroups.path().join(format!("session-{slot}"))).unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.restore().unwrap();
        assert_eq!(workload_max(cgroups.path(), slot), THREE_GIB);
        assert!(info_of(&mgr, "amber-1-2-0-own").memory_limit_custom);

        let info = mgr.set_pane_memory_limit("amber-1-2-0-own", None).unwrap();
        assert!(!info.memory_limit_custom);
        assert_eq!(info.memory_limit_kb, default_limit_kb());
        assert_eq!(workload_max(cgroups.path(), slot), (default_limit_kb() * 1024).to_string());
        mgr.remove("amber-1-2-0-own").unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn lowering_below_current_use_is_refused_and_changes_nothing() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        let name = "amber-1-1-0-low";
        mgr.create(name, dir.path(), SessionKind::Shell).unwrap();
        let slot = mgr.store.read_session(name).unwrap().unwrap().slot;
        let before = workload_max(cgroups.path(), slot);
        let workload = cgroups.path().join(format!("session-{slot}/workload"));
        std::fs::write(workload.join("memory.current"), "3221225472\n").unwrap();

        let error = mgr.set_pane_memory_limit(name, Some(2048)).unwrap_err().to_string();
        assert!(error.contains("3.0 GiB"), "{error}");
        assert_eq!(workload_max(cgroups.path(), slot), before);
        assert_eq!(mgr.store.read_session(name).unwrap().unwrap().memory_limit_mb, None);
        assert!(mgr.set_pane_memory_limit("amber-1-1-9-none", Some(2048)).is_err());
        mgr.remove(name).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_unwritable_limit_never_blocks_the_pane() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        for slot in 1..=3u32 {
            std::fs::write(cgroups.path().join(format!(".no-limit-{slot}")), b"").unwrap();
            let name = format!("amber-1-1-{slot}-nol");
            mgr.create(&name, dir.path(), SessionKind::Shell).unwrap();
            assert_eq!(info_of(&mgr, &name).memory_limit_kb, 0);
        }
        assert_eq!(limit_events(&mgr, "memory.limit_unavailable"), 1);
        for slot in 1..=3u32 {
            mgr.remove(&format!("amber-1-1-{slot}-nol")).unwrap();
        }
    }

    /// The dialog refuses a limit below what a pane uses. A config edit that
    /// hits every pane at once must not be less careful.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_lower_default_waits_for_panes_that_use_more() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        for name in ["amber-1-1-0-big", "amber-1-1-1-small"] {
            mgr.create(name, dir.path(), SessionKind::Shell).unwrap();
        }
        let before = workload_max(cgroups.path(), 1);
        let uses = |slot: u32, bytes: u64| {
            let workload = cgroups.path().join(format!("session-{slot}/workload"));
            std::fs::write(workload.join("memory.current"), format!("{bytes}\n")).unwrap();
        };
        uses(1, 3 << 30);
        uses(2, 1 << 30);
        let mut config = mgr.store.load_config().unwrap();
        config.memory.pane_max_mb = Some(2048);
        mgr.store.save_config(&config).unwrap();

        for _ in 0..3 {
            mgr.reload_memory_settings();
            assert_eq!(workload_max(cgroups.path(), 1), before);
            assert_eq!(info_of(&mgr, "amber-1-1-0-big").memory_limit_kb, default_limit_kb());
            assert_eq!(workload_max(cgroups.path(), 2), "2147483648");
            assert_eq!(limit_events(&mgr, "memory.limit_waiting"), 1);
        }
        uses(1, 1 << 30);
        mgr.reload_memory_settings();
        assert_eq!(workload_max(cgroups.path(), 1), "2147483648");
        assert_eq!(info_of(&mgr, "amber-1-1-0-big").memory_limit_kb, 2 << 20);

        // Switching limits on again is no different.
        mgr.reapply_pane_limits(&MemoryConfig { pane_limit: false, ..Default::default() });
        uses(1, 3 << 30);
        mgr.reapply_pane_limits(&config.memory);
        assert_eq!(workload_max(cgroups.path(), 1), "max");
        assert_eq!(limit_events(&mgr, "memory.limit_waiting"), 2);
        mgr.remove("amber-1-1-0-big").unwrap();
        mgr.remove("amber-1-1-1-small").unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn turning_pane_limits_off_writes_max_everywhere() {
        let dir = tempdir().unwrap();
        let cgroups = tempdir().unwrap();
        let mgr = with_fake_cgroups(dir.path(), cgroups.path());
        mgr.create("amber-1-1-0-one", dir.path(), SessionKind::Shell).unwrap();
        mgr.create("amber-1-1-1-two", dir.path(), SessionKind::Shell).unwrap();
        mgr.set_pane_memory_limit("amber-1-1-1-two", Some(3072)).unwrap();
        let on = MemoryConfig::default();
        let off = MemoryConfig { pane_limit: false, ..on.clone() };

        mgr.reapply_pane_limits(&off);
        for (name, slot) in [("amber-1-1-0-one", 1), ("amber-1-1-1-two", 2)] {
            assert_eq!(workload_max(cgroups.path(), slot), "max");
            assert_eq!(info_of(&mgr, name).memory_limit_kb, 0);
        }
        mgr.reapply_pane_limits(&on);
        assert_eq!(workload_max(cgroups.path(), 1), (default_limit_kb() * 1024).to_string());
        assert_eq!(workload_max(cgroups.path(), 2), "3221225472");
        mgr.remove("amber-1-1-0-one").unwrap();
        mgr.remove("amber-1-1-1-two").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn agent_rename_rollback_restores_the_original_suspension() {
        for (origin, started) in [(SuspendOrigin::Manual, 0), (SuspendOrigin::Pressure, 91)] {
            let dir = tempdir().unwrap();
            let mgr = SessionManager::new(dir.path()).unwrap();
            let from = "amber-1-1-0-rollback";
            let to = "amber-1-2-0-rollback";
            let before = fake_agent(&mgr, from);
            before.set_run_state(Some("suspended".into()));
            before.claim_suspend(origin).unwrap();
            before.set_memory_suspend_started_ms(started);
            std::fs::write(dir.path().join(".fail-restore"), b"").unwrap();

            assert!(mgr.rename(from, to).is_err(), "{origin:?}");

            let restored = mgr.session(from).unwrap();
            assert_eq!(restored.suspend_origin(), origin);
            assert_eq!(restored.memory_suspend_started_ms(), started);
            assert!(mgr.session(to).is_none());
        }
    }

    #[test]
    #[cfg(unix)]
    fn agent_rollback_recovers_committed_journal_before_reverse_rename() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "amber-1-1-0-stale";
        let to = "amber-1-2-0-stale";
        let session = fake_agent(&mgr, from);
        mgr.store
            .write_claude(
                from,
                &amber_core::state::ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "conv-stale".into(),
                    cwd: dir.path().to_path_buf(),
                    updated: 1,
                },
            )
            .unwrap();
        let old_meta = mgr.store.read_session(from).unwrap().unwrap();
        let size = session.size();
        mgr.stop_session_locked(old_meta.slot, Some(&session))
            .unwrap();
        mgr.store.rename_session(from, to).unwrap();
        // Recreate the exact durable state left when a committed rename could
        // not unlink its journal before the replacement supervisor failed.
        write_rename_journal(dir.path(), from, to, old_meta.clone());

        let first_ok = mgr
            .rollback_agent_rename(from, to, &old_meta, size, None, true)
            .is_ok();
        if !first_ok {
            std::fs::remove_file(dir.path().join("rename.json")).unwrap();
            mgr.rollback_agent_rename(from, to, &old_meta, size, None, true)
                .unwrap();
        }

        assert!(first_ok, "stale committed journal blocked reverse rollback");
        assert!(mgr.session(from).is_some());
        assert!(mgr.session(to).is_none());
        assert_eq!(
            mgr.store.read_claude(from).unwrap().unwrap().session_id,
            "conv-stale"
        );
    }

    #[test]
    fn create_waits_for_pending_rename_cleanup_before_reusing_losing_name() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "amber-1-1-0-orphan";
        let to = "amber-1-2-0-orphan";
        mgr.create(to, "/tmp", SessionKind::Shell).unwrap();
        let to_meta = mgr.store.read_session(to).unwrap().unwrap();
        write_rename_journal(dir.path(), from, to, to_meta);
        let orphan = dir.path().join(format!("claude/{from}.json"));
        std::fs::create_dir_all(&orphan).unwrap();

        let first_ok = mgr.create(from, "/tmp", SessionKind::Shell).is_ok();
        std::fs::remove_dir(&orphan).unwrap();
        if first_ok {
            mgr.remove(from).unwrap();
        }
        assert!(
            !first_ok,
            "name was reused while its old artifact was still owned"
        );
        assert!(dir.path().join("rename.json").exists());

        mgr.create(from, "/tmp", SessionKind::Shell).unwrap();
        assert_eq!(mgr.store.read_claude(from).unwrap(), None);
        assert!(!dir.path().join("rename.json").exists());
        mgr.remove(from).unwrap();
        mgr.remove(to).unwrap();
    }

    #[test]
    fn rename_refuses_bad_target_missing_source_and_existing_target() {
        // Spec §7: a rename must never clobber another session.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("amber-1-1-0-a", "/tmp", SessionKind::Shell)
            .unwrap();
        mgr.create("amber-1-1-1-b", "/tmp", SessionKind::Shell)
            .unwrap();

        assert!(
            mgr.rename("ghost", "amber-1-2-0-z").is_err(),
            "missing source"
        );
        assert!(
            mgr.rename("amber-1-1-0-a", "amber-1-1-1-b").is_err(),
            "must not clobber an existing session"
        );
        assert!(
            mgr.rename("amber-1-1-0-a", "../evil").is_err(),
            "invalid target"
        );
        assert!(mgr.rename("amber-1-1-0-a", "").is_err(), "empty target");

        // Every refusal leaves both sessions intact.
        assert_eq!(
            mgr.names(),
            vec!["amber-1-1-0-a".to_string(), "amber-1-1-1-b".to_string()]
        );
        assert!(mgr.session("amber-1-1-1-b").unwrap().is_alive());
    }

    // ---- stable slots (spec 2026-07-19) ---------------------------------

    /// (name, slot) for every session in the live table, by name.
    fn slots(mgr: &SessionManager) -> Vec<(String, u32)> {
        mgr.session_infos()
            .unwrap()
            .into_iter()
            .map(|i| (i.name, i.slot))
            .collect()
    }

    #[test]
    fn alloc_slot_takes_the_lowest_free_number() {
        assert_eq!(alloc_slot(&BTreeSet::new()), 1);
        assert_eq!(alloc_slot(&BTreeSet::from([1, 2, 4])), 3);
        assert_eq!(alloc_slot(&BTreeSet::from([1, 2, 3])), 4);
        assert_eq!(alloc_slot(&BTreeSet::from([2, 3])), 1);
    }

    #[test]
    fn slots_are_stable_across_another_sessions_death() {
        // THE regression this feature exists for: create three, kill the
        // middle one, the other two keep their numbers (a positional index
        // would have renumbered the third from 3 to 2).
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        for n in ["a", "b", "c"] {
            mgr.create(n, "/tmp", SessionKind::Shell).unwrap();
        }
        assert_eq!(
            slots(&mgr),
            vec![("a".into(), 1), ("b".into(), 2), ("c".into(), 3)]
        );

        mgr.remove("b").unwrap();
        assert_eq!(slots(&mgr), vec![("a".into(), 1), ("c".into(), 3)]);

        // The freed number is reused by a LATER create (accepted tradeoff).
        mgr.create("d", "/tmp", SessionKind::Shell).unwrap();
        assert_eq!(
            slots(&mgr),
            vec![("a".into(), 1), ("c".into(), 3), ("d".into(), 2)]
        );
    }

    #[cfg(unix)]
    #[test]
    fn killing_an_already_exited_shell_is_idempotent() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let shell = mgr.create("exited", "/tmp", SessionKind::Shell).unwrap();
        mgr.write("exited", b"exit\n").unwrap();
        shell.wait_exit().unwrap();
        shell.kill().expect("an already-dead child is a successful kill");
    }

    #[test]
    fn a_dead_but_unreaped_session_keeps_its_slot_reserved() {
        // `ls`/`attach` have no alive filter, so a dead-but-listed session is
        // still addressable — its slot must NOT be handed to a new session
        // (that would make `attach <n>` ambiguous, the very bug this removes).
        // The number frees only when the session leaves the table (reap).
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("dies", "/tmp", SessionKind::Shell).unwrap();
        mgr.create("lives", "/tmp", SessionKind::Shell).unwrap();
        let dies = mgr.session("dies").unwrap();

        dies.kill().unwrap();
        dies.wait_exit().unwrap();

        // Dead, but still in the table and still listed.
        mgr.create("fresh", "/tmp", SessionKind::Shell).unwrap();
        assert_eq!(
            slots(&mgr),
            vec![("dies".into(), 1), ("fresh".into(), 3), ("lives".into(), 2)],
            "a dead-but-unreaped session must keep its slot reserved"
        );

        // Reaped: now the number is free for the next create.
        assert_eq!(mgr.reap().unwrap(), vec!["dies".to_string()]);
        mgr.create("after", "/tmp", SessionKind::Shell).unwrap();
        assert_eq!(
            slots(&mgr),
            vec![
                ("after".into(), 1),
                ("fresh".into(), 3),
                ("lives".into(), 2)
            ]
        );

        // Explicitly terminate the sessions this test leaves live. On Windows,
        // dropping an active ConPTY is a blocking shutdown operation.
        for name in ["lives", "fresh", "after"] {
            mgr.remove(name).unwrap();
        }
    }

    #[test]
    fn rename_carries_the_slot_across_unchanged() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("amber-1-1-0-a", "/tmp", SessionKind::Shell)
            .unwrap();
        mgr.create("amber-1-1-1-b", "/tmp", SessionKind::Shell)
            .unwrap();

        let info = mgr.rename("amber-1-1-1-b", "amber-1-2-0-b").unwrap();
        assert_eq!(info.slot, 2, "a rename must not change the slot");
        assert_eq!(
            slots(&mgr),
            vec![("amber-1-1-0-a".into(), 1), ("amber-1-2-0-b".into(), 2)]
        );
    }

    #[test]
    #[cfg(unix)]
    fn friendly_title_is_persisted_and_survives_identity_rename() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let from = "amber-1-1-0-title";
        let to = "amber-1-2-0-title";
        mgr.create_with_title(from, "/tmp", SessionKind::Shell, Some("  Build monitor  "))
            .unwrap();
        let created_updated = mgr.session_infos().unwrap()[0].updated;
        assert_eq!(mgr.session_infos().unwrap()[0].title.as_deref(), Some("Build monitor"));

        let updated = mgr.set_title(from, Some("Tests")).unwrap();
        assert_eq!(updated.updated, created_updated, "title edits are not activity");
        assert_eq!(updated.title.as_deref(), Some("Tests"));
        assert_eq!(mgr.store.read_session(from).unwrap().unwrap().title.as_deref(), Some("Tests"));

        let renamed = mgr.rename(from, to).unwrap();
        assert_eq!(renamed.title.as_deref(), Some("Tests"));
        assert_eq!(mgr.store.read_session(to).unwrap().unwrap().title.as_deref(), Some("Tests"));

        let cleared = mgr.set_title(to, Some("  ")).unwrap();
        assert_eq!(cleared.title, None);
        assert_eq!(mgr.store.read_session(to).unwrap().unwrap().title, None);
        mgr.remove(to).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn friendly_title_survives_restart_and_identity_rename() {
        let dir = tempdir().unwrap();
        {
            let mgr = SessionManager::new(dir.path()).unwrap();
            mgr.create_with_title(
                "amber-1-1-0-persistent-title",
                "/tmp",
                SessionKind::Shell,
                Some("Build monitor"),
            )
            .unwrap();
            mgr.snapshot().unwrap();
        }
        {
            let mgr = SessionManager::new(dir.path()).unwrap();
            mgr.restore().unwrap();
            assert_eq!(mgr.session_infos().unwrap()[0].title.as_deref(), Some("Build monitor"));
            mgr.rename("amber-1-1-0-persistent-title", "amber-1-2-0-persistent-title")
                .unwrap();
            mgr.snapshot().unwrap();
        }
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore().unwrap();
        let info = mgr.session_infos().unwrap();
        assert_eq!(info[0].name, "amber-1-2-0-persistent-title");
        assert_eq!(info[0].title.as_deref(), Some("Build monitor"));
        mgr.remove("amber-1-2-0-persistent-title").unwrap();
    }

    #[test]
    fn friendly_title_rejects_controls_and_absurd_lengths() {
        assert_eq!(SessionManager::validate_title(None).unwrap(), None);
        assert_eq!(SessionManager::validate_title(Some(" \t ")).unwrap(), None);
        assert_eq!(SessionManager::validate_title(Some("\u{0085} Build \u{0085}")).unwrap().as_deref(), Some("Build"));
        assert_eq!(SessionManager::validate_title(Some("\u{FEFF} Build \u{FEFF}")).unwrap().as_deref(), Some("\u{FEFF} Build \u{FEFF}"));
        assert_eq!(SessionManager::validate_title(Some(&"x".repeat(120))).unwrap().unwrap().len(), 120);
        assert!(SessionManager::validate_title(Some(&"x".repeat(121))).is_err());
        assert_eq!(SessionManager::validate_title(Some(&"é".repeat(60))).unwrap().unwrap().len(), 120);
        assert!(SessionManager::validate_title(Some(&"é".repeat(61))).is_err());
        assert!(SessionManager::validate_title(Some("line\nnext")).is_err());
        assert!(SessionManager::validate_title(Some("bad\u{0085}title")).is_err());
    }

    #[test]
    fn session_infos_never_emits_an_invalid_stored_friendly_title() {
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.create("amber-1-1-0-invalid-live-title", "/tmp", SessionKind::Shell)
            .unwrap();
        let mut metadata = mgr.store.read_session("amber-1-1-0-invalid-live-title").unwrap().unwrap();
        metadata.title = Some("forged\nrow".into());
        mgr.store.write_session(&metadata).unwrap();
        assert_eq!(mgr.session_infos().unwrap()[0].title, None);
        mgr.remove("amber-1-1-0-invalid-live-title").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn restore_clears_and_persists_an_invalid_friendly_title() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "amber-1-1-0-invalid-title".into(),
                cwd: PathBuf::from("/tmp"),
                kind: SessionKind::Shell,
                updated: 1,
                title: Some("forged\nrow".into()),
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        store
            .write_session(&SessionMeta {
                name: "amber-1-1-1-healthy-title".into(),
                cwd: PathBuf::from("/tmp"),
                kind: SessionKind::Shell,
                updated: 1,
                title: Some("Healthy".into()),
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 2,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        store
            .write_session(&SessionMeta {
                name: "amber-1-1-2-overflow-title".into(),
                cwd: PathBuf::from("/tmp"),
                kind: SessionKind::Shell,
                updated: 1,
                title: Some("é".repeat(61)),
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 3,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore().unwrap();
        let infos = mgr.session_infos().unwrap();
        assert_eq!(infos.len(), 3, "an invalid title must not lose its session");
        assert_eq!(infos.iter().find(|info| info.name == "amber-1-1-0-invalid-title").unwrap().title, None);
        assert_eq!(infos.iter().find(|info| info.name == "amber-1-1-1-healthy-title").unwrap().title.as_deref(), Some("Healthy"));
        assert_eq!(infos.iter().find(|info| info.name == "amber-1-1-2-overflow-title").unwrap().title, None);
        assert_eq!(store.read_session("amber-1-1-0-invalid-title").unwrap().unwrap().title, None);
        assert_eq!(store.read_session("amber-1-1-2-overflow-title").unwrap().unwrap().title, None);
        mgr.remove("amber-1-1-0-invalid-title").unwrap();
        mgr.remove("amber-1-1-1-healthy-title").unwrap();
        mgr.remove("amber-1-1-2-overflow-title").unwrap();
    }

    #[test]
    fn restore_keeps_stored_slots_and_repairs_missing_or_duplicate_ones() {
        // The store is user-visible JSON: it can predate this feature (slot 0)
        // or be hand-edited into duplicates. Restore must repair, never panic
        // or abort, and do it deterministically (by-name order).
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let write = |name: &str, slot: u32| {
            store
                .write_session(&SessionMeta {
                    name: name.to_string(),
                    cwd: PathBuf::from("/tmp"),
                    kind: SessionKind::Shell,
                    updated: 1,
                    title: None,
                    resume_as_claude: false,
                    resume_as_muse: false,
                    resume_as_codex: false,
                    resume_as_opencode: false,
                    run_state: None,
                    slot,
                    protected: false,
                    memory_limit_mb: None,
                })
                .unwrap()
        };
        write("keeps", 7); // valid, must survive untouched
        write("zero", 0); // predates slots -> repaired to the lowest free
        write("dupe", 7); // collides with "keeps" -> repaired

        let mgr = SessionManager::new(dir.path()).unwrap();
        mgr.restore().unwrap();

        // By-name restore order: dupe, keeps, zero.
        //   dupe takes 7 first (it is valid at that point),
        //   keeps then collides and is repaired to 1,
        //   zero is unassigned and takes 2.
        assert_eq!(
            slots(&mgr),
            vec![("dupe".into(), 7), ("keeps".into(), 1), ("zero".into(), 2)]
        );
        // The repair is persisted, so it survives the next restart too.
        assert_eq!(store.read_session("keeps").unwrap().unwrap().slot, 1);
        assert_eq!(store.read_session("zero").unwrap().unwrap().slot, 2);
    }

    #[test]
    fn create_rejects_absurdly_long_names() {
        // Data-frame headers carry the name length as u16; cap well below it.
        let dir = tempdir().unwrap();
        let mgr = SessionManager::new(dir.path()).unwrap();
        let long = "x".repeat(256);
        assert!(mgr.create(&long, "/tmp", SessionKind::Shell).is_err());
    }
}
