//! State store + config: atomic session/scrollback persistence. TDD packet.
//!
//! Layout under a root dir:
//! ```text
//! config.toml
//! sessions/<name>.json     { name, cwd, kind: "shell"|"claude"|"grok"|"codex"|"opencode"|"hermes"|"pi", updated }
//! claude/<name>.json       { session_id, cwd, updated, session_file?, agent_kind? }   (all agent ids live here)
//! scrollback/<name>.bin     raw bytes
//! closed-sessions.json      newest-first archive of closed panes (cap 30; no scrollback)
//! ```
//! All writes are atomic: write to a `.tmp` file in the same directory as the
//! final file, then `fs::rename` over it. Missing/partial files are tolerated
//! at restore (see [`StateStore::list_sessions`], [`StateStore::read_session`]).

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::proto::RecoveryEvent;

const RECOVERY_EVENT_CAP: usize = 500;
const RECOVERY_DETAIL_CAP: usize = 512;
const CLOSED_SESSION_CAP: usize = 30;
const CLOSED_NAME_MAX: usize = 200;
const CLOSED_PATH_MAX: usize = 4096;
const CLOSED_TITLE_MAX: usize = 120;

fn is_closed_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn is_closed_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= CLOSED_NAME_MAX
        && !name.chars().any(|ch| ch.is_control() || ch == '/' || ch == '\\')
}

fn is_closed_token(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.chars().any(|ch| ch.is_control() || ch == '/' || ch == '\\')
}
/// Unique across concurrent state writes and Windows removal tombstones in
/// this process. The pid disambiguates processes.
static STATE_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Test-only fault-injection points for [`StateStore::atomic_write_inner`]:
/// each names the step that must fail so tests can prove temp cleanup,
/// old-file survival, and error propagation at every boundary. Production
/// always passes `None`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomicFailPoint {
    Create,
    Write,
    SyncFile,
    Replace,
    SyncDir,
}

/// Production builds never inject a fault, so the `atomic_write_inner`
/// parameter collapses to `()` (always `None`); the injection checks
/// below are `#[cfg(test)]`-gated.
#[cfg(not(test))]
type AtomicFailPoint = ();

/// Scoped owner of one exclusively-created temp file. While `armed`, drop
/// removes the temp — this is what every failed [`StateStore::atomic_write`]
/// attempt leaves behind nothing. Disarmed after a successful rename (the
/// temp IS the target then and must never be deleted by cleanup).
struct TmpCleanup {
    path: PathBuf,
    armed: bool,
}

impl Drop for TmpCleanup {
    fn drop(&mut self) {
        if self.armed {
            // Best effort: a failed cleanup must never mask the original
            // error being propagated (and there is no useful recovery here —
            // the leftover is inert and visible to hygiene counts).
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Kind of a persisted session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    Shell,
    Claude,
    Grok,
    Codex,
    OpenCode,
    Hermes,
    Pi,
    Muse,
}

impl SessionKind {
    /// True for a supervised coding-agent session — one whose pty runs
    /// `amber run <name>` instead of a bare shell. These share every behaviour
    /// that is about "an agent TUI on the alt screen", not about claude
    /// specifically: backlog suppression for raw clients, run-state reporting,
    /// suspend/resume. Adding another agent means adding one arm here, not
    /// hunting `== SessionKind::Claude` across the daemon.
    pub fn is_agent(self) -> bool {
        matches!(
            self,
            SessionKind::Claude | SessionKind::Grok | SessionKind::Codex | SessionKind::OpenCode | SessionKind::Hermes | SessionKind::Pi | SessionKind::Muse
        )
    }

    /// The wire spelling (what `SessionInfo.kind` carries and the app matches on).
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Shell => "shell",
            SessionKind::Claude => "claude",
            SessionKind::Grok => "grok",
            SessionKind::Codex => "codex",
            SessionKind::OpenCode => "opencode",
            SessionKind::Hermes => "hermes",
            SessionKind::Pi => "pi",
            SessionKind::Muse => "muse",
        }
    }
}

/// Metadata for a session, persisted as `sessions/<name>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub name: String,
    pub cwd: PathBuf,
    pub kind: SessionKind,
    pub updated: u64,
    /// User-chosen display metadata. It is independent of `name`, whose
    /// workspace/tab segments are the daemon identity and grouping contract.
    /// Older session records omit it and deserialize as no title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A `Shell` session that was running a hand-started `claude` at snapshot
    /// time. On restore it is relaunched as a supervised claude (resuming that
    /// conversation) instead of a bare shell. Defaulted for older records.
    #[serde(default)]
    pub resume_as_claude: bool,
    /// A `Shell` session that was running a hand-started `muse` at snapshot
    /// time. On restore it is relaunched as a supervised muse (resuming that
    /// conversation via `muse resume <id>`) instead of a bare shell. The id
    /// itself is discovered from Muse's session store (the TUI accepts no
    /// `--session-id` and offers no hook). Defaulted for older records.
    #[serde(default)]
    pub resume_as_muse: bool,
    /// A shell running a hand-started Codex CLI at the last periodic snapshot.
    /// Restore promotes it to a supervised Codex pane using its hook-recorded id.
    #[serde(default)]
    pub resume_as_codex: bool,
    /// The same for a hand-started OpenCode, by the id its plugin recorded.
    #[serde(default)]
    pub resume_as_opencode: bool,
    /// Manual user freeze. `Some("suspended")` means the user froze this agent
    /// and restore must spawn it already parked (`AMBER_START_SUSPENDED`).
    /// Any other value, including `None`, starts the agent running. Pressure
    /// parks are not written here — they are live-only. Older records omit it.
    #[serde(default)]
    pub run_state: Option<String>,
    /// Stable per-session number: what `amber ls` prints and `amber attach <n>`
    /// resolves. Assigned lowest-free at creation, carried unchanged across a
    /// rename and a daemon restart, and freed only when the session leaves the
    /// live table. `0` = unassigned — older records predating this field, or a
    /// hand-edited store; `SessionManager::restore` repairs those.
    #[serde(default)]
    pub slot: u32,
    /// Manual user protection from automatic suspension. When true the
    /// memory/host-pressure guardians never park this session, and it isn't
    /// paused when memory runs low; only an explicit `Suspend` (freeze) or
    /// `SetProtected { protected: false }` changes its state. Persisted like
    /// a title so it survives daemon restarts and renames. Older records omit
    /// it and deserialize as false.
    #[serde(default)]
    pub protected: bool,
    /// Hard memory limit the user chose for this pane. `None` = the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_mb: Option<u64>,
}

/// Metadata for a Claude sub-session, persisted as `claude/<name>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaudeMeta {
    pub session_id: String,
    pub cwd: PathBuf,
    pub updated: u64,
    /// Exact persisted Pi JSONL file. A Pi id alone is ambiguous because Pi
    /// accepts id prefixes and forked sessions share an id-shaped namespace.
    /// Optional for backward compatibility with older agent recordings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
    /// Agent that emitted this recording. Pi source-tags its hook and Muse
    /// tags its store-discovered recording; absent keeps legacy
    /// Claude/Codex/OpenCode/Hermes recordings valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<SessionKind>,
}

/// Per-session, per-component snapshot health: the unix-second clock of
/// each required part's last durable success, plus the outstanding error
/// when a part is currently failing. Components advance independently — a
/// pane whose history write failed but whose metadata saved still shows a
/// fresh `metadata` clock next to a stale `history` one and the error that
/// explains it — so a reader can tell exactly what a reboot would lose.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionComponentHealth {
    /// Last successful session-metadata (cwd / resume flags) persist.
    #[serde(default)]
    pub metadata: u64,
    /// Last successful scrollback persist.
    #[serde(default)]
    pub history: u64,
    /// Last successful agent-recording persist (0 = never / not applicable).
    #[serde(default)]
    pub recording: u64,
    /// Outstanding persist error for this session, if any component is
    /// currently failing. Cleared when a full persist succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Daemon-written proof of snapshot health: when each session's record was
/// last successfully persisted, and how many per-session writes have failed
/// since the daemon started. Written to `snapshot-health.json` on every
/// snapshot so offline tools (`amber ctl doctor`) and `amber ctl status` can
/// flag a live session whose on-disk record is stale instead of trusting
/// that the timer must have run.
///
/// This file is advisory: it cannot attest to its own failed update, so a
/// health-write failure is ALSO counted in memory (`health_write_failures`,
/// carried by every later successful write) and logged — the on-disk copy
/// simply goes stale until writes work again. All fields past `sessions`
/// are additive with serde defaults: a health file written by an older
/// daemon still parses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotHealth {
    /// Unix seconds of the last snapshot (full or per-session) that ran.
    pub updated: u64,
    /// Total per-session persist failures since daemon start.
    #[serde(default)]
    pub failures: u64,
    /// Per-session unix seconds of the last successful persist.
    #[serde(default)]
    pub sessions: std::collections::HashMap<String, u64>,
    /// Per-session per-component clocks + outstanding error.
    #[serde(default)]
    pub components: std::collections::HashMap<String, SessionComponentHealth>,
    /// How many snapshot-health writes have failed since daemon start.
    /// `0` in files written before this field existed (serde default).
    #[serde(default)]
    pub health_write_failures: u64,
    /// Sessions that failed in the most recent full snapshot pass, in pass
    /// order. Empty when the last pass fully succeeded (or none has run —
    /// `updated` distinguishes those only together with daemon uptime).
    #[serde(default)]
    pub last_pass_failed_sessions: Vec<String>,
}

impl SnapshotHealth {
    /// Sessions in `names` with no successful persist within
    /// `max_age_secs` of `now` (or ever). Pure.
    pub fn stale_sessions(&self, names: &[String], now: u64, max_age_secs: u64) -> Vec<String> {
        names
            .iter()
            .filter(|name| match self.sessions.get(name.as_str()) {
                Some(at) => now.saturating_sub(*at) > max_age_secs,
                None => true,
            })
            .cloned()
            .collect()
    }
}

/// One closed pane, kept so it can be reopened. Scrollback is deliberately
/// absent: the live ring is deleted with the session, and this file must stay
/// a small journal rather than a second copy of every killed pane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClosedSession {
    pub id: String,
    pub closed_at: u64,
    pub name: String,
    pub cwd: PathBuf,
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<SessionKind>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RenameJournal {
    from: String,
    to: String,
    source: SessionMeta,
}

/// Daemon-wide configuration, persisted as `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub claude_path: Option<PathBuf>,
    /// Resolved `grok` binary, cached the same way `claude_path` is (login-shell
    /// resolution, never the daemon's own PATH). Defaulted so a config.toml
    /// written before grok support still loads.
    #[serde(default)]
    pub grok_path: Option<PathBuf>,
    /// Resolved `codex` binary (OpenAI Codex CLI). Defaulted for older configs.
    #[serde(default)]
    pub codex_path: Option<PathBuf>,
    /// Resolved `opencode` binary. Defaulted for older configs.
    #[serde(default)]
    pub opencode_path: Option<PathBuf>,
    /// Resolved `hermes` binary. Defaulted for older configs.
    #[serde(default)]
    pub hermes_path: Option<PathBuf>,
    /// Resolved `pi` binary. Defaulted for older configs.
    #[serde(default)]
    pub pi_path: Option<PathBuf>,
    /// Resolved `muse` binary (Muse Code CLI). Defaulted for older configs.
    #[serde(default)]
    pub muse_path: Option<PathBuf>,
    pub snapshot_interval_secs: u64,
    pub scrollback_bytes: usize,
    #[serde(default)]
    pub memory: MemoryConfig,
    /// Host PSI thresholds and timing for automatic resource-pressure parking.
    /// `#[serde(default)]` keeps configuration files written before this
    /// policy valid.
    #[serde(default)]
    pub pressure: PressureConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawMemoryConfig")]
pub struct MemoryConfig {
    pub enabled: bool,
    pub budget_mb: Option<u64>,
    /// No longer used: panes have a hard limit (`pane_max_mb`) instead of a
    /// soft one. Still parsed so existing files load and doctor can say so.
    #[serde(skip_serializing_if = "is_unused_soft_limit_default")]
    pub session_high_mb: u64,
    /// Give every pane a hard memory limit.
    pub pane_limit: bool,
    /// Default hard limit per pane. `None` = 25% of RAM.
    pub pane_max_mb: Option<u64>,
    /// Pause the pane that is exhausting the machine's memory.
    pub emergency_pause: bool,
    /// Free memory, in percent, below which a pane may be paused.
    pub pause_below_pct: u8,
    /// Free memory, in percent, above which paused panes resume.
    pub clear_above_pct: u8,
    /// Record per-pane memory history.
    pub history: bool,
}

/// `[memory]` as written by hand. A value of the wrong type or size counts as
/// missing: the daemon refuses to start with a file it can't parse, and then no
/// pane comes back.
#[derive(Deserialize)]
struct RawMemoryConfig {
    enabled: Option<bool>,
    budget_mb: Option<u64>,
    session_high_mb: Option<u64>,
    #[serde(default, deserialize_with = "if_usable")]
    pane_limit: Option<bool>,
    #[serde(default, deserialize_with = "if_usable")]
    pane_max_mb: Option<u64>,
    #[serde(default, deserialize_with = "if_usable")]
    emergency_pause: Option<bool>,
    #[serde(default, deserialize_with = "if_usable")]
    pause_below_pct: Option<u8>,
    #[serde(default, deserialize_with = "if_usable")]
    clear_above_pct: Option<u8>,
    #[serde(default, deserialize_with = "if_usable")]
    history: Option<bool>,
}

fn if_usable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    Ok(toml::Value::deserialize(deserializer)?.try_into().ok())
}

impl From<RawMemoryConfig> for MemoryConfig {
    fn from(raw: RawMemoryConfig) -> Self {
        let defaults = Self::default();
        Self {
            enabled: raw.enabled.unwrap_or(defaults.enabled),
            budget_mb: raw.budget_mb,
            session_high_mb: raw.session_high_mb.unwrap_or(defaults.session_high_mb),
            pane_limit: raw.pane_limit.unwrap_or(defaults.pane_limit),
            pane_max_mb: raw.pane_max_mb,
            emergency_pause: raw.emergency_pause.unwrap_or(defaults.emergency_pause),
            pause_below_pct: raw.pause_below_pct.unwrap_or(defaults.pause_below_pct),
            clear_above_pct: raw.clear_above_pct.unwrap_or(defaults.clear_above_pct),
            history: raw.history.unwrap_or(defaults.history),
        }
    }
}

const UNUSED_SOFT_LIMIT_MB: u64 = 4096;

fn is_unused_soft_limit_default(mb: &u64) -> bool {
    *mb == UNUSED_SOFT_LIMIT_MB
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            budget_mb: None,
            session_high_mb: UNUSED_SOFT_LIMIT_MB,
            pane_limit: true,
            pane_max_mb: None,
            emergency_pause: true,
            pause_below_pct: 8,
            clear_above_pct: 25,
            history: true,
        }
    }
}

impl MemoryConfig {
    /// Replace values that would pause or kill everything with safe ones. A
    /// typo in a hand-edited file must never take the panes down.
    pub fn normalized(&self) -> MemoryConfig {
        let defaults = MemoryConfig::default();
        let pause_below_pct = match self.pause_below_pct {
            pct @ 2..=30 => pct,
            _ => defaults.pause_below_pct,
        };
        let clear_above_pct = match self.clear_above_pct {
            pct @ 10..=60 => pct,
            _ => defaults.clear_above_pct,
        }
        .max(pause_below_pct + 5);
        MemoryConfig {
            pause_below_pct,
            clear_above_pct,
            pane_max_mb: self.pane_max_mb.filter(|mb| *mb >= 512),
            ..self.clone()
        }
    }

    pub fn budget_kb(&self, physical_kb: Option<u64>, cgroup_limit_kb: Option<u64>) -> Option<u64> {
        let requested = self
            .budget_mb
            .map(|mb| mb.saturating_mul(1024))
            .or_else(|| physical_kb.map(|kb| kb / 2))
            .or(cgroup_limit_kb)?
            .max(512 * 1024);
        Some(cgroup_limit_kb.map_or(requested, |limit| requested.min(limit)))
    }
}

/// Configurable Linux PSI policy thresholds and timings.
///
/// Percentages are PSI `avg10` percentages. They are normalized while
/// deserializing so malformed configuration cannot accidentally create a
/// permanently disabled or hot-looping policy.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PressureConfig {
    pub cpu_some_percent: f64,
    pub io_full_percent: f64,
    pub memory_full_percent: f64,
    pub sustain_seconds: u64,
    pub cooldown_seconds: u64,
}

impl Default for PressureConfig {
    fn default() -> Self {
        Self {
            cpu_some_percent: 25.0,
            io_full_percent: 20.0,
            memory_full_percent: 2.0,
            sustain_seconds: 120,
            cooldown_seconds: 10,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
struct RawPressureConfig {
    cpu_some_percent: Option<f64>,
    io_full_percent: Option<f64>,
    memory_full_percent: Option<f64>,
    sustain_seconds: Option<u64>,
    cooldown_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct RawConfigDiagnostics {
    pressure: Option<RawPressureConfig>,
}

impl PressureConfig {
    fn normalized_percent(value: Option<f64>, default: f64) -> f64 {
        value
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 100.0))
            .unwrap_or(default)
    }

    fn normalized_interval(value: Option<u64>, default: u64) -> u64 {
        value.filter(|value| *value != 0).unwrap_or(default)
    }
}

impl RawPressureConfig {
    fn was_normalized(self) -> bool {
        [
            self.cpu_some_percent,
            self.io_full_percent,
            self.memory_full_percent,
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.is_finite() || !(0.0..=100.0).contains(&value))
            || [self.sustain_seconds, self.cooldown_seconds]
                .into_iter()
                .flatten()
                .any(|value| value == 0)
    }
}

impl<'de> Deserialize<'de> for PressureConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawPressureConfig::deserialize(deserializer)?;
        let defaults = Self::default();
        Ok(Self {
            cpu_some_percent: Self::normalized_percent(
                raw.cpu_some_percent,
                defaults.cpu_some_percent,
            ),
            io_full_percent: Self::normalized_percent(
                raw.io_full_percent,
                defaults.io_full_percent,
            ),
            memory_full_percent: Self::normalized_percent(
                raw.memory_full_percent,
                defaults.memory_full_percent,
            ),
            sustain_seconds: Self::normalized_interval(
                raw.sustain_seconds,
                defaults.sustain_seconds,
            ),
            cooldown_seconds: Self::normalized_interval(
                raw.cooldown_seconds,
                defaults.cooldown_seconds,
            ),
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            claude_path: None,
            grok_path: None,
            codex_path: None,
            opencode_path: None,
            hermes_path: None,
            pi_path: None,
            muse_path: None,
            snapshot_interval_secs: 10,
            scrollback_bytes: 2 * 1024 * 1024,
            memory: MemoryConfig::default(),
            pressure: PressureConfig::default(),
        }
    }
}

/// Filesystem-backed state store rooted at a directory.
pub struct StateStore {
    root: PathBuf,
    /// Stat-keyed parse caches for the small per-session metadata JSON files.
    /// `session_infos()` reads every one of them on every control gesture, and
    /// the web mosaic re-reads them once a second; a stat (one syscall) then
    /// replaces an open+read+parse per file per call. See [`FileCache`].
    session_cache: FileCache<SessionMeta>,
    claude_cache: FileCache<ClaudeMeta>,
    /// Serializes the recovery journal's complete read-modify-atomic-write
    /// transaction so concurrent connection/reap threads cannot lose appends.
    recovery_lock: Mutex<()>,
    /// Own lock for the closed-pane journal. Recovery events and closed
    /// sessions must not share one, or a long recovery rewrite stalls reopen.
    closed_lock: Mutex<()>,
}

/// Stat-keyed parse cache for small metadata files that are read far more
/// often than they are written.
///
/// A hit is one `stat` (file identity + mtime + len match) returning the previously parsed
/// value; anything else — created, rewritten, deleted, recreated — falls
/// through to `load`, whose result is cached under the stat observed BEFORE
/// the load. That ordering is deliberately conservative: if the file changes
/// between the stat and the load, the stale stamp guarantees the NEXT call
/// re-reads (one wasted read, never a wrong value served twice).
///
/// Correctness does not depend on writers cooperating: every write path here
/// is an atomic tmp+rename, so a changed file always has a new file identity,
/// and an externally deleted file fails its stat and is evicted.
/// Filesystem stamp paired with the parsed value — the cache key + payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    volume: u32,
    #[cfg(windows)]
    index: u64,
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::metadata(path).ok()?;
            Some(Self {
                modified: metadata.modified().ok(),
                len: metadata.len(),
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            };

            let file = fs::File::open(path).ok()?;
            let metadata = file.metadata().ok()?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: `file` owns a valid handle for this call and `info`
            // points to writable storage of the required structure.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                // Correctness beats caching when file identity is unavailable.
                return None;
            }
            Some(Self {
                modified: metadata.modified().ok(),
                len: metadata.len(),
                volume: info.dwVolumeSerialNumber,
                index: u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            })
        }
    }
}

type CacheEntry<T> = (FileStamp, T);

struct FileCache<T> {
    entries: Mutex<HashMap<PathBuf, CacheEntry<T>>>,
}

impl<T: Clone> FileCache<T> {
    fn new() -> Self {
        FileCache {
            entries: Mutex::new(HashMap::new()),
        }
    }
    /// Return the parsed contents of `path`, re-running `load` only when the
    /// file stamp no longer matches the cached entry. `load` mirrors
    /// [`StateStore::read_json`]: `Ok(None)` for a missing file.
    fn get<F>(&self, path: &Path, load: F) -> anyhow::Result<Option<T>>
    where
        F: FnOnce(&Path) -> anyhow::Result<Option<T>>,
    {
        let stamp = FileStamp::read(path);
        if let Some(stamp) = stamp {
            if let Some((cached_stamp, value)) = self.entries.lock().unwrap().get(path) {
                if *cached_stamp == stamp {
                    return Ok(Some(value.clone()));
                }
            }
        }
        let loaded = load(path)?;
        let mut entries = self.entries.lock().unwrap();
        match (&stamp, &loaded) {
            (Some(stamp), Some(value)) => {
                entries.insert(path.to_path_buf(), (*stamp, value.clone()));
            }
            _ => {
                // Deleted/unstattable, or nothing to remember: drop any stale
                // entry so it cannot outlive its file.
                entries.remove(path);
            }
        }
        Ok(loaded)
    }
}

impl StateStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        StateStore {
            root: root.into(),
            session_cache: FileCache::new(),
            claude_cache: FileCache::new(),
            recovery_lock: Mutex::new(()),
            closed_lock: Mutex::new(()),
        }
    }

    fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    fn claude_dir(&self) -> PathBuf {
        self.root.join("claude")
    }

    fn scrollback_dir(&self) -> PathBuf {
        self.root.join("scrollback")
    }

    fn session_path(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(format!("{name}.json"))
    }

    fn claude_path(&self, name: &str) -> PathBuf {
        self.claude_dir().join(format!("{name}.json"))
    }

    fn scrollback_path(&self, name: &str) -> PathBuf {
        self.scrollback_dir().join(format!("{name}.bin"))
    }

    fn rename_journal_path(&self) -> PathBuf {
        self.root.join("rename.json")
    }

    fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    fn recovery_events_path(&self) -> PathBuf {
        self.root.join("recovery-events.json")
    }

    fn closed_sessions_path(&self) -> PathBuf {
        self.root.join("closed-sessions.json")
    }

    /// Atomically write `bytes` to `path`: create parent dirs, write a
    /// same-directory temp file, then rename over the final path. The temp
    /// name carries the pid (unique across processes) AND a per-call atomic
    /// counter (unique across threads) — a pid-only name let two threads of
    /// the same process share a tmp path and interleave write/rename.
    /// Atomically replace a daemon-owned file, including generated shell startup files.
    pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        Self::atomic_write_inner(path, bytes, None)
    }

    fn atomic_write_inner(
        path: &Path,
        bytes: &[u8],
        _fail: Option<AtomicFailPoint>,
    ) -> anyhow::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("path has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)?;
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("path has no file name: {}", path.display()))?
            .to_string_lossy();
        // Exclusive creation: a temp name that already exists belongs to
        // someone else (a crashed writer from a previous daemon life whose
        // pid+sequence we reused, or a hostile plant). `File::create` would
        // truncate it and our cleanup would later delete a file we do not
        // own; `create_new` + retry with the next sequence never touches it.
        let mut attempts = 0u32;
        let (tmp_path, mut tmp) = loop {
            #[cfg(test)]
            if _fail == Some(AtomicFailPoint::Create) {
                anyhow::bail!("injected create failure");
            }
            attempts += 1;
            let seq = STATE_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = parent.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if attempts >= 1_000 {
                        // Practically unreachable (each retry takes a fresh
                        // sequence); bounds a pathological directory full of
                        // planted temp names instead of spinning forever.
                        anyhow::bail!(
                            "could not allocate a unique temp name for {}: {}",
                            path.display(),
                            error
                        );
                    }
                }
                Err(error) => return Err(error.into()),
            }
        };
        // Scoped cleanup: every early return below removes OUR temp file (and
        // only ours — it was created exclusively above) while preserving the
        // original error. The guard is disarmed the moment the rename makes
        // the temp the visible target: after that, a directory-sync failure
        // reports uncertain durability but must never delete the new file.
        let mut cleanup = TmpCleanup { path: tmp_path, armed: true };
        #[cfg(test)]
        if _fail == Some(AtomicFailPoint::Write) {
            anyhow::bail!("injected write failure");
        }
        tmp.write_all(bytes)?;
        #[cfg(test)]
        if _fail == Some(AtomicFailPoint::SyncFile) {
            anyhow::bail!("injected file sync failure");
        }
        tmp.sync_all()?;
        drop(tmp);
        #[cfg(test)]
        if _fail == Some(AtomicFailPoint::Replace) {
            anyhow::bail!("injected replace failure");
        }
        Self::replace_atomic(&cleanup.path, path)?;
        cleanup.armed = false;
        #[cfg(test)]
        if _fail == Some(AtomicFailPoint::SyncDir) {
            anyhow::bail!("injected directory sync failure");
        }
        Self::sync_dir(parent)?;
        Ok(())
    }

    /// Replace an existing target without exposing a delete-then-rename gap.
    /// Unix `rename` is atomic for files in the same directory. Windows needs
    /// its documented replace-existing form explicitly; `std::fs::rename`
    /// refuses an already-existing destination there.
    #[cfg(not(windows))]
    fn replace_atomic(tmp_path: &Path, path: &Path) -> anyhow::Result<()> {
        fs::rename(tmp_path, path)?;
        Ok(())
    }

    #[cfg(windows)]
    fn replace_atomic(tmp_path: &Path, path: &Path) -> anyhow::Result<()> {
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
        };
        let mut retry_delay = Duration::from_millis(1);
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match Self::move_file_write_through(tmp_path, path, true) {
                Ok(()) => return Ok(()),
                Err(error)
                    if matches!(
                        error.raw_os_error().map(|code| code as u32),
                        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
                    ) && Instant::now() < deadline =>
                {
                    // A competing atomic replacement temporarily holds the
                    // name. Keep both files intact and retry the documented
                    // primitive; never create a delete-then-rename exposure
                    // window or spin.
                    std::thread::sleep(retry_delay);
                    retry_delay = (retry_delay * 2).min(Duration::from_millis(25));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    #[cfg(windows)]
    fn move_file_write_through(from: &Path, to: &Path, replace: bool) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };

        let from: Vec<u16> = from
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let to: Vec<u16> = to
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let flags = MOVEFILE_WRITE_THROUGH
            | if replace {
                MOVEFILE_REPLACE_EXISTING
            } else {
                0
            };
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn sync_dir(path: &Path) -> anyhow::Result<()> {
        fs::File::open(path)?.sync_all()?;
        Ok(())
    }

    // Windows does not support opening a directory as a normal `File`, and
    // MoveFileExW's WRITE_THROUGH flag is the durable replacement boundary.
    #[cfg(windows)]
    fn sync_dir(_path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    #[cfg(not(windows))]
    fn remove_durable(path: &Path) -> anyhow::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    Self::sync_dir(parent)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// A Windows directory cannot be fsynced through `std::fs::File`. Move an
    /// authoritative file to a same-directory ignored name with write-through
    /// semantics first, so a crash can leave only a harmless tombstone rather
    /// than resurrecting the original session or rename journal.
    #[cfg(windows)]
    fn move_to_tombstone(path: &Path) -> std::io::Result<PathBuf> {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to tombstone a non-file: {}", path.display()),
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("path has no parent: {}", path.display()),
                )
            })?;
        let file_name = path
            .file_name()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("path has no file name: {}", path.display()),
                )
            })?
            .to_string_lossy();
        let mut collision = None;
        for _ in 0..64 {
            let seq = STATE_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // `.tombstone` is deliberately not `.json`/`.bin`, so normal session
            // listing can never treat it as a live artifact after a crash.
            let tombstone = parent.join(format!(
                ".{file_name}.{}.{}.tombstone",
                std::process::id(),
                seq
            ));
            match Self::move_file_write_through(path, &tombstone, false) {
                Ok(()) => {
                    #[cfg(test)]
                    durable_remove_probe::record(path, &tombstone);
                    return Ok(tombstone);
                }
                Err(error) if Self::is_tombstone_collision(&error) => {
                    collision = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(collision.unwrap_or_else(|| {
            std::io::Error::other(format!(
                "could not allocate a tombstone name for {}",
                path.display()
            ))
        }))
    }

    #[cfg(windows)]
    fn remove_durable(path: &Path) -> anyhow::Result<()> {
        match Self::move_to_tombstone(path) {
            Ok(tombstone) => {
                // The durable commit is the write-through move. A failed
                // deletion only leaves an ignored tombstone for later hygiene.
                let _ = fs::remove_file(tombstone);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    #[cfg(windows)]
    fn is_tombstone_collision(error: &std::io::Error) -> bool {
        use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};

        matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS)
        )
    }

    /// Read and deserialize a JSON file, returning `Ok(None)` if it doesn't
    /// exist and `Err` if it exists but fails to parse.
    fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> anyhow::Result<Option<T>> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(value)?;
        Self::atomic_write(path, &bytes)
    }

    /// Remove a file if it exists; missing files are not an error.
    fn remove_if_exists(path: &Path) -> anyhow::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write_session(&self, m: &SessionMeta) -> anyhow::Result<()> {
        Self::write_json(&self.session_path(&m.name), m)
    }

    pub fn read_session(&self, name: &str) -> anyhow::Result<Option<SessionMeta>> {
        self.session_cache.get(&self.session_path(name), Self::read_json)
    }

    pub fn list_sessions(&self) -> anyhow::Result<Vec<SessionMeta>> {
        let dir = self.sessions_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };

        let mut sessions = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            // Tolerate a corrupt/unreadable file exactly like the original
            // inline read did: skip it, never fail the whole listing (a single
            // bad JSON must not abort daemon start).
            if let Ok(Some(meta)) = self.session_cache.get(&path, Self::read_json) {
                sessions.push(meta);
            }
        }
        Ok(sessions)
    }

    /// Resolve a rename interrupted before its two metadata names can be
    /// mistaken for independent sessions. The journal is durable before any
    /// destination artifact is published. Callers must serialize this with
    /// rename; the manager does so with its outer maintenance lock. Returns
    /// `false` when the authoritative metadata is safe to restore but orphan
    /// cleanup remains retryable under the durable journal.
    pub fn recover_pending_rename(&self) -> anyhow::Result<bool> {
        let journal_path = self.rename_journal_path();
        let Some(journal) = Self::read_json::<RenameJournal>(&journal_path)? else {
            return Ok(true);
        };
        if journal.from == journal.to
            || journal.source.name != journal.from
            || [&journal.from, &journal.to].into_iter().any(|name| {
                name.is_empty()
                    || name.len() > 200
                    || name == "."
                    || name == ".."
                    || name.contains('/')
                    || name.contains('\0')
            })
        {
            anyhow::bail!("invalid pending rename journal");
        }

        let from = self.read_session(&journal.from)?;
        let to = self.read_session(&journal.to)?;
        let mut expected_to = journal.source.clone();
        expected_to.name = journal.to.clone();
        if from.as_ref().is_some_and(|meta| meta != &journal.source)
            || to.as_ref().is_some_and(|meta| meta != &expected_to)
        {
            anyhow::bail!("pending rename metadata does not match its journal");
        }

        match (from.is_some(), to.is_some()) {
            // Destination metadata is published only after every matching
            // artifact is durable, so it wins deterministically.
            (_, true) => {
                let from_path = self.session_path(&journal.from);
                if let Err(error) = Self::remove_durable(&from_path) {
                    // remove_file may have succeeded before its directory
                    // fsync failed. In that case one authoritative metadata
                    // record is already visible and the journal makes the
                    // durability warning safely retryable.
                    if self.read_session(&journal.from)?.is_some() {
                        return Err(error);
                    }
                    eprintln!(
                        "amber state: recovered rename but could not sync {}: {error}",
                        from_path.display()
                    );
                }
                if self.cleanup_rename_artifacts(&journal.from).is_err() {
                    return Ok(false);
                }
            }
            // Destination metadata was never published: retain the complete
            // source and discard any unreferenced destination copies.
            (true, false) => {
                if self.cleanup_rename_artifacts(&journal.to).is_err() {
                    return Ok(false);
                }
            }
            (false, false) => anyhow::bail!("pending rename has no session metadata"),
        }
        match Self::remove_durable(&journal_path) {
            Ok(()) => Ok(true),
            Err(error) => {
                eprintln!("amber state: recovered rename but could not remove journal: {error}");
                Ok(false)
            }
        }
    }

    fn cleanup_rename_artifacts(&self, name: &str) -> anyhow::Result<()> {
        let mut first_error = None;
        for path in [
            self.claude_path(name),
            self.claude_settings_path(name),
            self.scrollback_path(name),
        ] {
            if let Err(error) = Self::remove_durable(&path) {
                let error = anyhow::anyhow!("could not remove {}: {error}", path.display());
                eprintln!("amber state: recovered rename but {error}");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn remove_session(&self, name: &str) -> anyhow::Result<()> {
        Self::remove_if_exists(&self.claude_path(name))?;
        // The generated per-session claude settings file. Missed originally, so
        // every killed claude pane left one behind forever — `rename_session`
        // moves it, and only removal was blind to it.
        Self::remove_if_exists(&self.claude_settings_path(name))?;
        Self::remove_if_exists(&self.scrollback_path(name))?;
        // Authoritative metadata is the retry record (including the cgroup
        // slot), so remove it only after every optional artifact is gone.
        Self::remove_if_exists(&self.session_path(name))?;
        Ok(())
    }

    /// Path of a session's generated claude settings file (the `SessionStart`
    /// hook). Its CONTENT is name-independent (the hook command is
    /// `<exe> hook`; the name reaches it via `AMBER_SESSION`), so a rename only
    /// has to move the file — nothing inside it needs rewriting.
    fn claude_settings_path(&self, name: &str) -> PathBuf {
        self.claude_dir().join(format!("{name}.settings.json"))
    }

    /// Move every name-keyed artifact of `from` to `to`, rewriting the embedded
    /// `SessionMeta.name`. Used by a cross-tab pane move: the tab is encoded in
    /// the session name, so moving a pane IS a rename.
    ///
    /// Destination artifacts are preflighted and any completed artifact copies
    /// are rolled back on a pre-commit error. A durable intent journal links
    /// the names across a crash; crash-safe ordering then copies the optional
    /// artifacts while retaining their sources, writes `sessions/<to>.json`,
    /// and removes `sessions/<from>.json`. The old artifacts are
    /// garbage-collected only after that metadata commit.
    /// `sessions/*.json` is what `list_sessions` (and therefore restore)
    /// enumerates, so a crash at any point leaves either the old fully
    /// restorable session or the new one — never metadata without its matching
    /// resume record. A crash between publishing `to` and removing `from`
    /// leaves both files, but startup recovery consumes the journal before
    /// listing sessions, so one conversation is never resumed twice.
    pub fn rename_session(&self, from: &str, to: &str) -> anyhow::Result<()> {
        self.rename_session_with_checkpoint(from, to, |_| Ok(()))
    }

    fn rename_session_with_checkpoint(
        &self,
        from: &str,
        to: &str,
        mut checkpoint: impl FnMut(usize) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut meta = self
            .read_session(from)?
            .ok_or_else(|| anyhow::anyhow!("no such session: {from}"))?;
        let copies = [
            (self.claude_path(from), self.claude_path(to)),
            (self.claude_settings_path(from), self.claude_settings_path(to)),
            (self.scrollback_path(from), self.scrollback_path(to)),
        ];
        let journal_path = self.rename_journal_path();
        let to_meta = self.session_path(to);
        if journal_path.exists() {
            anyhow::bail!("another session rename is pending recovery");
        }
        if to_meta.exists() {
            anyhow::bail!("target session artifact already exists: {}", to_meta.display());
        }
        if let Some((_, path)) = copies.iter().find(|(_, path)| path.exists()) {
            anyhow::bail!("target session artifact already exists: {}", path.display());
        }

        let journal = RenameJournal {
            from: from.to_string(),
            to: to.to_string(),
            source: meta.clone(),
        };
        if let Err(error) = Self::write_json(&journal_path, &journal) {
            let created = journal_path
                .exists()
                .then(|| journal_path.clone())
                .into_iter()
                .collect::<Vec<_>>();
            return self.rename_precommit_error(error, &created);
        }
        checkpoint(0)?;

        // PRE-COMMIT: copy every optional artifact while leaving the source
        // completely intact. A process crash here restores `from`; destination
        // copies are unreferenced because no destination metadata exists yet.
        let mut created = vec![journal_path.clone()];
        for (index, (old, new)) in copies.iter().enumerate() {
            let bytes = match fs::read(old) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return self.rename_precommit_error(error.into(), &created),
            };
            if let Err(error) = Self::atomic_write(new, &bytes) {
                let mut rollback = created.clone();
                // `atomic_write` may have completed its rename and then failed
                // the directory fsync. Include that visible destination in the
                // rollback instead of stranding an orphan that blocks retries.
                if new.exists() {
                    rollback.push(new.clone());
                }
                return self.rename_precommit_error(error, &rollback);
            }
            created.push(new.clone());
            checkpoint(index + 1)?;
        }

        // COMMIT PREPARATION: publish `to` only after all of its artifacts are
        // durable. Until `from` metadata is removed, both listed names are
        // fully restorable and point at matching resume records.
        meta.name = to.to_string();
        if let Err(error) = self.write_session(&meta) {
            let mut rollback = created.clone();
            if to_meta.exists() {
                rollback.push(to_meta.clone());
            }
            return self.rename_precommit_error(error, &rollback);
        }
        checkpoint(4)?;

        // COMMIT POINT: remove and durably record disappearance of the source
        // metadata. If this normal operation fails, destination publication is
        // rolled back while the source is still authoritative. Once the source
        // name is gone, the rename is committed in the live filesystem; any
        // late durability warning must not delete the new authoritative record.
        let from_meta = self.session_path(from);
        if let Err(error) = Self::remove_durable(&from_meta) {
            if from_meta.exists() {
                let mut rollback = created.clone();
                rollback.push(to_meta);
                return self.rename_precommit_error(error, &rollback);
            } else {
                eprintln!(
                    "amber state: renamed session but could not confirm durable metadata removal: {error}"
                );
            }
        }
        checkpoint(5)?;

        // POST-COMMIT garbage collection. Failure here must not report the
        // rename as failed: the manager would attempt an in-memory rollback
        // even though `to` is now authoritative. The durable journal retains
        // ownership of leftover source artifacts until recovery removes them.
        let mut cleanup_failed = false;
        for (offset, (old, _)) in copies.iter().enumerate() {
            if let Err(error) = Self::remove_durable(old) {
                eprintln!(
                    "amber state: renamed session but could not remove {}: {error}",
                    old.display()
                );
                cleanup_failed = true;
            }
            checkpoint(6 + offset)?;
        }
        if !cleanup_failed {
            if let Err(error) = Self::remove_durable(&journal_path) {
                eprintln!("amber state: renamed session but could not remove journal: {error}");
            }
        }
        checkpoint(9)?;
        Ok(())
    }

    fn rename_precommit_error<T>(
        &self,
        error: anyhow::Error,
        destination_paths: &[PathBuf],
    ) -> anyhow::Result<T> {
        for path in destination_paths.iter().rev() {
            if let Err(rollback) = Self::remove_durable(path) {
                anyhow::bail!("{error}; rename rollback failed: {rollback}");
            }
        }
        Err(error)
    }

    /// Append one lifecycle record as a bounded atomic transaction.
    pub fn append_recovery_event(&self, mut event: RecoveryEvent) -> anyhow::Result<RecoveryEvent> {
        let _guard = self.recovery_lock.lock().unwrap();
        let path = self.recovery_events_path();
        let mut events = Self::read_json::<Vec<RecoveryEvent>>(&path)?.unwrap_or_default();
        event.sequence = events.last().map_or(1, |previous| previous.sequence.wrapping_add(1).max(1));
        event.level = match event.level.as_str() {
            "warning" | "error" => event.level,
            _ => "info".to_string(),
        };
        event.event = event.event.chars().take(80).collect();
        event.session = event.session.map(|value| value.chars().take(200).collect());
        event.detail = event.detail.chars().take(RECOVERY_DETAIL_CAP).collect();
        events.push(event.clone());
        if events.len() > RECOVERY_EVENT_CAP {
            let overflow = events.len() - RECOVERY_EVENT_CAP;
            events.drain(..overflow);
        }
        Self::write_json(&path, &events)?;
        Ok(event)
    }

    /// Return the newest bounded suffix in chronological order.
    pub fn list_recovery_events(&self, limit: u16) -> anyhow::Result<Vec<RecoveryEvent>> {
        let _guard = self.recovery_lock.lock().unwrap();
        let events = Self::read_json::<Vec<RecoveryEvent>>(&self.recovery_events_path())?
            .unwrap_or_default();
        let limit = if limit == 0 { 200 } else { usize::from(limit).min(RECOVERY_EVENT_CAP) };
        Ok(events[events.len().saturating_sub(limit)..].to_vec())
    }

    pub fn clear_recovery_events(&self) -> anyhow::Result<()> {
        let _guard = self.recovery_lock.lock().unwrap();
        Self::write_json(&self.recovery_events_path(), &Vec::<RecoveryEvent>::new())
    }

    /// Record a closed pane at the front of the journal. The same id replaces
    /// its previous row. Past the cap, the oldest row is dropped.
    pub fn archive_closed(&self, record: &ClosedSession) -> anyhow::Result<()> {
        let _guard = self.closed_lock.lock().unwrap();
        let record = Self::normalize_closed(record)?;
        let mut rows = self.load_closed_rows()?;
        rows.retain(|row| row.id != record.id);
        rows.insert(0, record);
        if rows.len() > CLOSED_SESSION_CAP {
            rows.truncate(CLOSED_SESSION_CAP);
        }
        Self::write_json(&self.closed_sessions_path(), &rows)
    }

    /// Newest first. A record that fails validation is skipped so one corrupt
    /// row cannot hide the rest of the journal.
    pub fn list_closed(&self) -> anyhow::Result<Vec<ClosedSession>> {
        let _guard = self.closed_lock.lock().unwrap();
        self.load_closed_rows()
    }

    /// Remove one row and return it. Missing id is `Ok(None)`.
    pub fn take_closed(&self, id: &str) -> anyhow::Result<Option<ClosedSession>> {
        let _guard = self.closed_lock.lock().unwrap();
        let mut rows = self.load_closed_rows()?;
        let Some(pos) = rows.iter().position(|row| row.id == id) else {
            return Ok(None);
        };
        let taken = rows.remove(pos);
        Self::write_json(&self.closed_sessions_path(), &rows)?;
        Ok(Some(taken))
    }

    /// Put a taken row back at the front. Used when reopen fails after the
    /// row was consumed. Over cap, the oldest other row is dropped.
    pub fn restore_closed(&self, record: &ClosedSession) -> anyhow::Result<()> {
        let _guard = self.closed_lock.lock().unwrap();
        let record = Self::normalize_closed(record)?;
        let mut rows = self.load_closed_rows()?;
        rows.retain(|row| row.id != record.id);
        rows.insert(0, record);
        if rows.len() > CLOSED_SESSION_CAP {
            rows.truncate(CLOSED_SESSION_CAP);
        }
        Self::write_json(&self.closed_sessions_path(), &rows)
    }

    /// Drop one row. Missing id is success. Does not call `take_closed`:
    /// that method takes `closed_lock`, and this mutex is not reentrant.
    pub fn forget_closed(&self, id: &str) -> anyhow::Result<()> {
        let _guard = self.closed_lock.lock().unwrap();
        let mut rows = self.load_closed_rows()?;
        let before = rows.len();
        rows.retain(|row| row.id != id);
        if rows.len() != before {
            Self::write_json(&self.closed_sessions_path(), &rows)?;
        }
        Ok(())
    }

    fn normalize_closed(record: &ClosedSession) -> anyhow::Result<ClosedSession> {
        let mut record = record.clone();
        if !is_closed_id(&record.id) {
            anyhow::bail!("closed session id is not 16-64 lowercase hex characters");
        }
        if !is_closed_name(&record.name) {
            anyhow::bail!("closed session name is empty, too long, or contains a control or slash");
        }
        let cwd = record.cwd.to_string_lossy();
        if cwd.is_empty()
            || cwd.len() > CLOSED_PATH_MAX
            || cwd.chars().any(char::is_control)
        {
            anyhow::bail!("closed session cwd is empty, too long, or contains a control character");
        }
        record.title = match record.title.as_deref() {
            None => None,
            Some(title) => {
                let title = title.trim_matches(char::is_whitespace);
                if title.is_empty() {
                    None
                } else if title.len() > CLOSED_TITLE_MAX || title.chars().any(char::is_control) {
                    anyhow::bail!("closed session title is too long or contains a control character");
                } else {
                    Some(title.to_string())
                }
            }
        };
        record.session_id = match record.session_id.as_deref() {
            None => None,
            Some(id) if is_closed_token(id, CLOSED_NAME_MAX) => Some(id.to_string()),
            Some(_) => anyhow::bail!("closed session id is empty, too long, or contains a control or slash"),
        };
        record.session_file = match record.session_file.as_deref() {
            None => None,
            Some(path) => {
                let text = path.to_string_lossy();
                if text.is_empty()
                    || text.len() > CLOSED_PATH_MAX
                    || text.chars().any(char::is_control)
                {
                    anyhow::bail!("closed session file is empty, too long, or contains a control character");
                }
                Some(PathBuf::from(text.as_ref()))
            }
        };
        Ok(record)
    }

    fn load_closed_rows(&self) -> anyhow::Result<Vec<ClosedSession>> {
        let path = self.closed_sessions_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let values: Vec<serde_json::Value> = serde_json::from_str(&text)?;
        Ok(values
            .into_iter()
            .filter_map(|value| {
                let row = serde_json::from_value::<ClosedSession>(value).ok()?;
                Self::normalize_closed(&row).ok()
            })
            .collect())
    }

    pub fn write_scrollback(&self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        Self::atomic_write(&self.scrollback_path(name), bytes)
    }

    /// Whether a scrollback file exists for `name`. The snapshot's
    /// changed-check trusts its in-memory stamp only while the file the
    /// stamp describes is actually there — a deleted file must force a
    /// rewrite even when the ring counter is unchanged.
    pub fn scrollback_exists(&self, name: &str) -> bool {
        // A directory squatting on the path is not a saved scrollback file.
        fs::metadata(self.scrollback_path(name)).is_ok_and(|m| m.is_file())
    }

    pub fn read_scrollback(&self, name: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match fs::read(self.scrollback_path(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write_claude(&self, name: &str, m: &ClaudeMeta) -> anyhow::Result<()> {
        Self::write_json(&self.claude_path(name), m)
    }

    pub fn read_claude(&self, name: &str) -> anyhow::Result<Option<ClaudeMeta>> {
        self.claude_cache.get(&self.claude_path(name), Self::read_json)
    }

    /// Remove a session's recorded agent id, if any. Missing file is not an
    /// error (mirrors `remove_if_exists` discipline of the other removers).
    pub fn remove_claude(&self, name: &str) -> anyhow::Result<()> {
        Self::remove_if_exists(&self.claude_path(name))
    }

    pub fn write_snapshot_health(&self, health: &SnapshotHealth) -> anyhow::Result<()> {
        Self::write_json(&self.root.join("snapshot-health.json"), health)
    }

    /// Last written snapshot health, if any. A corrupt file reads as absent:
    /// health is advisory proof, never a reason to fail a doctor/status run.
    pub fn read_snapshot_health(&self) -> Option<SnapshotHealth> {
        let text = fs::read_to_string(self.root.join("snapshot-health.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Whether the settings file still sets `session_high_mb`, which has no
    /// effect any more.
    pub fn sets_unused_soft_limit(&self) -> bool {
        fs::read_to_string(self.config_path())
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .and_then(|table| Some(table.get("memory")?.as_table()?.contains_key("session_high_mb")))
            .unwrap_or(false)
    }

    pub fn load_config(&self) -> anyhow::Result<Config> {
        match fs::read_to_string(self.config_path()) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// One line for each `[memory]` value in the config file that is replaced
    /// by a safe one, for logs and `amber ctl doctor`.
    pub fn unusable_memory_settings(&self) -> Vec<String> {
        let Ok(source) = fs::read_to_string(self.config_path()) else { return Vec::new() };
        let Ok(file) = source.parse::<toml::Table>() else { return Vec::new() };
        let Some(written) = file.get("memory").and_then(toml::Value::as_table) else {
            return Vec::new();
        };
        let used = written.clone().try_into::<MemoryConfig>().ok();
        let used = used.and_then(|memory| toml::Table::try_from(memory.normalized()).ok());
        let Some(used) = used else { return Vec::new() };
        ["pane_limit", "pane_max_mb", "emergency_pause", "pause_below_pct", "clear_above_pct", "history"]
            .into_iter()
            .filter_map(|key| {
                let wrote = written.get(key).filter(|value| used.get(key) != Some(value))?;
                let instead = used.get(key).map_or("the default".into(), toml::Value::to_string);
                Some(format!("[memory] {key} = {wrote} can't be used, using {instead}"))
            })
            .collect()
    }

    /// Changes whenever the config file does. `None` when there is no file.
    pub fn config_stamp(&self) -> Option<(std::time::SystemTime, u64)> {
        let meta = fs::metadata(self.config_path()).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    /// Load configuration plus a one-shot startup diagnostic indicating that
    /// explicit pressure values were clamped or replaced with safe defaults.
    /// The diagnostic is kept outside [`Config`] so its public data shape and
    /// serialization contract remain unchanged.
    pub fn load_config_with_diagnostics(&self) -> anyhow::Result<(Config, bool)> {
        match fs::read_to_string(self.config_path()) {
            Ok(source) => {
                let config = toml::from_str(&source)?;
                let diagnostics: RawConfigDiagnostics = toml::from_str(&source)?;
                let pressure_was_normalized = diagnostics
                    .pressure
                    .is_some_and(RawPressureConfig::was_normalized);
                Ok((config, pressure_was_normalized))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok((Config::default(), false))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn save_config(&self, c: &Config) -> anyhow::Result<()> {
        let s = toml::to_string_pretty(c)?;
        Self::atomic_write(&self.config_path(), s.as_bytes())
    }
}

#[cfg(all(test, windows))]
mod durable_remove_probe {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static MOVES: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());

    pub(super) fn record(source: &Path, tombstone: &Path) {
        MOVES.lock().unwrap().push((source.to_path_buf(), tombstone.to_path_buf()));
    }

    pub(super) fn take() -> Vec<(PathBuf, PathBuf)> {
        std::mem::take(&mut *MOVES.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Barrier};
    use tempfile::tempdir;

    fn sample_session(name: &str) -> SessionMeta {
        SessionMeta {
            name: name.to_string(),
            cwd: PathBuf::from("/tmp/proj"),
            kind: SessionKind::Shell,
            updated: 1_700_000_000,
            title: None,
            resume_as_claude: false,
            resume_as_muse: false,
            resume_as_codex: false,
            resume_as_opencode: false,
            run_state: None,
            slot: 1,
            protected: false,
            memory_limit_mb: None,
        }
    }

    #[test]
    fn file_cache_loads_once_until_the_file_changes() {
        // The whole point: a stat match must NOT re-run the loader (the
        // open+read+parse this cache exists to skip), and any real change —
        // content rewrite, deletion, recreation — must be seen on the next get.
        let dir = tempdir().unwrap();
        let path = dir.path().join("meta.json");
        fs::write(&path, b"one").unwrap();
        let cache: FileCache<Vec<u8>> = FileCache::new();
        let loads = std::cell::Cell::new(0u32);
        let load = |p: &Path| {
            loads.set(loads.get() + 1);
            Ok(fs::read(p).ok())
        };

        assert_eq!(cache.get(&path, load).unwrap(), Some(b"one".to_vec()));
        assert_eq!(cache.get(&path, load).unwrap(), Some(b"one".to_vec()));
        assert_eq!(loads.get(), 1, "second get re-ran the loader");

        // Rewrite with a DIFFERENT size (deterministic stat change; a same-size
        // same-mtime write is not distinguishable by stat alone and does not
        // need to be — every writer here goes through atomic rename).
        fs::write(&path, b"three-bytes-longer").unwrap();
        assert_eq!(
            cache.get(&path, load).unwrap(),
            Some(b"three-bytes-longer".to_vec())
        );
        assert_eq!(loads.get(), 2);

        fs::remove_file(&path).unwrap();
        assert_eq!(cache.get(&path, load).unwrap(), None);
        assert_eq!(loads.get(), 3);

        fs::write(&path, b"reborn").unwrap();
        assert_eq!(cache.get(&path, load).unwrap(), Some(b"reborn".to_vec()));
        assert_eq!(loads.get(), 4);
    }

    #[test]
    fn file_cache_is_shareable_across_threads() {
        // session_infos runs on connection threads while the snapshot timer
        // runs in its own thread — the cache must tolerate that sharing.
        let dir = tempdir().unwrap();
        let path = dir.path().join("x.json");
        fs::write(&path, b"data").unwrap();
        let cache: FileCache<String> = FileCache::new();
        let cache = std::sync::Arc::new(cache);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = Arc::clone(&cache);
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                cache
                    .get(&path, |p| Ok(fs::read_to_string(p).ok()))
                    .unwrap()
                    .unwrap()
            }));
        }
        for h in handles {
            assert_eq!(h.join().unwrap(), "data");
        }
    }

    #[test]
    fn list_sessions_reflects_rewrites_and_removals_without_stale_entries() {
        // The cache must never resurrect a removed session or serve a stale
        // rewrite — session_infos() feeds the app's grouping on every control
        // gesture and the web mosaic's 1 s poll.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut a = sample_session("amber-1-1-0-a");
        a.slot = 1;
        store.write_session(&a).unwrap();
        let mut b = sample_session("amber-1-1-1-b");
        b.slot = 2;
        store.write_session(&b).unwrap();

        let names = || -> Vec<String> {
            let mut v: Vec<String> =
                store.list_sessions().unwrap().into_iter().map(|m| m.name).collect();
            v.sort();
            v
        };
        assert_eq!(names(), vec!["amber-1-1-0-a", "amber-1-1-1-b"]);

        a.updated += 5;
        store.write_session(&a).unwrap();
        let listed = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .find(|m| m.name == a.name)
            .unwrap();
        assert_eq!(listed.updated, a.updated, "stale rewrite served");

        store.remove_session("amber-1-1-1-b").unwrap();
        assert_eq!(names(), vec!["amber-1-1-0-a"], "removed session resurrected");

        store.write_session(&b).unwrap();
        assert_eq!(names(), vec!["amber-1-1-0-a", "amber-1-1-1-b"]);
    }

    #[test]
    fn read_claude_sees_hook_rewrites_and_deletions() {
        // The SessionStart hook rewrites claude/<name>.json while the daemon
        // runs; a cached read that missed the rewrite would offer a stale
        // `--resume` id (and memory_candidates would misjudge parkability).
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mk = |id: &str| ClaudeMeta { session_file: None, agent_kind: None,
            session_id: id.to_string(),
            cwd: PathBuf::from("/tmp"),
            updated: 1,
        };
        store.write_claude("s", &mk("id-one")).unwrap();
        assert_eq!(store.read_claude("s").unwrap().unwrap().session_id, "id-one");
        assert_eq!(store.read_claude("s").unwrap().unwrap().session_id, "id-one");

        store.write_claude("s", &mk("id-two")).unwrap();
        assert_eq!(store.read_claude("s").unwrap().unwrap().session_id, "id-two");

        store.remove_claude("s").unwrap();
        assert_eq!(store.read_claude("s").unwrap(), None);
    }

    #[test]
    fn budget_kb_explicit_setting_overrides_the_physical_half() {
        // Auto (None): half of physical. Explicit: the setting itself — both
        // still capped by the OS cgroup limit, floored at 512 MiB. This pins
        // the semantics `amber ctl budget` relies on before any wiring exists.
        let cfg = MemoryConfig::default(); // budget_mb: None
        assert_eq!(cfg.budget_kb(Some(8_388_608), None), Some(4_194_304));

        let explicit = MemoryConfig { budget_mb: Some(20_480), ..MemoryConfig::default() };
        assert_eq!(explicit.budget_kb(Some(8_388_608), None), Some(20_971_520));
        // Capped by the service MemoryHigh when the explicit ask exceeds it.
        assert_eq!(
            explicit.budget_kb(Some(8_388_608), Some(8_388_608)),
            Some(8_388_608)
        );
        // Floor holds even for a tiny explicit value.
        let tiny = MemoryConfig { budget_mb: Some(1), ..MemoryConfig::default() };
        assert_eq!(tiny.budget_kb(None, None), Some(512 * 1024));
    }


    #[test]
    fn session_round_trip() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let meta = sample_session("alpha");

        store.write_session(&meta).unwrap();
        let read = store.read_session("alpha").unwrap();

        assert_eq!(read, Some(meta));
    }

    #[test]
    fn session_meta_tolerates_snapshots_without_run_state() {
        // An older snapshot's JSON has no `run_state` key; `#[serde(default)]`
        // must decode it as None rather than failing the whole restore.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let sessions_dir = dir.path().join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::write(
            sessions_dir.join("legacy.json"),
            br#"{"name":"legacy","cwd":"/tmp","kind":"claude","updated":1}"#,
        )
        .unwrap();

        let meta = store.read_session("legacy").unwrap().unwrap();
        assert_eq!(meta.run_state, None);
        assert!(!meta.resume_as_claude);
        assert!(!meta.resume_as_codex);
        assert!(!meta.resume_as_opencode);
        assert_eq!(meta.kind, SessionKind::Claude);
    }

    #[test]
    fn snapshot_health_roundtrips_and_flags_stale_sessions() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        assert!(store.read_snapshot_health().is_none());
        let mut health = SnapshotHealth {
            updated: 1_000,
            failures: 2,
            sessions: HashMap::from([
                ("fresh".to_string(), 990),
                ("old".to_string(), 100),
            ]),
            components: HashMap::from([(
                "fresh".to_string(),
                SessionComponentHealth {
                    metadata: 990,
                    history: 995,
                    recording: 0,
                    error: None,
                },
            )]),
            health_write_failures: 3,
            last_pass_failed_sessions: vec!["old".to_string()],
        };
        store.write_snapshot_health(&health).unwrap();
        assert_eq!(store.read_snapshot_health(), Some(health.clone()));
        health.sessions.insert("fresh".into(), 990);
        let names = vec!["fresh".to_string(), "old".to_string(), "never".to_string()];
        assert_eq!(
            health.stale_sessions(&names, 1_000, 30),
            vec!["old".to_string(), "never".to_string()]
        );
    }

    #[test]
    fn session_meta_run_state_round_trips() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut meta = sample_session("phased");
        meta.kind = SessionKind::Claude;
        meta.run_state = Some("shell-fallback".to_string());
        store.write_session(&meta).unwrap();
        assert_eq!(store.read_session("phased").unwrap(), Some(meta));
    }

    #[test]
    fn read_session_missing_returns_none() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        let read = store.read_session("nope").unwrap();

        assert_eq!(read, None);
    }

    #[test]
    fn read_session_corrupt_is_err() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let sessions_dir = dir.path().join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::write(sessions_dir.join("broken.json"), b"{ not json").unwrap();

        let result = store.read_session("broken");

        assert!(result.is_err());
    }

    #[test]
    fn list_sessions_skips_corrupt_files() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("good-a")).unwrap();
        store.write_session(&sample_session("good-b")).unwrap();
        let sessions_dir = dir.path().join("sessions");
        fs::write(sessions_dir.join("bad.json"), b"not valid json at all").unwrap();

        let mut names: Vec<String> = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        names.sort();

        assert_eq!(names, vec!["good-a".to_string(), "good-b".to_string()]);
    }

    #[test]
    fn list_sessions_empty_dir_is_empty() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        let sessions = store.list_sessions().unwrap();

        assert!(sessions.is_empty());
    }

    #[test]
    fn write_session_atomic_overwrite_second_wins() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut meta = sample_session("alpha");
        store.write_session(&meta).unwrap();

        meta.updated = 1_800_000_000;
        meta.kind = SessionKind::Claude;
        store.write_session(&meta).unwrap();

        let read = store.read_session("alpha").unwrap().unwrap();
        assert_eq!(read.updated, 1_800_000_000);
        assert_eq!(read.kind, SessionKind::Claude);

        // No leftover temp files in the sessions dir.
        let sessions_dir = dir.path().join("sessions");
        let entries: Vec<_> = fs::read_dir(&sessions_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["alpha.json".to_string()]);
    }

    #[cfg(windows)]
    #[test]
    fn durable_removal_hides_authoritative_name_before_tombstone_cleanup() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("vanished")).unwrap();
        let source = store.session_path("vanished");

        // This is the durable half of Windows removal: a crash after this
        // point can expose only the ignored tombstone, never `vanished.json`.
        let tombstone = StateStore::move_to_tombstone(&source).unwrap();
        assert!(!source.exists(), "authoritative session name survived move");
        assert!(tombstone.exists());
        assert_eq!(tombstone.extension().and_then(|ext| ext.to_str()), Some("tombstone"));
        assert!(store.list_sessions().unwrap().is_empty());

        fs::remove_file(&tombstone).unwrap();
        store.write_session(&sample_session("removed")).unwrap();
        let source = store.session_path("removed");
        StateStore::remove_durable(&source).unwrap();
        assert!(!source.exists());
        assert!(
            fs::read_dir(store.sessions_dir())
                .unwrap()
                .all(|entry| !entry.unwrap().file_name().to_string_lossy().ends_with(".tombstone")),
            "best-effort cleanup left a tombstone in the ordinary success path"
        );
    }

    #[cfg(windows)]
    #[test]
    fn durable_removal_retries_when_tombstone_name_already_exists() {
        // Catches a stale-crash tombstone blocking the no-replace Windows
        // move. A correct removal must keep the stale ignored file intact and
        // commit the authoritative source to a different tombstone name.
        let dir = tempdir().unwrap();
        let _ = durable_remove_probe::take();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("collides")).unwrap();
        let source = store.session_path("collides");
        let parent = source.parent().unwrap();
        let file_name = source.file_name().unwrap().to_string_lossy();
        let seq = 9_000_000_000u64;
        STATE_FILE_SEQ.store(seq, std::sync::atomic::Ordering::SeqCst);
        let colliding_tombstone = parent.join(format!(
            ".{file_name}.{}.{}.tombstone",
            std::process::id(),
            seq
        ));
        fs::write(&colliding_tombstone, b"stale crash tombstone").unwrap();

        StateStore::remove_durable(&source).unwrap();

        assert!(!source.exists(), "authoritative session name survived removal");
        assert_eq!(fs::read(&colliding_tombstone).unwrap(), b"stale crash tombstone");
        let moves = durable_remove_probe::take();
        let (_, tombstone) = moves.last().expect("move was not recorded");
        assert_ne!(tombstone, &colliding_tombstone);
        assert_eq!(tombstone.extension().and_then(|ext| ext.to_str()), Some("tombstone"));
        assert!(store.list_sessions().unwrap().is_empty());
    }

    #[test]
    fn concurrent_atomic_writes_to_same_path_never_error_or_interleave() {
        // Two threads in the same process hammering atomic_write on the same
        // target must not share a tmp path: sharing one lets writes
        // interleave (torn content) or lets one thread rename the tmp away
        // under the other (NotFound). The final file must be exactly one
        // thread's complete payload and no call may error.
        let dir = tempdir().unwrap();
        let target = dir.path().join("state/contended.bin");
        const ROUNDS: usize = 500;
        const LEN: usize = 64 * 1024;

        let mut handles = Vec::new();
        for byte in *b"ab" {
            let target = target.clone();
            handles.push(std::thread::spawn(move || {
                let payload = vec![byte; LEN];
                for _ in 0..ROUNDS {
                    StateStore::atomic_write(&target, &payload)?;
                }
                anyhow::Ok(())
            }));
        }
        for h in handles {
            h.join().unwrap().expect("atomic_write errored under contention");
        }

        let final_bytes = fs::read(&target).unwrap();
        assert_eq!(final_bytes.len(), LEN, "torn/truncated final file");
        assert!(
            final_bytes.iter().all(|&b| b == b'a') || final_bytes.iter().all(|&b| b == b'b'),
            "final file interleaves both threads' payloads"
        );
    }

    fn temp_files_in(dir: &Path) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("tmp"))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn atomic_write_failures_clean_up_temp_and_preserve_old_file() {
        // Every failure before the rename must (a) leave the old target
        // byte-identical, (b) leave no temp file owned by the failed
        // attempt, and (c) propagate the original step's error.
        for (fail, needle) in [
            (AtomicFailPoint::Create, "injected create failure"),
            (AtomicFailPoint::Write, "injected write failure"),
            (AtomicFailPoint::SyncFile, "injected file sync failure"),
            (AtomicFailPoint::Replace, "injected replace failure"),
        ] {
            let dir = tempdir().unwrap();
            let target = dir.path().join("slot/session.json");
            StateStore::atomic_write(&target, b"old-bytes").unwrap();
            let err = StateStore::atomic_write_inner(&target, b"new-bytes", Some(fail))
                .unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "{fail:?}: wrong error: {err}"
            );
            assert_eq!(
                fs::read(&target).unwrap(),
                b"old-bytes",
                "{fail:?}: old file did not survive a failed attempt"
            );
            assert!(
                temp_files_in(target.parent().unwrap()).is_empty(),
                "{fail:?}: failed attempt left a temp file behind"
            );
        }
    }

    #[test]
    fn atomic_write_dir_sync_failure_keeps_new_file_and_reports() {
        // Directory sync runs AFTER the rename: its failure means durability
        // is uncertain, so it must propagate — but the visible target is the
        // new content and cleanup must never delete it.
        let dir = tempdir().unwrap();
        let target = dir.path().join("slot/session.json");
        StateStore::atomic_write(&target, b"old-bytes").unwrap();
        let err = StateStore::atomic_write_inner(
            &target,
            b"new-bytes",
            Some(AtomicFailPoint::SyncDir),
        )
        .unwrap_err();
        assert!(err.to_string().contains("injected directory sync failure"), "{err}");
        assert_eq!(
            fs::read(&target).unwrap(),
            b"new-bytes",
            "cleanup deleted the visibly replaced target"
        );
        assert!(temp_files_in(target.parent().unwrap()).is_empty());
    }

    #[test]
    fn atomic_write_never_touches_a_pre_existing_temp_name() {
        // Plant sentinel files at every temp name this call could plausibly
        // pick (sequence numbers are process-global, so cover a window).
        // Exclusive creation must skip them all: sentinels stay byte-identical
        // and the write still succeeds under a fresh name.
        let dir = tempdir().unwrap();
        let target = dir.path().join("slot/session.json");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let start = STATE_FILE_SEQ.load(std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let mut sentinels = Vec::new();
        for seq in start..start + 256 {
            let p = target
                .parent()
                .unwrap()
                .join(format!("session.json.{pid}.{seq}.tmp"));
            fs::write(&p, b"someone-elses-temp").unwrap();
            sentinels.push(p);
        }
        StateStore::atomic_write(&target, b"mine").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"mine");
        let surviving: Vec<_> = sentinels
            .iter()
            .filter(|p| fs::read(p).is_ok_and(|b| b == b"someone-elses-temp"))
            .collect();
        assert_eq!(
            surviving.len(),
            sentinels.len(),
            "a pre-existing temp file was truncated or removed"
        );
    }

    #[test]
    fn old_snapshot_health_json_still_parses() {
        // A health file written before the component/outcome fields existed
        // must remain readable (additive serde defaults), so an upgraded
        // daemon never treats its own previous proof as corrupt.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(
            dir.path().join("snapshot-health.json"),
            br#"{"updated":1000,"failures":2,"sessions":{"fresh":990}}"#,
        )
        .unwrap();
        let health = store.read_snapshot_health().expect("old health must parse");
        assert_eq!(health.updated, 1000);
        assert_eq!(health.failures, 2);
        assert_eq!(health.sessions.get("fresh"), Some(&990));
        assert!(health.components.is_empty());
        assert_eq!(health.health_write_failures, 0);
        assert!(health.last_pass_failed_sessions.is_empty());
    }

    #[test]
    fn snapshot_health_write_failure_is_reported_not_swallowed() {
        // The store layer must surface an advisory-health write failure as
        // an Err (the manager counts + logs it); a directory squatting on
        // the health path makes the rename fail deterministically.
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("snapshot-health.json")).unwrap();
        let store = StateStore::new(dir.path());
        let health = SnapshotHealth {
            updated: 1,
            ..SnapshotHealth::default()
        };
        assert!(
            store.write_snapshot_health(&health).is_err(),
            "health write over a directory must error"
        );
    }

    #[test]
    fn scrollback_round_trip() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let bytes = b"hello scrollback\x00\x01\x02".to_vec();

        store.write_scrollback("alpha", &bytes).unwrap();
        let read = store.read_scrollback("alpha").unwrap();

        assert_eq!(read, Some(bytes));
    }

    #[test]
    fn scrollback_empty_round_trip() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        store.write_scrollback("alpha", &[]).unwrap();
        let read = store.read_scrollback("alpha").unwrap();

        assert_eq!(read, Some(Vec::new()));
    }

    #[test]
    fn scrollback_missing_returns_none() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        let read = store.read_scrollback("nope").unwrap();

        assert_eq!(read, None);
    }

    #[test]
    fn claude_meta_round_trip() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let meta = ClaudeMeta { session_file: None, agent_kind: None,
            session_id: "sess-123".to_string(),
            cwd: PathBuf::from("/tmp/proj"),
            updated: 1_700_000_001,
        };

        store.write_claude("alpha", &meta).unwrap();
        let read = store.read_claude("alpha").unwrap();

        assert_eq!(read, Some(meta));
    }

    #[test]
    fn claude_meta_missing_returns_none() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        let read = store.read_claude("nope").unwrap();

        assert_eq!(read, None);
    }

    #[test]
    fn config_default_when_missing() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        let cfg = store.load_config().unwrap();

        assert_eq!(cfg, Config::default());
        // Loading a missing config must not write one.
        assert!(!dir.path().join("config.toml").exists());
    }

    #[test]
    fn config_written_before_grok_support_still_loads() {
        // `grok_path` was added after this file format shipped; an existing
        // config.toml has no such key and must still deserialize.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(
            dir.path().join("config.toml"),
            b"claude_path = \"/usr/bin/claude\"\nsnapshot_interval_secs = 10\nscrollback_bytes = 2048\n",
        )
        .unwrap();

        let cfg = store.load_config().unwrap();

        assert_eq!(cfg.claude_path, Some(PathBuf::from("/usr/bin/claude")));
        assert_eq!(cfg.grok_path, None);
    }

    #[test]
    fn agent_kinds_are_the_supervised_ones() {
        assert!(SessionKind::Claude.is_agent());
        assert!(SessionKind::Grok.is_agent());
        assert!(SessionKind::Codex.is_agent());
        assert!(SessionKind::OpenCode.is_agent());
        assert!(SessionKind::Hermes.is_agent());
        assert!(SessionKind::Pi.is_agent());
        assert!(!SessionKind::Shell.is_agent());
    }

    #[test]
    fn grok_kind_serializes_lowercase() {
        // The wire/JSON spelling is what `parse_kind` and the app both use.
        let json = serde_json::to_string(&SessionKind::Grok).unwrap();
        assert_eq!(json, "\"grok\"");
    }

    #[test]
    fn codex_kind_serializes_lowercase() {
        let json = serde_json::to_string(&SessionKind::Codex).unwrap();
        assert_eq!(json, "\"codex\"");
    }

    #[test]
    fn opencode_kind_serializes_lowercase() {
        let json = serde_json::to_string(&SessionKind::OpenCode).unwrap();
        assert_eq!(json, "\"opencode\"");
    }

    #[test]
    fn hermes_kind_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&SessionKind::Hermes).unwrap(), "\"hermes\"");
    }

    #[test]
    fn pi_kind_serializes_lowercase_and_is_an_agent() {
        assert_eq!(serde_json::to_string(&SessionKind::Pi).unwrap(), "\"pi\"");
        assert_eq!(serde_json::from_str::<SessionKind>("\"pi\"").unwrap(), SessionKind::Pi);
        assert!(SessionKind::Pi.is_agent());
        assert_eq!(SessionKind::Pi.as_str(), "pi");
    }

    #[test]
    fn pi_path_defaults_to_none() {
        assert_eq!(Config::default().pi_path, None);
    }

    #[test]
    fn config_written_before_codex_support_still_loads() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(
            dir.path().join("config.toml"),
            b"claude_path = \"/usr/bin/claude\"\ngrok_path = \"/usr/bin/grok\"\nsnapshot_interval_secs = 10\nscrollback_bytes = 2048\n",
        )
        .unwrap();

        let cfg = store.load_config().unwrap();

        assert_eq!(cfg.claude_path, Some(PathBuf::from("/usr/bin/claude")));
        assert_eq!(cfg.grok_path, Some(PathBuf::from("/usr/bin/grok")));
        assert_eq!(cfg.codex_path, None);
        assert_eq!(cfg.opencode_path, None);
        assert_eq!(cfg.hermes_path, None);
        assert_eq!(cfg.pi_path, None);
    }

    #[test]
    fn config_written_before_opencode_support_still_loads() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(
            dir.path().join("config.toml"),
            b"claude_path = \"/usr/bin/claude\"\ngrok_path = \"/usr/bin/grok\"\ncodex_path = \"/usr/bin/codex\"\nsnapshot_interval_secs = 10\nscrollback_bytes = 2048\n",
        )
        .unwrap();

        let cfg = store.load_config().unwrap();

        assert_eq!(cfg.claude_path, Some(PathBuf::from("/usr/bin/claude")));
        assert_eq!(cfg.codex_path, Some(PathBuf::from("/usr/bin/codex")));
        assert_eq!(cfg.opencode_path, None);
    }

    #[test]
    fn config_written_before_memory_guardian_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "claude_path = \"/usr/bin/claude\"\nsnapshot_interval_secs = 10\nscrollback_bytes = 2097152\n",
        )
        .unwrap();

        let cfg = store.load_config().unwrap();
        assert_eq!(cfg.memory, MemoryConfig::default());
    }

    #[test]
    fn config_written_before_pressure_guardian_uses_pressure_defaults() {
        // A config from before host-pressure support has no `[pressure]`
        // section, but must still enable the policy with its safe defaults.
        let cfg: Config = toml::from_str(
            "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n",
        )
        .unwrap();

        assert_eq!(cfg.pressure.cpu_some_percent, 25.0);
        assert_eq!(cfg.pressure.io_full_percent, 20.0);
        assert_eq!(cfg.pressure.memory_full_percent, 2.0);
        assert_eq!(cfg.pressure.sustain_seconds, 120);
        assert_eq!(cfg.pressure.cooldown_seconds, 10);
    }

    #[test]
    fn pressure_config_round_trips_explicit_values() {
        // Persisting an operator's non-default policy must retain each value;
        // otherwise a restart can silently change when automatic parking acts.
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let cfg = Config {
            pressure: PressureConfig {
                cpu_some_percent: 30.5,
                io_full_percent: 12.25,
                memory_full_percent: 4.0,
                sustain_seconds: 240,
                cooldown_seconds: 30,
            },
            ..Config::default()
        };

        store.save_config(&cfg).unwrap();
        assert_eq!(store.load_config().unwrap(), cfg);
    }

    #[test]
    fn pressure_config_normalizes_invalid_thresholds_and_intervals() {
        // Invalid operator input must not create an impossible policy or a
        // zero-duration loop: finite percentages clamp, NaN falls back, and
        // zero intervals fall back to their defaults.
        let cfg: Config = toml::from_str(
            "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n\
             [pressure]\n\
             cpu_some_percent = 150\n\
             io_full_percent = -1\n\
             memory_full_percent = nan\n\
             sustain_seconds = 0\n\
             cooldown_seconds = 0\n",
        )
        .unwrap();

        assert_eq!(cfg.pressure.cpu_some_percent, 100.0);
        assert_eq!(cfg.pressure.io_full_percent, 0.0);
        assert_eq!(cfg.pressure.memory_full_percent, 2.0);
        assert_eq!(cfg.pressure.sustain_seconds, 120);
        assert_eq!(cfg.pressure.cooldown_seconds, 10);
    }

    #[test]
    fn pressure_config_reports_only_explicit_values_that_were_normalized() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(
            dir.path().join("config.toml"),
            "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n\
             [pressure]\n\
             cpu_some_percent = 150\n\
             sustain_seconds = 0\n",
        )
        .unwrap();
        let (normalized, warned) = store.load_config_with_diagnostics().unwrap();
        assert!(warned);
        assert_eq!(normalized.pressure.cpu_some_percent, 100.0);
        assert_eq!(normalized.pressure.sustain_seconds, 120);

        fs::write(
            dir.path().join("config.toml"),
            "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n\
             [pressure]\n\
             cpu_some_percent = 30\n\
             sustain_seconds = 60\n",
        )
        .unwrap();
        assert!(!store.load_config_with_diagnostics().unwrap().1);

        fs::write(
            dir.path().join("config.toml"),
            "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n",
        )
        .unwrap();
        assert!(!store.load_config_with_diagnostics().unwrap().1);
    }

    /// A typo in the new settings must not keep the daemon from starting.
    #[test]
    fn unusable_memory_settings_fall_back_and_are_named() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let write = |memory: &str| {
            let base = "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n[memory]\n";
            fs::write(dir.path().join("config.toml"), format!("{base}{memory}")).unwrap();
        };
        for (line, told) in [
            ("pause_below_pct = 300", "pause_below_pct = 300 can't be used, using 8"),
            ("pause_below_pct = -1", "pause_below_pct = -1 can't be used, using 8"),
            ("pause_below_pct = 90", "pause_below_pct = 90 can't be used, using 8"),
            ("clear_above_pct = 12.5", "clear_above_pct = 12.5 can't be used, using 25"),
            ("pane_max_mb = -5", "pane_max_mb = -5 can't be used, using the default"),
            ("pane_max_mb = 10", "pane_max_mb = 10 can't be used, using the default"),
            ("pane_max_mb = \"8G\"", "pane_max_mb = \"8G\" can't be used, using the default"),
            ("pane_limit = \"yes\"", "pane_limit = \"yes\" can't be used, using true"),
            ("emergency_pause = 1", "emergency_pause = 1 can't be used, using true"),
            ("history = 0", "history = 0 can't be used, using true"),
        ] {
            write(line);
            let config = store.load_config().unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(config.memory.normalized(), MemoryConfig::default(), "{line}");
            assert_eq!(store.unusable_memory_settings(), [format!("[memory] {told}")]);
        }
        // Only the broken one is replaced.
        write("pause_below_pct = 300\npane_max_mb = 4096\nhistory = false\nbudget_mb = 6144\n");
        let memory = store.load_config().unwrap().memory;
        assert_eq!((memory.pause_below_pct, memory.pane_max_mb), (8, Some(4096)));
        assert_eq!((memory.history, memory.budget_mb), (false, Some(6144)));
        assert_eq!(store.unusable_memory_settings().len(), 1);

        write("pause_below_pct = 10\nclear_above_pct = 30\npane_max_mb = 4096\n");
        assert_eq!(store.unusable_memory_settings(), [""; 0]);
        fs::remove_file(dir.path().join("config.toml")).unwrap();
        assert_eq!(store.unusable_memory_settings(), [""; 0]);
    }

    #[test]
    fn memory_config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut cfg = Config::default();
        cfg.memory.enabled = false;
        cfg.memory.budget_mb = Some(6144);
        cfg.memory.session_high_mb = 2048;

        store.save_config(&cfg).unwrap();
        assert_eq!(store.load_config().unwrap(), cfg);
    }

    #[test]
    fn the_unused_soft_limit_is_only_kept_when_someone_chose_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut cfg = Config::default();
        store.save_config(&cfg).unwrap();
        assert!(!store.sets_unused_soft_limit());

        cfg.memory.session_high_mb = 2048;
        store.save_config(&cfg).unwrap();
        assert!(store.sets_unused_soft_limit());
    }

    #[test]
    fn partial_memory_section_uses_defaults() {
        let cfg: Config = toml::from_str(
            "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n[memory]\nenabled = false\n",
        )
        .unwrap();
        assert!(!cfg.memory.enabled);
        assert_eq!(cfg.memory.budget_mb, None);
        assert_eq!(cfg.memory.session_high_mb, 4096);
    }

    #[test]
    fn memory_guard_settings_default_on_and_load_from_old_files() {
        let cfg: MemoryConfig = toml::from_str("budget_mb = 28672\nsession_high_mb = 12288\n").unwrap();
        assert!(cfg.pane_limit && cfg.emergency_pause && cfg.history);
        assert_eq!((cfg.pause_below_pct, cfg.clear_above_pct, cfg.pane_max_mb), (8, 25, None));
        assert_eq!(cfg.normalized(), cfg, "defaults are already safe");
    }

    #[test]
    fn nonsense_guard_settings_become_safe_ones() {
        let bad = MemoryConfig {
            pause_below_pct: 90,
            clear_above_pct: 5,
            pane_max_mb: Some(10),
            ..Default::default()
        };
        let ok = bad.normalized();
        assert_eq!((ok.pause_below_pct, ok.clear_above_pct, ok.pane_max_mb), (8, 25, None));
        let edge = MemoryConfig { pause_below_pct: 20, clear_above_pct: 22, ..Default::default() }.normalized();
        assert_eq!((edge.pause_below_pct, edge.clear_above_pct), (20, 25));
        let high = MemoryConfig { pause_below_pct: 30, clear_above_pct: 31, ..Default::default() }.normalized();
        assert_eq!((high.pause_below_pct, high.clear_above_pct), (30, 35));
    }

    #[test]
    fn session_metadata_without_a_custom_limit_is_unchanged_on_disk() {
        let mut meta = sample_session("s");
        assert!(!serde_json::to_string(&meta).unwrap().contains("memory_limit_mb"));
        meta.memory_limit_mb = Some(3072);
        let back: SessionMeta = serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
        assert_eq!(back.memory_limit_mb, Some(3072));
    }

    #[test]
    fn memory_budget_uses_available_sources() {
        let cfg = MemoryConfig::default();
        assert_eq!(
            cfg.budget_kb(Some(32 * 1024 * 1024), None),
            Some(16 * 1024 * 1024)
        );
        assert_eq!(
            cfg.budget_kb(None, Some(8 * 1024 * 1024)),
            Some(8 * 1024 * 1024)
        );
        assert_eq!(cfg.budget_kb(None, None), None);
    }

    #[test]
    fn config_corrupt_is_err() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        fs::write(dir.path().join("config.toml"), b"not = [valid toml").unwrap();

        let result = store.load_config();

        assert!(result.is_err());
    }

    #[test]
    fn config_save_load_round_trip() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let cfg = Config {
            claude_path: Some(PathBuf::from("/usr/local/bin/claude")),
            grok_path: Some(PathBuf::from("/usr/local/bin/grok")),
            codex_path: Some(PathBuf::from("/usr/local/bin/codex")),
            opencode_path: Some(PathBuf::from("/usr/local/bin/opencode")),
            hermes_path: Some(PathBuf::from("/usr/local/bin/hermes")),
            pi_path: Some(PathBuf::from("/usr/local/bin/pi")),
            muse_path: Some(PathBuf::from("/usr/local/bin/muse")),
            snapshot_interval_secs: 42,
            scrollback_bytes: 4096,
            memory: MemoryConfig::default(),
            pressure: PressureConfig::default(),
        };

        store.save_config(&cfg).unwrap();
        let read = store.load_config().unwrap();

        assert_eq!(read, cfg);
    }

    #[test]
    fn remove_session_deletes_all_three_artifacts() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("alpha")).unwrap();
        store
            .write_claude(
                "alpha",
                &ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "sess-1".to_string(),
                    cwd: PathBuf::from("/tmp"),
                    updated: 1,
                },
            )
            .unwrap();
        store.write_scrollback("alpha", b"data").unwrap();
        let settings = store.claude_settings_path("alpha");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, b"{}").unwrap();

        store.remove_session("alpha").unwrap();

        assert_eq!(store.read_session("alpha").unwrap(), None);
        assert_eq!(store.read_claude("alpha").unwrap(), None);
        assert_eq!(store.read_scrollback("alpha").unwrap(), None);
        // The settings file too — otherwise every killed claude pane leaks one.
        assert!(!settings.exists());
    }

    #[test]
    fn remove_session_keeps_authoritative_metadata_until_artifacts_are_deleted() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("retryable")).unwrap();
        store
            .write_claude(
                "retryable",
                &ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "sess-retry".to_string(),
                    cwd: PathBuf::from("/tmp"),
                    updated: 1,
                },
            )
            .unwrap();
        let blocked = store.scrollback_path("retryable");
        std::fs::create_dir_all(&blocked).unwrap();

        assert!(store.remove_session("retryable").is_err());
        assert_eq!(
            store.read_session("retryable").unwrap().unwrap().slot,
            1,
            "failed cleanup must retain the authoritative retry record"
        );

        std::fs::remove_dir(&blocked).unwrap();
        store.remove_session("retryable").unwrap();
        assert_eq!(store.read_session("retryable").unwrap(), None);
    }

    fn closed(id: &str, name: &str, closed_at: u64) -> ClosedSession {
        ClosedSession {
            id: id.to_string(),
            closed_at,
            name: name.to_string(),
            cwd: PathBuf::from("/tmp/proj"),
            kind: SessionKind::Pi,
            title: Some("notes".to_string()),
            session_id: Some("ses_abc".to_string()),
            session_file: Some(PathBuf::from("/tmp/proj/session.jsonl")),
            agent_kind: Some(SessionKind::Pi),
        }
    }

    #[test]
    fn closed_sessions_keep_kind_cwd_title_and_resume_id_newest_first() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.archive_closed(&closed("a".repeat(32).as_str(), "old", 10)).unwrap();
        let newer = closed("b".repeat(32).as_str(), "new", 20);
        store.archive_closed(&newer).unwrap();

        let listed = store.list_closed().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].name, "new");
        assert_eq!(listed[0].kind, SessionKind::Pi);
        assert_eq!(listed[0].cwd, PathBuf::from("/tmp/proj"));
        assert_eq!(listed[0].title.as_deref(), Some("notes"));
        assert_eq!(listed[0].session_id.as_deref(), Some("ses_abc"));
        assert_eq!(listed[0].agent_kind, Some(SessionKind::Pi));
        assert_eq!(
            listed[0].session_file.as_deref(),
            Some(Path::new("/tmp/proj/session.jsonl"))
        );

        // Same id replaces and moves to the front.
        let mut replaced = newer.clone();
        replaced.title = Some("renamed".to_string());
        replaced.closed_at = 30;
        store.archive_closed(&replaced).unwrap();
        let listed = store.list_closed().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].title.as_deref(), Some("renamed"));
        assert_eq!(listed[0].id, "b".repeat(32));
    }

    #[test]
    fn closed_sessions_cap_drops_the_oldest_and_skips_a_bad_record() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        for n in 0..31 {
            let id = format!("{n:032x}");
            store.archive_closed(&closed(&id, &format!("pane-{n}"), n)).unwrap();
        }
        let listed = store.list_closed().unwrap();
        assert_eq!(listed.len(), 30);
        assert_eq!(listed.last().unwrap().name, "pane-1");
        assert_eq!(listed[0].name, "pane-30");

        let path = dir.path().join("closed-sessions.json");
        let mut raw: Vec<serde_json::Value> = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        raw.push(serde_json::json!({
            "id": "not-hex",
            "closed_at": 99,
            "name": "bad\nname",
            "cwd": "/tmp",
            "kind": "shell"
        }));
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let listed = store.list_closed().unwrap();
        assert!(listed.iter().all(|row| row.id.chars().all(|c| c.is_ascii_hexdigit())));
        assert_eq!(listed.len(), 30);
    }

    #[test]
    fn closed_sessions_reject_controls_and_take_restores() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut bad = closed("c".repeat(32).as_str(), "ok", 1);
        bad.name = "has\nnewline".to_string();
        assert!(store.archive_closed(&bad).is_err());
        assert!(store.list_closed().unwrap().is_empty());

        let mut slash = closed("d".repeat(32).as_str(), "ok/name", 1);
        slash.session_id = Some("id/with/slash".to_string());
        assert!(store.archive_closed(&slash).is_err());

        let good = closed("e".repeat(32).as_str(), "kept", 2);
        store.archive_closed(&good).unwrap();
        let taken = store.take_closed(&good.id).unwrap().unwrap();
        assert_eq!(taken.name, "kept");
        assert!(store.list_closed().unwrap().is_empty());
        store.restore_closed(&taken).unwrap();
        assert_eq!(store.list_closed().unwrap()[0].name, "kept");
        store.forget_closed(&good.id).unwrap();
        assert!(store.list_closed().unwrap().is_empty());
    }

    #[test]
    fn rename_session_moves_every_artifact_and_rewrites_the_embedded_name() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("amber-1-1-0-a")).unwrap();
        store
            .write_claude(
                "amber-1-1-0-a",
                &ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "sess-1".to_string(),
                    cwd: PathBuf::from("/tmp"),
                    updated: 1,
                },
            )
            .unwrap();
        store.write_scrollback("amber-1-1-0-a", b"history").unwrap();
        let settings = dir.path().join("claude/amber-1-1-0-a.settings.json");
        fs::write(&settings, b"{}").unwrap();

        store.rename_session("amber-1-1-0-a", "amber-1-2-0-a").unwrap();

        let moved = store.read_session("amber-1-2-0-a").unwrap().unwrap();
        assert_eq!(moved.name, "amber-1-2-0-a", "embedded name must be rewritten");
        assert_eq!(moved.cwd, PathBuf::from("/tmp/proj"), "other fields preserved");
        assert_eq!(store.read_session("amber-1-1-0-a").unwrap(), None);
        assert_eq!(
            store.read_claude("amber-1-2-0-a").unwrap().unwrap().session_id,
            "sess-1"
        );
        assert_eq!(store.read_claude("amber-1-1-0-a").unwrap(), None);
        assert_eq!(
            store.read_scrollback("amber-1-2-0-a").unwrap(),
            Some(b"history".to_vec())
        );
        assert_eq!(store.read_scrollback("amber-1-1-0-a").unwrap(), None);
        assert!(dir.path().join("claude/amber-1-2-0-a.settings.json").exists());
        assert!(!settings.exists());
    }

    #[cfg(windows)]
    #[test]
    fn rename_commit_removes_source_metadata_through_durable_removal() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let from = "amber-1-1-0-durable";
        let to = "amber-1-2-0-durable";
        store.write_session(&sample_session(from)).unwrap();

        durable_remove_probe::take();
        store.rename_session(from, to).unwrap();

        let from_meta = store.session_path(from);
        let moves = durable_remove_probe::take();
        assert!(
            moves.iter().any(|(source, tombstone)| {
                source == &from_meta
                    && tombstone
                        .extension()
                        .and_then(|extension| extension.to_str())
                        == Some("tombstone")
            }),
            "rename commit did not route source metadata removal through remove_durable"
        );
        assert_eq!(store.read_session(from).unwrap(), None);
        assert_eq!(store.read_session(to).unwrap().unwrap().name, to);
    }

    #[test]
    fn ordinary_list_does_not_consume_an_in_flight_rename_journal() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("from")).unwrap();
        let ready = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        std::thread::scope(|scope| {
            let root = dir.path().to_path_buf();
            let worker_ready = Arc::clone(&ready);
            let worker_release = Arc::clone(&release);
            let worker = scope.spawn(move || {
                StateStore::new(root).rename_session_with_checkpoint("from", "to", |step| {
                    if step == 0 {
                        worker_ready.wait();
                        worker_release.wait();
                    }
                    Ok(())
                })
            });

            ready.wait();
            let names = store
                .list_sessions()
                .unwrap()
                .into_iter()
                .map(|meta| meta.name)
                .collect::<Vec<_>>();
            let journal_survived = store.rename_journal_path().exists();
            release.wait();
            worker.join().unwrap().unwrap();

            assert_eq!(names, vec!["from"]);
            assert!(journal_survived, "ordinary read consumed the live rename journal");
        });
    }

    #[cfg(unix)]
    #[test]
    fn committed_rename_survives_a_journal_unlink_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let from = "amber-1-1-0-unlink";
        let to = "amber-1-2-0-unlink";
        store.write_session(&sample_session(from)).unwrap();
        let original_mode = fs::metadata(dir.path()).unwrap().permissions().mode();

        store
            .rename_session_with_checkpoint(from, to, |step| {
                if step == 8 {
                    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555))?;
                } else if step == 9 {
                    fs::set_permissions(dir.path(), fs::Permissions::from_mode(original_mode))?;
                }
                Ok(())
            })
            .unwrap();

        assert!(store.rename_journal_path().exists());
        assert_eq!(
            store.list_sessions().unwrap().into_iter().map(|m| m.name).collect::<Vec<_>>(),
            vec![to]
        );
        assert!(store.recover_pending_rename().unwrap());
        store.rename_session(to, from).unwrap();
        assert!(store.read_session(from).unwrap().is_some());
    }

    #[test]
    fn failed_losing_artifact_cleanup_keeps_journal_until_safe_retry() {
        const FROM: &str = "amber-1-1-0-cleanup";
        const TO: &str = "amber-1-2-0-cleanup";

        for artifact in 0..3 {
            let dir = tempdir().unwrap();
            let store = StateStore::new(dir.path());
            let mut meta = sample_session(FROM);
            meta.kind = SessionKind::Claude;
            store.write_session(&meta).unwrap();
            store
                .write_claude(
                    FROM,
                    &ClaudeMeta { session_file: None, agent_kind: None,
                        session_id: "conversation-survives".into(),
                        cwd: PathBuf::from("/tmp/proj"),
                        updated: 1,
                    },
                )
                .unwrap();
            fs::create_dir_all(store.claude_dir()).unwrap();
            fs::write(store.claude_settings_path(FROM), b"{}").unwrap();
            store.write_scrollback(FROM, b"history").unwrap();
            let losing = [
                store.claude_path(FROM),
                store.claude_settings_path(FROM),
                store.scrollback_path(FROM),
            ][artifact]
                .clone();

            store
                .rename_session_with_checkpoint(FROM, TO, |step| {
                    if step == 5 {
                        fs::remove_file(&losing)?;
                        fs::create_dir(&losing)?;
                    }
                    Ok(())
                })
                .unwrap();

            assert!(store.rename_journal_path().exists(), "artifact {artifact} lost ownership");
            assert_eq!(
                store.list_sessions().unwrap().into_iter().map(|m| m.name).collect::<Vec<_>>(),
                vec![TO]
            );
            assert!(!store.recover_pending_rename().unwrap());
            assert!(store.rename_journal_path().exists());

            fs::remove_dir(&losing).unwrap();
            assert!(store.recover_pending_rename().unwrap());
            assert!(!store.rename_journal_path().exists());
            store.rename_session(TO, FROM).unwrap();
            assert_eq!(
                store.read_claude(FROM).unwrap().map(|meta| meta.session_id),
                Some("conversation-survives".into())
            );
            assert_eq!(store.read_scrollback(FROM).unwrap(), Some(b"history".to_vec()));
            assert!(store.claude_settings_path(FROM).exists());
        }
    }

    #[test]
    fn every_rename_crash_point_restores_exactly_one_name_with_its_resume_record() {
        const FROM: &str = "amber-1-1-0-crash";
        const TO: &str = "amber-1-2-0-crash";

        // Rename intent, three destination artifact copies, destination
        // metadata commit, source metadata removal, three source-artifact
        // cleanups, then intent cleanup.
        // Interrupt immediately after each mutation, as a process crash would:
        // no in-process rollback gets a chance to run.
        for stop_after in 0..10 {
            let dir = tempdir().unwrap();
            let store = StateStore::new(dir.path());
            let mut meta = sample_session(FROM);
            meta.kind = SessionKind::Claude;
            store.write_session(&meta).unwrap();
            store
                .write_claude(
                    FROM,
                    &ClaudeMeta { session_file: None, agent_kind: None,
                        session_id: "conversation-survives".to_string(),
                        cwd: PathBuf::from("/tmp/proj"),
                        updated: 1,
                    },
                )
                .unwrap();
            fs::create_dir_all(store.claude_dir()).unwrap();
            fs::write(store.claude_settings_path(FROM), b"{}").unwrap();
            store.write_scrollback(FROM, b"history").unwrap();

            let mut step = 0;
            let result = store.rename_session_with_checkpoint(FROM, TO, |_| {
                let should_stop = step == stop_after;
                step += 1;
                if should_stop {
                    anyhow::bail!("injected crash")
                }
                Ok(())
            });
            assert!(result.is_err(), "checkpoint {stop_after} did not interrupt");

            store.recover_pending_rename().unwrap();
            let restored = store.list_sessions().unwrap();
            assert_eq!(
                restored.len(),
                1,
                "checkpoint {stop_after} must restore exactly one session"
            );
            let session = &restored[0];
            assert!(session.name == FROM || session.name == TO);
            assert_eq!(
                store.read_claude(&session.name).unwrap().map(|m| m.session_id),
                Some("conversation-survives".to_string()),
                "checkpoint {stop_after}: {} metadata has no matching resume record",
                session.name
            );
        }
    }

    #[test]
    fn rename_session_never_clobbers_orphaned_destination_metadata() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("from")).unwrap();
        let mut occupied = sample_session("to");
        occupied.updated = 99;
        store.write_session(&occupied).unwrap();

        assert!(store.rename_session("from", "to").is_err());
        assert_eq!(store.read_session("from").unwrap().unwrap().name, "from");
        assert_eq!(store.read_session("to").unwrap().unwrap().updated, 99);
    }

    #[test]
    fn rename_session_tolerates_missing_optional_artifacts() {
        // A plain shell has no claude meta, no settings, and (before its first
        // snapshot) no scrollback — renaming it must still succeed.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("bare")).unwrap();

        store.rename_session("bare", "bare-moved").unwrap();

        assert_eq!(store.read_session("bare").unwrap(), None);
        assert_eq!(store.read_session("bare-moved").unwrap().unwrap().name, "bare-moved");
    }

    #[test]
    fn rename_session_errors_when_the_source_is_missing() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        assert!(store.rename_session("ghost", "somewhere").is_err());
    }

    #[test]
    fn remove_session_missing_is_not_an_error() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());

        let result = store.remove_session("never-existed");

        assert!(result.is_ok());
    }

    fn recovery(detail: &str) -> RecoveryEvent {
        RecoveryEvent {
            at: 10,
            sequence: 0,
            level: "info".into(),
            event: "session.created".into(),
            session: Some("s".into()),
            detail: detail.into(),
            code: None,
        }
    }

    #[test]
    fn recovery_journal_is_missing_safe_bounded_and_clearable() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        assert!(store.list_recovery_events(0).unwrap().is_empty());
        // Seed in one atomic write: 510 fsync-heavy appends would make this
        // cap test dominate the suite without exercising anything extra.
        let seeded: Vec<_> = (0..500).map(|index| {
            let mut event = recovery(&format!("event-{index}"));
            event.sequence = index + 1;
            event
        }).collect();
        StateStore::write_json(&store.recovery_events_path(), &seeded).unwrap();
        for index in 500..510 {
            store.append_recovery_event(recovery(&format!("event-{index}"))).unwrap();
        }
        let events = store.list_recovery_events(500).unwrap();
        assert_eq!(events.len(), 500);
        assert_eq!(events.first().unwrap().detail, "event-10");
        assert!(events.windows(2).all(|pair| pair[0].sequence < pair[1].sequence));
        store.clear_recovery_events().unwrap();
        assert!(store.list_recovery_events(10).unwrap().is_empty());
    }

    #[test]
    fn recovery_journal_bounds_and_normalizes_fields() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let mut event = recovery(&"x".repeat(700));
        event.level = "made-up".into();
        event.event = "e".repeat(100);
        let saved = store.append_recovery_event(event).unwrap();
        assert_eq!(saved.level, "info");
        assert_eq!(saved.detail.chars().count(), RECOVERY_DETAIL_CAP);
        assert_eq!(saved.event.chars().count(), 80);
        assert_eq!(saved.sequence, 1);
    }

    #[test]
    fn malformed_recovery_journal_does_not_break_other_state() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.write_session(&sample_session("healthy")).unwrap();
        fs::write(dir.path().join("recovery-events.json"), b"not-json").unwrap();
        assert!(store.list_recovery_events(10).is_err());
        assert_eq!(store.read_session("healthy").unwrap().unwrap().name, "healthy");
    }
}
