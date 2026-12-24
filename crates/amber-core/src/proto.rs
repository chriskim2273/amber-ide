//! Wire protocol framing (client <-> daemon).
//!
//! Frame on the wire: `[u32 BE body_len][u8 tag][body]`.
//! - tag 0 = Control: body is JSON of [`ControlMsg`].
//! - tag 1 = Data:    body is `[u16 BE name_len][name utf8][raw bytes...]`.
//!
//! Data carries pty bytes verbatim — no escaping (the whole point of dropping
//! tmux control mode). The [`Decoder`] tolerates arbitrary chunk boundaries.

use serde::{Deserialize, Serialize};

use crate::tasks::{TaskSignal, TasksReport};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub name: String,
    pub cwd: String,
    pub kind: String,
    pub alive: bool,
    /// Optional friendly title chosen by the user. This is deliberately
    /// separate from `name`: names encode workspace/tab grouping and are the
    /// daemon's identity, while titles are display metadata that survive a
    /// rename/move unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Git branch of the session's cwd (or a short sha when HEAD is detached),
    /// `None` outside a repository. Display metadata only: it is what tells two
    /// panes in the SAME repository apart on the phone's session list, where
    /// project, kind and slot are identical for both. `#[serde(default)]` keeps
    /// the wire additive — older peers omit it and decode `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Unix seconds of the session's last state-store write (creation, or a
    /// later cwd change) — the honest ordering key for "most recent" (e.g.
    /// `amber attach` with no name). `#[serde(default)]` keeps the wire
    /// backward compatible: peers that omit it (older binaries, the Electron
    /// app, which never constructs `SessionInfo` and ignores unknown fields)
    /// decode as `0`.
    #[serde(default)]
    pub updated: u64,
    /// Claude supervision phase for a `kind == "claude"` session, reported by
    /// its `amber run` supervisor: `"claude"` (running), `"claude-retrying"`
    /// (crashed, in the bounded-retry backoff), `"shell-fallback"` (claude
    /// gave up / the user quit — the pane is now a plain shell). `None` for a
    /// shell session or a claude session that has not reported yet.
    /// `#[serde(default)]` keeps the wire backward compatible: peers that omit
    /// it (older binaries, the Electron app, which never constructs
    /// `SessionInfo`) decode as `None`.
    #[serde(default)]
    pub run_state: Option<String>,
    /// The last Claude Code session id recorded for this session (from the
    /// `SessionStart` hook), if any — lets the app offer a "reload claude"
    /// action that resumes this exact conversation (`claude --resume <id>`).
    /// `#[serde(default)]` keeps the wire back-compatible.
    #[serde(default)]
    pub claude_id: Option<String>,
    /// The session pty's CURRENT winsize, read live from the master. A pty has
    /// ONE winsize shared by every subscriber, so a client that must not
    /// resize it (`amber web`, spec §4 — the phone) needs to know the real
    /// geometry to render at: guessing 80×24 reflows a shell messily and
    /// corrupts an alt-screen TUI, whose absolute cursor positioning lands on
    /// the wrong grid. `0` when the size cannot be read (a dead session).
    /// `#[serde(default)]` keeps the wire back-compatible: peers that omit
    /// them decode as 0.
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    /// The session's STABLE number — what `amber ls` prints and
    /// `amber attach <n>` resolves (see `SessionMeta::slot`). Unlike a
    /// position in the listing it never changes when another session dies.
    /// `#[serde(default)]` keeps the wire back-compatible: peers that omit it
    /// (an older daemon) decode as `0` = unassigned, which never resolves.
    #[serde(default)]
    pub slot: u32,
    /// Manual user protection from automatic suspension (see
    /// `SessionMeta::protected`). `#[serde(default)]` keeps the wire
    /// back-compatible: peers that omit it decode as false.
    #[serde(default)]
    pub protected: bool,
    /// The hard memory limit in force for this pane, 0 when there is none
    /// (no containment here, or limits are off). Additive like `slot`.
    #[serde(default)]
    pub memory_limit_kb: u64,
    /// Whether the user chose a limit for this pane.
    #[serde(default)]
    pub memory_limit_custom: bool,
    /// Set while the pane is paused because the machine is low on memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<PauseInfo>,
}

/// One bounded, printable hit from a daemon-side retained-scrollback search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub name: String,
    /// One-based logical line within the sanitized retained ring.
    pub line: u32,
    pub preview: String,
}

/// One bounded daemon lifecycle/recovery record persisted across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryEvent {
    pub at: u64,
    #[serde(default)]
    pub sequence: u32,
    pub level: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
}

/// A closed pane the user can reopen. The resume id stays on the daemon;
/// `resumable` only says an agent conversation was recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedSessionInfo {
    pub id: String,
    pub closed_at: u64,
    pub name: String,
    pub cwd: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub resumable: bool,
}

/// A job in a pane: the program's name and its memory. Never a command line,
/// which could hold a password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub label: String,
    /// 0 when unknown.
    #[serde(default)]
    pub rss_kb: u64,
    /// Whether this is surely the one. If not, say "likely".
    #[serde(default)]
    pub certain: bool,
}

/// Why a pane is paused, and what can be done about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseInfo {
    /// Unix seconds.
    pub since: u64,
    /// How much the pane grew before it was paused, and over how long.
    #[serde(default)]
    pub grew_kb: u64,
    #[serde(default)]
    pub over_ms: u64,
    /// What it holds now, in RAM and swap.
    #[serde(default)]
    pub current_kb: u64,
    /// What [`PauseAction::StopBiggestJob`] would stop.
    #[serde(default)]
    pub biggest: Option<JobInfo>,
    /// Whether [`PauseAction::Freeze`] is possible.
    #[serde(default)]
    pub can_freeze: bool,
    /// Whether it goes on by itself once there is enough memory again.
    #[serde(default)]
    pub auto_resume: bool,
}

/// What the user wants to happen with a paused pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PauseAction {
    /// Go on, and don't pause it again for a minute.
    Continue,
    /// Kill the job that was shown, then go on.
    StopBiggestJob,
    /// Stop the agent to free its memory, as with [`ControlMsg::Suspend`].
    Freeze,
}

/// What a [`ControlMsg::MemoryGuard`] event reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryGuardKind {
    /// A job was killed. The agent or shell is still running.
    JobKilled,
    /// The agent itself was killed. Its conversation is being resumed.
    AgentKilled,
    /// The agent kept running out of memory, so its pane was frozen.
    AgentParked,
    /// The machine is nearly out of memory, so a pane was paused.
    Paused,
    Resumed,
    /// Memory is nearly gone because of an app outside Amber.
    OutsidePressure,
    /// Panes run without a memory limit here.
    LimitUnavailable,
}

/// Feature string advertised in [`ControlMsg::Capabilities`] when the daemon
/// answers [`ControlMsg::GetCapabilities`]. Clients must ignore feature
/// strings they do not know, and treat a missing reply as a legacy peer.
pub const FEATURE_CAPABILITIES: &str = "capabilities";

/// Feature string for the solicited, read-only detailed memory report
/// ([`ControlMsg::GetMemoryDetails`] / [`ControlMsg::MemoryDetails`]).
pub const FEATURE_MEMORY_DETAILS: &str = "memory-details";

/// Feature string for hard pane limits, kill reports and pausing under memory
/// pressure ([`ControlMsg::SetPaneMemoryLimit`] and its companions).
pub const FEATURE_MEMORY_GUARD: &str = "memory-guard";

/// Feature string for listing the processes of every pane and acting on one of
/// them ([`ControlMsg::GetTasks`] and [`ControlMsg::TaskAction`]).
pub const FEATURE_TASK_MANAGER: &str = "task-manager";

/// Memory counters came from each session leaf's cgroup2 `memory.current` /
/// `memory.stat` (parent-level charges, counted once per session).
pub const MEMORY_SOURCE_CGROUP2: &str = "cgroup2";
/// Memory counters are a process-tree RSS estimate (macOS today, or a Linux
/// daemon without delegated cgroup containment). Unsupported fields are
/// absent, never zero-filled.
pub const MEMORY_SOURCE_PROCESS_TREE_RSS: &str = "process-tree-rss";
/// No usable memory source for this row/report.
pub const MEMORY_SOURCE_UNAVAILABLE: &str = "unavailable";

/// The features this build actually implements. Keep in lockstep with the
/// daemon dispatch and the TS decoder; rollback = drop the entry here while
/// keeping the reader.
pub fn supported_features() -> Vec<String> {
    vec![
        FEATURE_CAPABILITIES.to_string(),
        FEATURE_MEMORY_DETAILS.to_string(),
        FEATURE_MEMORY_GUARD.to_string(),
        FEATURE_TASK_MANAGER.to_string(),
    ]
}

/// One session's detailed memory observation (explicit request only — never
/// part of the periodic sampler). Every counter is optional: an unreadable
/// or unsupported field is ABSENT (`None`), never reported as 0, so a partial
/// sample cannot masquerade as a measured zero. `source` names where the
/// counters came from; `partial` flags any missing expected field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDetail {
    pub name: String,
    /// Stable session slot the cgroup leaf is keyed by (0 = unassigned).
    #[serde(default)]
    pub slot: u32,
    /// Ring incarnation (epoch) of the live session this row was measured
    /// against, as a decimal string (see `epoch_string`). `"0"` = unknown.
    /// A row whose incarnation no longer matches the live session is stale
    /// (the slot was reused) and must be discarded by the collector.
    #[serde(default, with = "epoch_string", skip_serializing_if = "is_zero")]
    pub incarnation: u64,
    pub source: String,
    #[serde(default)]
    pub partial: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anon_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_kib: Option<u64>,
}

/// A solicited detailed-memory snapshot: per-session rows plus totals.
/// Totals are summed from the rows with exactly one charge per session
/// (cgroup parent charge, or the RSS fallback — never both), so the
/// aggregate cannot double-count supervisor/workload or parent/leaf pairs.
/// A total is `None` when no row carried that counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDetailsReport {
    /// Dominant row source: `cgroup2`, `process-tree-rss`, or `unavailable`.
    pub source: String,
    /// Unix epoch milliseconds when this snapshot was collected.
    #[serde(default)]
    pub sampled_at_ms: u64,
    /// True when any expected session/field was missing, capped, or stale.
    #[serde(default)]
    pub partial: bool,
    /// Live sessions in scope when collected (coverage denominator).
    #[serde(default)]
    pub sessions_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anon_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_kib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_kib: Option<u64>,
    #[serde(default)]
    pub sessions: Vec<MemoryDetail>,
}

/// Epochs ride the JSON wire as STRINGS: they are nanos-derived u64s whose
/// magnitude exceeds JavaScript's 2^53 integer precision. `JSON.parse` would
/// silently round one, and a rounded epoch fails its equality check on every
/// re-attach — silently disabling delta replay while everything looks fine.
mod epoch_string {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        value.to_string().serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A client's "I have already been fed up to here" watermark, sent on an
/// Attach that wants delta backlog replay (the app's reconnect / pane remount
/// path). `epoch` identifies the ring lifetime (`Ring::epoch`), `offset` the
/// absolute byte position within it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachResume {
    #[serde(with = "epoch_string")]
    pub epoch: u64,
    pub offset: u64,
}

/// Valid host resource-pressure levels on the control wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourcePressureLevel {
    Normal,
    Critical,
}

/// A Linux PSI source contributing to host resource pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourcePressureCause {
    Cpu,
    Io,
    Memory,
}

/// One quota window a provider reports about itself.
///
/// `percent` is **used**, 0..=100, exactly as the provider states it. The UI
/// derives "remaining"; amber never computes a percentage of its own (a number
/// divided by a guessed plan limit would be this feature wearing a mask — see
/// the 2026-09-01 usage design's "No derived percentages" rule).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gauge {
    /// The provider's own window identity: "session" (5h) | "weekly" | other.
    pub kind: String,
    /// Short human label: "5h window", "weekly".
    pub label: String,
    pub percent: f64,
    /// Unix seconds this window resets. `None` when the provider omits it.
    #[serde(default)]
    pub resets_at: Option<i64>,
    /// `resets_at` is in the past: the window has rolled since this sample was
    /// written, so `percent` describes a window that no longer exists. The UI
    /// must render this as "rolled", never as a number.
    #[serde(default)]
    pub stale: bool,
}

/// One provider's quota snapshot. `state` is `"ok" | "unavailable" |
/// "needs-auth" | "error"`; anything but `"ok"` renders as words, not numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub provider: String,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub gauges: Vec<Gauge>,
    /// Unix seconds of this sample.
    #[serde(default)]
    pub updated: u64,
    pub state: String,
    #[serde(default)]
    pub detail: Option<String>,
}

/// How a GUI-authored prompt should enter an already-running Pi agent loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PiDelivery {
    Now,
    Steer,
    FollowUp,
}

/// Closed action set for the optional Pi subagent bridge. These names map to
/// the public pi-subagents RPC methods; they are deliberately not a generic
/// extension method selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PiSubagentAction {
    Stop,
    Steer,
    Interrupt,
    Resume,
}

/// Commands the optional Pi semantic pane can send to the public extension
/// bridge inside the existing interactive Pi process. Kept closed and small:
/// browser input must never become an arbitrary extension method invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PiCommand {
    Snapshot,
    Prompt { message: String, delivery: PiDelivery },
    /// Correlated prompt submission. Attachment ids refer only to completed
    /// artifacts owned by the current Pi session; the extension resolves them
    /// before calling Pi's public `sendUserMessage` API.
    PromptWithAttachments {
        #[serde(rename = "requestId")]
        request_id: String,
        message: String,
        delivery: PiDelivery,
        attachments: Vec<String>,
    },
    /// Start one bounded upload. The extension allocates the opaque id; the
    /// client must use the id returned in the command receipt for later chunks.
    UploadBegin {
        #[serde(rename = "requestId")]
        request_id: String,
        filename: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
        size: u64,
    },
    UploadChunk {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "attachmentId")]
        attachment_id: String,
        offset: u64,
        data: String,
    },
    UploadFinish {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "attachmentId")]
        attachment_id: String,
    },
    UploadCancel {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "attachmentId")]
        attachment_id: String,
    },
    /// Request a bounded, read-only current-session fleet snapshot.
    SubagentStatus {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    /// Request a bounded transcript projection for one package-owned run.
    SubagentTranscript {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "runId")]
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<u32>,
    },
    /// Request one of the explicitly supported package-owned controls.
    SubagentControl {
        #[serde(rename = "requestId")]
        request_id: String,
        action: PiSubagentAction,
        #[serde(rename = "runId")]
        run_id: String,
        #[serde(rename = "childId", default, skip_serializing_if = "Option::is_none")]
        child_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Abort,
    SetThinkingLevel { level: String },
}

/// Bounds shared by the daemon, authenticated web adapter, and the generated
/// Pi extension. Keep these in the core protocol so a new ingress cannot
/// accidentally accept a larger command than the existing one.
pub const PI_PROMPT_MAX_BYTES: usize = 64 * 1024;
pub const PI_REQUEST_ID_MAX_BYTES: usize = 128;
pub const PI_SUBAGENT_ID_MAX_BYTES: usize = 256;
pub const PI_SUBAGENT_INDEX_MAX: u32 = 500;
pub const PI_ATTACHMENT_ID_MAX_BYTES: usize = 128;
pub const PI_FILENAME_MAX_CHARS: usize = 255;
pub const PI_MIME_TYPE_MAX_BYTES: usize = 128;
pub const PI_ATTACHMENT_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const PI_ATTACHMENTS_PER_PROMPT: usize = 8;
pub const PI_PROMPT_ATTACHMENTS_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const PI_PENDING_UPLOADS_MAX: usize = 4;
pub const PI_ARTIFACTS_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const PI_UPLOAD_CHUNK_MAX_BYTES: usize = 48 * 1024;
pub const PI_UPLOAD_CHUNK_MAX_ENCODED_BYTES: usize = PI_UPLOAD_CHUNK_MAX_BYTES.div_ceil(3) * 4;

fn validate_pi_identifier(value: &str, max: usize, label: &str) -> anyhow::Result<()> {
    if value.is_empty() {
        anyhow::bail!("Pi {label} must not be empty");
    }
    if value.len() > max {
        anyhow::bail!("Pi {label} exceeds the {max}-byte limit");
    }
    if value.chars().any(char::is_control) {
        anyhow::bail!("Pi {label} contains a control character");
    }
    Ok(())
}

fn validate_pi_subagent_id(value: &str, label: &str) -> anyhow::Result<()> {
    validate_pi_identifier(value, PI_SUBAGENT_ID_MAX_BYTES, label)?;
    if value.chars().any(|character| character == '/' || character == '\\' || character.is_whitespace()) {
        anyhow::bail!("Pi {label} contains a path separator or whitespace");
    }
    Ok(())
}

fn validate_pi_subagent_index(index: Option<u32>) -> anyhow::Result<()> {
    if let Some(index) = index {
        if index > PI_SUBAGENT_INDEX_MAX {
            anyhow::bail!("Pi subagent index exceeds the {PI_SUBAGENT_INDEX_MAX}-child limit");
        }
    }
    Ok(())
}

fn validate_pi_attachment_id(value: &str) -> anyhow::Result<()> {
    validate_pi_identifier(value, PI_ATTACHMENT_ID_MAX_BYTES, "attachment id")?;
    if !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        anyhow::bail!("Pi attachment id contains an invalid character");
    }
    Ok(())
}

fn validate_pi_filename(value: &str) -> anyhow::Result<()> {
    if value.is_empty() {
        anyhow::bail!("Pi attachment filename must not be empty");
    }
    if value.chars().count() > PI_FILENAME_MAX_CHARS {
        anyhow::bail!("Pi attachment filename exceeds the 255-character limit");
    }
    if value.chars().any(|c| c.is_control() || c == '/' || c == '\\') {
        anyhow::bail!("Pi attachment filename contains a control or path-separator character");
    }
    Ok(())
}

fn validate_pi_mime_type(value: &str) -> anyhow::Result<()> {
    validate_pi_identifier(value, PI_MIME_TYPE_MAX_BYTES, "attachment MIME type")
}

/// Validate every Pi bridge command before it reaches either the daemon's
/// registered extension or the browser adapter. Attachment sizes whose values
/// live in the extension's metadata are checked again when a prompt resolves
/// the ids; this boundary enforces all limits knowable from the command alone.
pub fn validate_pi_command(command: &PiCommand) -> anyhow::Result<()> {
    match command {
        PiCommand::Snapshot | PiCommand::Abort => {}
        PiCommand::Prompt { message, .. } => {
            if message.trim().is_empty() {
                anyhow::bail!("Pi prompt must not be empty");
            }
            if message.len() > PI_PROMPT_MAX_BYTES {
                anyhow::bail!("Pi prompt exceeds the 64 KiB limit");
            }
        }
        PiCommand::PromptWithAttachments { request_id, message, attachments, .. } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
            if message.trim().is_empty() && attachments.is_empty() {
                anyhow::bail!("Pi prompt must contain text or an attachment");
            }
            if message.len() > PI_PROMPT_MAX_BYTES {
                anyhow::bail!("Pi prompt exceeds the 64 KiB limit");
            }
            if attachments.len() > PI_ATTACHMENTS_PER_PROMPT {
                anyhow::bail!("Pi prompt exceeds the 8-attachment limit");
            }
            let mut seen = std::collections::HashSet::with_capacity(attachments.len());
            for attachment in attachments {
                validate_pi_attachment_id(attachment)?;
                if !seen.insert(attachment) {
                    anyhow::bail!("Pi prompt contains a duplicate attachment id");
                }
            }
        }
        PiCommand::UploadBegin { request_id, filename, mime_type, size } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
            validate_pi_filename(filename)?;
            validate_pi_mime_type(mime_type)?;
            if *size > PI_ATTACHMENT_MAX_BYTES {
                anyhow::bail!("Pi attachment exceeds the 16 MiB limit");
            }
        }
        PiCommand::UploadChunk { request_id, attachment_id, offset, data } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
            validate_pi_attachment_id(attachment_id)?;
            if *offset > PI_ATTACHMENT_MAX_BYTES {
                anyhow::bail!("Pi attachment offset exceeds the 16 MiB limit");
            }
            decode_pi_upload_chunk(data)?;
        }
        PiCommand::UploadFinish { request_id, attachment_id }
        | PiCommand::UploadCancel { request_id, attachment_id } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
            validate_pi_attachment_id(attachment_id)?;
        }
        PiCommand::SubagentStatus { request_id } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
        }
        PiCommand::SubagentTranscript { request_id, run_id, index } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
            validate_pi_subagent_id(run_id, "subagent run id")?;
            validate_pi_subagent_index(*index)?;
        }
        PiCommand::SubagentControl { request_id, action, run_id, child_id, index, message } => {
            validate_pi_identifier(request_id, PI_REQUEST_ID_MAX_BYTES, "request id")?;
            validate_pi_subagent_id(run_id, "subagent run id")?;
            if child_id.is_some() || index.is_some() {
                anyhow::bail!("Pi subagent child targets are not supported");
            }
            match action {
                PiSubagentAction::Steer | PiSubagentAction::Resume => {
                    let Some(message) = message else {
                        anyhow::bail!("Pi subagent {action:?} requires a message");
                    };
                    if message.trim().is_empty() {
                        anyhow::bail!("Pi subagent {action:?} message must not be empty");
                    }
                    if message.len() > PI_PROMPT_MAX_BYTES {
                        anyhow::bail!("Pi subagent message exceeds the 64 KiB limit");
                    }
                }
                PiSubagentAction::Stop | PiSubagentAction::Interrupt => {
                    if message.is_some() {
                        anyhow::bail!("Pi subagent {action:?} does not accept a message");
                    }
                }
            }
        }
        PiCommand::SetThinkingLevel { level } => {
            if !matches!(level.as_str(), "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max") {
                anyhow::bail!("unsupported Pi thinking level: {level}");
            }
        }
    }
    Ok(())
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decode a standard padded base64 upload chunk, rejecting every noncanonical
/// spelling before allocating the decoded buffer. This is deliberately local
/// rather than a general-purpose base64 utility: the browser ingress needs
/// exactly one bounded encoding and no permissive decoder variants.
pub fn decode_pi_upload_chunk(data: &str) -> anyhow::Result<Vec<u8>> {
    if data.is_empty() || data.len() > PI_UPLOAD_CHUNK_MAX_ENCODED_BYTES || !data.len().is_multiple_of(4) {
        anyhow::bail!("Pi upload chunk is not canonical base64");
    }
    let bytes = data.as_bytes();
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 || bytes[..bytes.len() - padding].contains(&b'=') {
        anyhow::bail!("Pi upload chunk is not canonical base64");
    }
    let decoded_len = bytes.len() / 4 * 3 - padding;
    if decoded_len == 0 || decoded_len > PI_UPLOAD_CHUNK_MAX_BYTES {
        anyhow::bail!("Pi upload chunk exceeds the 48 KiB limit");
    }
    let mut output = Vec::with_capacity(decoded_len);
    let (groups, _) = bytes.as_chunks::<4>();
    for group in groups {
        let a = base64_value(group[0]).ok_or_else(|| anyhow::anyhow!("Pi upload chunk is not canonical base64"))? as u32;
        let b = base64_value(group[1]).ok_or_else(|| anyhow::anyhow!("Pi upload chunk is not canonical base64"))? as u32;
        let c = if group[2] == b'=' { 0 } else { base64_value(group[2]).ok_or_else(|| anyhow::anyhow!("Pi upload chunk is not canonical base64"))? as u32 };
        let d = if group[3] == b'=' { 0 } else { base64_value(group[3]).ok_or_else(|| anyhow::anyhow!("Pi upload chunk is not canonical base64"))? as u32 };
        if group[2] == b'=' && group[3] != b'=' || group[2] == b'=' && (b & 0x0f) != 0 || group[3] == b'=' && (c & 0x03) != 0 {
            anyhow::bail!("Pi upload chunk is not canonical base64");
        }
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        output.push((n >> 16) as u8);
        if group[2] != b'=' { output.push((n >> 8) as u8); }
        if group[3] != b'=' { output.push(n as u8); }
    }
    if output.len() != decoded_len { anyhow::bail!("Pi upload chunk is not canonical base64"); }
    Ok(output)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello,
    ListSessions,
    Create {
        name: String,
        cwd: String,
        kind: String,
        /// Optional friendly display title. `#[serde(default)]` preserves the
        /// wire contract for older clients that only send name/cwd/kind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// `raw_client: true` marks a plain-terminal client (`amber attach`),
    /// which cannot safely replay historical alt-screen bytes (spec §5).
    /// `#[serde(default)]` keeps the wire backward compatible: clients that
    /// omit the field (the Electron app, older binaries) keep getting the
    /// full backlog.
    Attach {
        name: String,
        #[serde(default)]
        raw_client: bool,
        /// A small mosaic tile, not a full view. Agent sessions get NO backlog
        /// plus a bounded repaint nudge; shell sessions get a bounded tail of
        /// the ring only (`Ring::tail`). `#[serde(default)]` keeps the wire
        /// backward compatible: a client that omits it (older binaries, the
        /// Electron app, which never sets it) decodes as `false` = today's
        /// full-backlog attach.
        #[serde(default)]
        preview: bool,
        /// Delta-replay watermark (the Electron app's re-attach). **Presence
        /// is the opt-in**: a client that sends `resume` understands the
        /// [`ControlMsg::AttachBacklog`] reply; a client that omits it (`amber
        /// attach`, `amber web`, older apps — whose strict decoders reject
        /// unknown variants) keeps today's legacy full-backlog `Data` replay
        /// and must never receive the new variant. `skip_serializing_if`
        /// keeps this build's own first-attach bytes identical to the legacy
        /// form, and `#[serde(default)]` accepts its absence from anyone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<AttachResume>,
    },
    Detach { name: String },
    /// Client -> daemon: mark a live terminal session as recently used. This
    /// hint refreshes automatic-parking protection and resumes only a
    /// memory-parked session; it never overrides a manual suspend.
    Focus { name: String },
    Resize { name: String, cols: u16, rows: u16 },
    Kill { name: String },
    Rename { from: String, to: String },
    /// Client -> daemon: set or clear a session's friendly display title.
    /// This never changes the daemon identity/name (and therefore never moves
    /// a pane between workspaces or tabs).
    SetTitle { name: String, title: Option<String> },
    /// Daemon -> client: a requested title was persisted successfully. The
    /// explicit ack lets clients distinguish a supported daemon from an older
    /// one that silently skips the additive `SetTitle` request.
    TitleSet { name: String, title: Option<String> },
    /// Client -> daemon: a `claude` session's `amber run` supervisor reports
    /// its current supervision phase (`state`: one of `"claude"`,
    /// `"claude-retrying"`, `"shell-fallback"`). The daemon stores it on the
    /// session and broadcasts the change to watchers. Versioned reports are
    /// acknowledged with `RunStateAck` and retried in order; legacy sequence
    /// zero remains accepted during mixed-version upgrades.
    ReportRunState {
        name: String,
        state: String,
        /// Monotonic per-supervisor sequence. Zero denotes a legacy
        /// fire-and-forget reporter; nonzero reports are acknowledged and
        /// stale/duplicate sequences cannot overwrite newer truth.
        #[serde(default, skip_serializing_if = "is_zero")]
        seq: u64,
    },
    /// A Pi SessionStart/session_shutdown hook report. Unlike the historical
    /// `amber hook` path, this is validated by the daemon against the live pty
    /// process tree before the shared recording is changed. The hook process
    /// supplies its parent Pi pid and start identity; both are claims until
    /// the daemon matches them to the nearest Pi descendant of this session.
    PiHook {
        name: String,
        event: String,
        session_id: String,
        #[serde(default)]
        session_file: Option<String>,
        cwd: String,
        pid: u32,
        #[serde(default)]
        pid_start_time: u64,
    },
    /// Daemon reply to a validated [`ControlMsg::PiHook`].
    PiHookAck { name: String },
    /// Client -> daemon: an agent `SessionStart` hook (`amber hook`) just
    /// recorded a conversation for this session; capture the session NOW
    /// (re-detect its primary agent + persist) instead of waiting for the
    /// periodic snapshot, so a reboot seconds later still restores the agent
    /// the user actually started. Replied with `SnapshotOk`/`Error` on the
    /// hook's own connection — never broadcast to app clients.
    AgentHook { name: String },
    /// Supervisor-only registration for the daemon's private control link.
    SupervisorHello { name: String },
    /// Daemon -> registered supervisor only; ignored if a client sends it.
    SupervisorCommand { name: String, command: String },
    /// Client -> daemon: park a claude session's child to free its RAM (Slice 3,
    /// freeze grace). The daemon signals the session's `amber run` supervisor
    /// (SIGUSR1) to kill claude and idle; the session record + pty + attachments
    /// stay alive. Non-claude / unknown sessions reply `Error`.
    Suspend { name: String },
    /// Client -> daemon: un-park a suspended claude session — the daemon signals
    /// the supervisor (SIGUSR2) to relaunch `claude --resume`. Non-claude /
    /// unknown sessions reply `Error`.
    Resume { name: String },
    /// Client -> daemon: mark a session protected (or clear it) so the
    /// automatic memory/host-pressure guardians never park it. A manual
    /// `Suspend` still applies; protection only blocks the automatic path.
    /// Unknown sessions reply `Error`.
    SetProtected { name: String, protected: bool },
    /// Client -> daemon: set one pane's hard memory limit in MiB, or go back
    /// to the default (`None`). Takes effect at once, is stored with the
    /// session, and is published through `SessionsChanged`. Replies `Error`
    /// when the value is refused.
    SetPaneMemoryLimit {
        name: String,
        #[serde(default)]
        mb: Option<u64>,
    },
    /// Client -> daemon: act on a pane that is paused for lack of memory
    /// ([`SessionInfo::paused`]). The change is published through
    /// `SessionsChanged`. `since` is the [`PauseInfo::since`] the user was
    /// shown, so that a late answer can't act on a later pause. Replies `Error`
    /// when it can't be done.
    ResolvePause { name: String, action: PauseAction, since: u64 },
    /// Ask the daemon to flush a snapshot to the state store now.
    Snapshot,
    /// Daemon reply: the snapshot completed successfully.
    SnapshotOk,
    /// Client -> daemon: request a one-shot copy of a session's scrollback ring
    /// (the same bytes an Attach backlog would replay), for the workspace
    /// save/load feature. Reply is a single `Backlog`; an unknown session
    /// replies `Error`. The reply is written off the connection read thread
    /// (forwarder path) — a multi-MiB `data` must never block control frames
    /// multiplexed on the same socket (backlog head-of-line lesson).
    DumpBacklog { name: String },
    /// Search the current retained rings. Scanning and the reply write run off
    /// the connection read thread; `names=[]` means all listed sessions.
    SearchScrollback {
        request_id: u32,
        query: String,
        #[serde(default)]
        names: Vec<String>,
        #[serde(default)]
        limit: u16,
    },
    /// Bounded printable search results. Daemon -> client only.
    SearchResults {
        request_id: u32,
        query: String,
        results: Vec<SearchResult>,
    },
    ListRecoveryEvents { #[serde(default)] limit: u16 },
    ClearRecoveryEvents,
    RecoveryEvents { events: Vec<RecoveryEvent> },
    RecoveryEventsCleared,
    /// Client -> daemon: list panes closed on this machine. Reply is
    /// `ClosedSessions` on the requesting connection only — never a watcher
    /// broadcast, so an older strict client is not forced to decode it.
    ListClosed,
    ClosedSessions { sessions: Vec<ClosedSessionInfo> },
    /// Reopen one archived pane as a new session `name`. The daemon replies
    /// `Created`, then `TitleSet` when a title was stored, then
    /// `ClosedSessions` with the row consumed.
    ReopenClosed { id: String, name: String },
    ForgetClosed { id: String },
    /// Daemon -> client: the requested session's full scrollback bytes.
    ///
    /// **Superseded by [`Frame::Backlog`] (wire tag 2) and no longer emitted.**
    /// As a control message the bytes were serde-JSON, i.e. a numeric array —
    /// a 2 MiB scrollback became ~8 MB of decimal text, built here and parsed
    /// into a 2-million-element array on the client, per pane, per workspace
    /// save. Retained as a DECODE path only, so a new client still understands
    /// an older daemon.
    Backlog { name: String, data: Vec<u8> },
    /// Client -> daemon: opt this connection in to pushed session-change events.
    WatchSessions,
    /// Client -> daemon: explicitly opt this connection in to memory-pressure
    /// controls. Kept separate from `WatchSessions` because older Electron and
    /// amber-web clients used strict control decoders; sending a newly-added
    /// pressure variant to those clients would make them reconnect forever.
    /// `version` lets a future pressure payload evolve without guessing client
    /// support. Version 1 is the current `MemoryPressure` shape.
    WatchMemoryPressure { version: u16 },
    /// Client -> daemon: explicitly opt this connection into Pi semantic
    /// events. Separate from WatchSessions so older strict clients are never
    /// sent variants they cannot decode.
    WatchPiEvents { version: u16 },
    /// Client -> daemon: opt this connection in to [`ControlMsg::MemoryGuard`]
    /// events. Separate from WatchSessions for the same reason.
    WatchMemoryGuard { version: u16 },
    /// Pi extension -> daemon: register the semantic sideband for one live Pi
    /// pane. Accepted only on the extension's private local connection.
    PiBridgeHello { name: String },
    /// GUI client -> daemon, then daemon -> registered Pi extension.
    PiBridgeCommand { name: String, command: PiCommand },
    /// Pi extension -> daemon -> Pi-capable clients. The daemon validates only
    /// the bounded envelope; the versioned payload remains forward-compatible
    /// with Pi's public extension event shapes.
    PiEvent { name: String, seq: u64, event: serde_json::Value },
    /// Daemon -> Pi-capable clients: whether the live extension sideband exists.
    PiBridgeStatus { name: String, available: bool },
    /// Client -> daemon: request the full session set with metadata.
    ListSessionsDetailed,
    /// Daemon -> client: the full session set (reply to ListSessionsDetailed
    /// and sent once after WatchSessions).
    Sessions { sessions: Vec<SessionInfo> },
    /// Daemon -> watchers: an incremental session-set delta.
    SessionsChanged { added: Vec<SessionInfo>, removed: Vec<String> },
    /// Daemon -> watchers: a session produced output. Rate-limited to at most
    /// one per session per 500 ms so a chatty pty can't flood watchers; the app
    /// uses it to light a background-activity dot on inactive tabs. Carries only
    /// the name — no bytes (raw output rides `Data` frames on the pane socket).
    Activity { name: String },
    /// Daemon -> watchers: a session's child-process-tree memory (KiB RSS),
    /// emitted periodically by the memory monitor (Slice 1). `growing` flags a
    /// sustained upward trend (leak signature) so the app can badge it without
    /// re-deriving. Rides the same bounded watcher broadcast as `Activity`.
    /// Additive `#[serde(default)]` fields keep the wire back-compatible.
    MemoryStat {
        name: String,
        #[serde(default)]
        rss_kb: u64,
        #[serde(default)]
        growing: bool,
    },
    /// Daemon -> guard watchers: something was killed, paused or resumed to
    /// protect the machine.
    MemoryGuard {
        kind: MemoryGuardKind,
        /// The pane. `None` for events about the whole machine.
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        job: Option<JobInfo>,
        /// The limit the pane reached. 0 when its limit was not the cause.
        #[serde(default)]
        limit_kb: u64,
        /// A higher limit worth offering, 0 for none.
        #[serde(default)]
        suggested_limit_kb: u64,
        /// Unix seconds.
        #[serde(default)]
        at: u64,
    },
    /// Daemon -> watchers: aggregate memory pressure. Numeric/boolean fields
    /// are additive for older clients; `level` stays required so a malformed
    /// sender cannot silently invent a pressure state.
    MemoryPressure {
        level: String,
        #[serde(default)]
        current_kb: u64,
        #[serde(default)]
        budget_kb: u64,
        #[serde(default)]
        blocked: bool,
    },
    /// Daemon -> version-2 pressure watchers: host PSI pressure. Strict enum
    /// fields reject unknown values at decode time while preserving the
    /// approved lowercase JSON strings for clients.
    ResourcePressure {
        level: ResourcePressureLevel,
        causes: Vec<ResourcePressureCause>,
        #[serde(default)]
        blocked: bool,
    },
    /// Daemon -> supervisor: an ordered run-state report was accepted (or was
    /// already superseded by a report with a higher sequence).
    RunStateAck { name: String, seq: u64 },
    /// Daemon -> client: reply to an Attach that carried a `resume` watermark.
    /// Announces the replay that follows as ONE `Data` frame: `full` means the
    /// whole scrollback (the terminal must be reset first — stale epoch or an
    /// evicted offset), `false` means only the missing tail (append). `epoch`
    /// is the ring's current identity and `end_offset` the client's next
    /// watermark once that frame is consumed.
    ///
    /// Sent ONLY to clients whose Attach carried `resume` — they declared they
    /// understand this variant; legacy clients keep the untagged legacy replay.
    AttachBacklog {
        name: String,
        #[serde(with = "epoch_string")]
        epoch: u64,
        end_offset: u64,
        full: bool,
    },
    /// Client -> daemon: change amber's aggregate memory budget to `mb` MiB
    /// (0 = auto: half of physical RAM, still capped by the OS cgroup limit).
    /// The daemon persists it to config, re-derives the effective budget
    /// against the LIVE service cap, re-applies every session leaf's
    /// `memory.high`, and switches the running guardian over — no restart.
    /// Replies `BudgetApplied`, or `Error` on a rejected value.
    SetMemoryBudget { mb: u64 },
    /// Client -> daemon: report the current budget state. Replies
    /// `BudgetApplied`.
    GetMemoryBudget,
    /// Daemon -> client: the memory-budget truth. `mb` is the CONFIGURED
    /// budget in MiB (0 = auto). `effective_budget_kb` is what the guardian
    /// uses right now (0 = no usable aggregate: automatic parking disabled).
    /// `cgroup_limit_kb` is the live lowest finite ancestor cap (0 = none).
    /// `session_high_kb` is the default hard limit per pane, 0 when off.
    BudgetApplied {
        mb: u64,
        #[serde(default)]
        effective_budget_kb: u64,
        #[serde(default)]
        cgroup_limit_kb: u64,
        #[serde(default)]
        session_high_kb: u64,
    },
    /// Client -> daemon: ask which opt-in extensions this peer supports.
    /// Solicited only; the daemon replies [`ControlMsg::Capabilities`] on
    /// this connection. A legacy daemon silently skips the unknown variant,
    /// so a missing reply means "legacy behavior" — never block attachment
    /// on discovery, and never retry a user mutation because of it.
    GetCapabilities,
    /// Daemon -> client: the features this peer actually implements. Unknown
    /// feature strings are ignored by readers (forward compatibility).
    Capabilities { features: Vec<String> },
    /// Client -> daemon: request the detailed per-session memory report.
    /// Read-only, explicit, and capability-gated by callers; the daemon may
    /// also answer it directly (older daemons skip it). Replies
    /// [`ControlMsg::MemoryDetails`] on this connection only — never
    /// broadcast to watchers that did not ask.
    GetMemoryDetails,
    /// Daemon -> client: the detailed memory snapshot (see
    /// [`MemoryDetailsReport`]).
    MemoryDetails { report: MemoryDetailsReport },
    /// Client -> daemon: list all panes, with the processes of the panes in
    /// `open`. Answered with [`ControlMsg::Tasks`] on this connection only.
    /// `request_id` comes back unchanged: one connection can serve several
    /// browsers. An overloaded daemon may not answer, so clients ask again.
    GetTasks {
        request_id: u64,
        #[serde(default)]
        open: Vec<String>,
        #[serde(default)]
        history: bool,
    },
    Tasks { request_id: u64, report: TasksReport },
    /// Client -> daemon: act on one process of one pane. `pid` and
    /// `start_time` come from the list, so that a process that took over the
    /// number is never reached.
    TaskAction {
        request_id: u64,
        pane: String,
        pid: u32,
        start_time: u64,
        /// Also everything it started.
        #[serde(default)]
        whole_tree: bool,
        action: TaskSignal,
    },
    /// Daemon -> client: how many processes the action reached. `error` is for
    /// the user: why nothing was done or, if something was, what is left to do.
    TaskActionDone {
        request_id: u64,
        #[serde(default)]
        reached: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Client -> daemon: report each agent provider's plan-quota snapshot.
    /// Answered from the daemon's 60 s poller cache — NEVER a live fetch on the
    /// connection read thread, behind which every multiplexed control frame
    /// would queue (the backlog head-of-line lesson).
    GetUsage,
    /// Queue a coalesced background quota refresh; replies with the current
    /// cache immediately. Never fetches on the connection thread.
    RefreshUsage,
    /// Daemon -> client: the cached quota snapshot, one entry per provider.
    /// Never broadcast to watchers — a once-a-minute payload has no business on
    /// the bounded lifecycle queue; this is a poll reply only.
    Usage { providers: Vec<ProviderUsage> },
    SessionList { names: Vec<String> },
    Created { name: String },
    Killed { name: String },
    Exit { name: String, code: i32 },
    Error { msg: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Control(ControlMsg),
    Data { session: String, bytes: Vec<u8> },
    /// Daemon -> client: a one-shot scrollback dump (reply to `DumpBacklog`).
    ///
    /// Same body layout as [`Frame::Data`], and for the same reason: raw bytes
    /// belong on the wire verbatim. It used to ride `ControlMsg::Backlog`,
    /// whose serde-JSON turned a 2 MiB ring into ~8 MB of decimal text on the
    /// daemon and a 2-million-element JS array on the client.
    ///
    /// A separate tag rather than reusing `Data` because `Data` is pty output
    /// bound for a pane's terminal; a dump is a reply to a request and must not
    /// be written into the pane.
    Backlog { session: String, bytes: Vec<u8> },
}

/// Outcome of a lenient decode ([`Decoder::next_decoded`]). Distinguishes a
/// usable frame from a well-framed control body that failed serde decode — a
/// newer peer sending a control message this build doesn't know. Because
/// framing is length-prefixed, an undecodable body has already been consumed
/// and the stream stays in sync, so the daemon can log-and-skip it instead of
/// dropping the whole (multiplexed) connection over one unknown message.
#[derive(Debug)]
pub enum Decoded {
    Frame(Frame),
    UndecodableControl(anyhow::Error),
}

const TAG_CONTROL: u8 = 0;
const TAG_DATA: u8 = 1;
const TAG_BACKLOG: u8 = 2;

fn is_zero(value: &u64) -> bool {
    *value == 0
}

// Keep this exhaustive with `ControlMsg`: an omitted known variant would make
// a malformed instance look like a safely-skippable future message.
fn known_control_variant(name: &str) -> bool {
    matches!(
        name,
        "Hello"
            | "ListSessions"
            | "Create"
            | "Attach"
            | "Detach"
            | "Focus"
            | "Resize"
            | "Kill"
            | "Rename"
            | "SetTitle"
            | "TitleSet"
            | "ReportRunState"
            | "Suspend"
            | "Resume"
            | "SetProtected"
            | "SetPaneMemoryLimit"
            | "ResolvePause"
            | "Snapshot"
            | "SnapshotOk"
            | "AgentHook"
            | "DumpBacklog"
            | "SearchScrollback"
            | "SearchResults"
            | "ListRecoveryEvents"
            | "ClearRecoveryEvents"
            | "RecoveryEvents"
            | "RecoveryEventsCleared"
            | "Backlog"
            | "WatchSessions"
            | "WatchMemoryPressure"
            | "WatchPiEvents"
            | "WatchMemoryGuard"
            | "MemoryGuard"
            | "PiBridgeHello"
            | "PiBridgeCommand"
            | "PiEvent"
            | "PiBridgeStatus"
            | "ListSessionsDetailed"
            | "Sessions"
            | "SessionsChanged"
            | "Activity"
            | "MemoryStat"
            | "MemoryPressure"
            | "ResourcePressure"
            | "RunStateAck"
            | "AttachBacklog"
            | "SetMemoryBudget"
            | "GetMemoryBudget"
            | "BudgetApplied"
            | "GetCapabilities"
            | "Capabilities"
            | "GetMemoryDetails"
            | "MemoryDetails"
            | "GetTasks"
            | "Tasks"
            | "TaskAction"
            | "TaskActionDone"
            | "SessionList"
            | "Created"
            | "Killed"
            | "Exit"
            | "Error"
    )
}

fn control_variant_name(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::String(name) => Some(name),
        serde_json::Value::Object(object) if object.len() == 1 => {
            object.keys().next().map(String::as_str)
        }
        _ => None,
    }
}

/// Maximum accepted frame body length. Generously above the largest
/// legitimate frame (a full 2 MiB scrollback backlog in one `Data` frame);
/// anything bigger is treated as a corrupt/hostile length prefix so the
/// decoder can never be made to buffer gigabytes. Also keeps `4 + len` from
/// overflowing `usize` on 32-bit targets.
pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

/// Serialize a frame to its length-prefixed wire form.
pub fn encode(frame: &Frame) -> Vec<u8> {
    let mut body = Vec::new();
    match frame {
        Frame::Control(msg) => {
            body.push(TAG_CONTROL);
            // ControlMsg is a plain enum of strings/ints — serialization cannot fail.
            let json = serde_json::to_vec(msg).expect("ControlMsg serializes");
            body.extend_from_slice(&json);
        }
        Frame::Data { session, bytes } | Frame::Backlog { session, bytes } => {
            body.push(if matches!(frame, Frame::Data { .. }) { TAG_DATA } else { TAG_BACKLOG });
            let name = session.as_bytes();
            body.extend_from_slice(&(name.len() as u16).to_be_bytes());
            body.extend_from_slice(name);
            body.extend_from_slice(bytes);
        }
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Streaming frame decoder: [`feed`](Decoder::feed) arbitrary chunks, then pull
/// complete frames with [`next_frame`](Decoder::next_frame).
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Decoder::default()
    }

    /// Append received bytes. Chunk boundaries are irrelevant.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Pull the next complete frame, or `Ok(None)` if more bytes are needed.
    ///
    /// Strict: a control body that fails serde decode is a hard error, dropping
    /// the connection. Used by clients (attach/CLI), where an undecodable reply
    /// is unrecoverable. The daemon's inbound path uses [`next_decoded`] instead
    /// to log-and-skip such a frame (forward-compat).
    ///
    /// [`next_decoded`]: Self::next_decoded
    pub fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        match self.next_decoded()? {
            Some(Decoded::Frame(f)) => Ok(Some(f)),
            Some(Decoded::UndecodableControl(e)) => Err(e),
            None => Ok(None),
        }
    }

    /// Like [`next_frame`](Self::next_frame) but forward-tolerant: a well-framed
    /// control body that fails serde decode yields
    /// [`Decoded::UndecodableControl`] instead of an error, so the caller can
    /// skip it and keep the connection alive. Genuine framing violations
    /// (oversize length, truncated/malformed/unknown-tag frames) are still hard
    /// errors — skipping those would mean trusting a corrupt length prefix.
    pub fn next_decoded(&mut self) -> anyhow::Result<Option<Decoded>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if len > MAX_FRAME_LEN {
            anyhow::bail!("frame length {len} exceeds maximum {MAX_FRAME_LEN}");
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let body: Vec<u8> = self.buf[4..4 + len].to_vec();
        // Drain BEFORE decoding the body: framing is length-prefixed, so once
        // the frame is consumed the stream stays in sync even if the body turns
        // out to be an undecodable control message we skip.
        self.buf.drain(..4 + len);

        let (&tag, rest) = body
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty frame body"))?;
        let decoded = match tag {
            TAG_CONTROL => {
                // Parse syntax separately from the enum so forward-compatible
                // callers can distinguish a genuinely unknown future variant
                // from a KNOWN variant with malformed fields. Only the former
                // is safe to skip; accepting the latter would silently weaken
                // validation (notably MemoryPressure.level).
                let value: serde_json::Value = serde_json::from_slice(rest)?;
                match serde_json::from_value::<ControlMsg>(value.clone()) {
                    Ok(msg) => Decoded::Frame(Frame::Control(msg)),
                    Err(error)
                        if control_variant_name(&value)
                            .is_some_and(|name| !known_control_variant(name)) =>
                    {
                        Decoded::UndecodableControl(anyhow::Error::new(error))
                    }
                    Err(error) => return Err(anyhow::Error::new(error)),
                }
            }
            TAG_DATA | TAG_BACKLOG => {
                if rest.len() < 2 {
                    anyhow::bail!("truncated data frame header");
                }
                let name_len = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                if rest.len() < 2 + name_len {
                    anyhow::bail!("truncated data frame name");
                }
                let session = std::str::from_utf8(&rest[2..2 + name_len])?.to_string();
                let bytes = rest[2 + name_len..].to_vec();
                Decoded::Frame(if tag == TAG_DATA {
                    Frame::Data { session, bytes }
                } else {
                    Frame::Backlog { session, bytes }
                })
            }
            other => anyhow::bail!("unknown frame tag {other}"),
        };
        Ok(Some(decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::*;

    fn roundtrip(f: &Frame) -> Frame {
        let mut d = Decoder::new();
        d.feed(&encode(f));
        d.next_frame().unwrap().expect("one full frame")
    }

    /// Hand-encode a control frame with an arbitrary JSON body (bypassing
    /// `encode`, which only ever emits valid `ControlMsg`) — used to simulate a
    /// newer peer sending a control message this build can't decode.
    fn encode_raw_control(json: &[u8]) -> Vec<u8> {
        let mut body = vec![TAG_CONTROL];
        body.extend_from_slice(json);
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn backlog_frame_roundtrips_raw_bytes_on_its_own_tag() {
        // A scrollback dump rides its own binary tag, NOT ControlMsg::Backlog:
        // as a control message the bytes were serde-JSON'd into a numeric array,
        // turning a 2 MiB ring into ~8 MB of decimal text.
        let f = Frame::Backlog {
            session: "amber-1-1-0-a".to_string(),
            bytes: vec![0, 27, 91, 50, 74, 255, 0, 10],
        };
        assert_eq!(roundtrip(&f), f);
        // Tag 2, and the body layout matches Data's (u16 name_len | name | raw).
        let wire = encode(&f);
        assert_eq!(wire[4], 2, "backlog must use its own tag");
    }

    #[test]
    fn backlog_and_data_with_identical_payloads_stay_distinct() {
        // They share a body layout, so a decode that ignored the tag would
        // silently write a scrollback dump into the pane's terminal.
        let session = "s".to_string();
        let bytes = vec![1, 2, 3];
        let d = Frame::Data { session: session.clone(), bytes: bytes.clone() };
        let b = Frame::Backlog { session, bytes };
        assert_ne!(encode(&d), encode(&b));
        assert_eq!(roundtrip(&d), d);
        assert_eq!(roundtrip(&b), b);
    }

    #[test]
    fn backlog_frame_survives_a_zero_length_payload() {
        // A pane with no scrollback yet: name present, zero bytes.
        let f = Frame::Backlog { session: "s".to_string(), bytes: Vec::new() };
        assert_eq!(roundtrip(&f), f);
    }

    #[test]
    fn undecodable_control_body_is_skippable_not_fatal() {
        // Forward-compat: a newer peer sends a control variant this build does
        // not know. Framing is length-prefixed, so the body is already consumed
        // and the stream stays in sync — `next_decoded` reports a skippable
        // signal instead of erroring, and the following good frame still decodes.
        let mut d = Decoder::new();
        d.feed(&encode_raw_control(br#"{"FutureMsg":{"x":1}}"#));
        d.feed(&encode(&Frame::Control(ControlMsg::Hello)));
        match d.next_decoded().unwrap() {
            Some(Decoded::UndecodableControl(_)) => {}
            other => panic!("expected UndecodableControl skip, got {other:?}"),
        }
        match d.next_decoded().unwrap() {
            Some(Decoded::Frame(Frame::Control(ControlMsg::Hello))) => {}
            other => panic!("stream out of sync after skip: {other:?}"),
        }
        assert!(d.next_decoded().unwrap().is_none());
    }

    #[test]
    fn next_decoded_still_hard_errors_on_framing_violation() {
        // Oversize length is a genuine framing violation, NOT a decodable body:
        // it must stay a hard error (the connection drops) even on the lenient
        // path — skipping it would mean trusting a corrupt/hostile length prefix.
        let mut d = Decoder::new();
        let mut bytes = ((MAX_FRAME_LEN as u32) + 1).to_be_bytes().to_vec();
        bytes.push(TAG_CONTROL);
        d.feed(&bytes);
        assert!(d.next_decoded().is_err());
    }

    #[test]
    fn next_decoded_skips_unknown_but_rejects_malformed_known_control() {
        let mut d = Decoder::new();
        d.feed(&encode_raw_control(
            br#"{"MemoryPressure":{"current_kb":42}}"#,
        ));
        assert!(
            d.next_decoded().is_err(),
            "a known control with invalid fields must not be mistaken for a future variant"
        );
    }

    #[test]
    fn next_frame_still_errors_on_undecodable_control() {
        // Back-compat: strict callers (attach/CLI) keep getting a hard error on
        // an undecodable control body — only the daemon opts into leniency via
        // `next_decoded`.
        let mut d = Decoder::new();
        d.feed(&encode_raw_control(br#"{"FutureMsg":{}}"#));
        assert!(d.next_frame().is_err());
    }

    #[test]
    fn control_frame_roundtrips() {
        let f = Frame::Control(ControlMsg::Attach { name: "a".into(), raw_client: true, preview: false, resume: None });
        assert_eq!(roundtrip(&f), f);
    }

    #[test]
    fn pi_bridge_controls_roundtrip_with_closed_commands() {
        let messages = [
            ControlMsg::WatchPiEvents { version: 1 },
            ControlMsg::PiBridgeHello { name: "amber-1-1-0-pi".into() },
            ControlMsg::PiBridgeCommand {
                name: "amber-1-1-0-pi".into(),
                command: PiCommand::Prompt {
                    message: "review this".into(),
                    delivery: PiDelivery::FollowUp,
                },
            },
            ControlMsg::PiBridgeCommand {
                name: "amber-1-1-0-pi".into(),
                command: PiCommand::SetThinkingLevel { level: "high".into() },
            },
            ControlMsg::PiEvent {
                name: "amber-1-1-0-pi".into(),
                seq: 7,
                event: serde_json::json!({"kind":"snapshot","idle":true}),
            },
            ControlMsg::PiBridgeStatus { name: "amber-1-1-0-pi".into(), available: true },
        ];
        for message in messages {
            let frame = Frame::Control(message);
            assert_eq!(roundtrip(&frame), frame);
        }
        for command in [PiCommand::Snapshot, PiCommand::Abort] {
            let frame = Frame::Control(ControlMsg::PiBridgeCommand {
                name: "amber-1-1-0-pi".into(),
                command,
            });
            assert_eq!(roundtrip(&frame), frame);
        }
    }

    #[test]
    fn pi_attachment_commands_use_camel_case_fields_and_roundtrip() {
        let command = PiCommand::PromptWithAttachments {
            request_id: "req-1".into(),
            message: "look".into(),
            delivery: PiDelivery::Now,
            attachments: vec!["att-1".into()],
        };
        let json = serde_json::to_string(&command).unwrap();
        assert_eq!(
            json,
            r#"{"PromptWithAttachments":{"requestId":"req-1","message":"look","delivery":"now","attachments":["att-1"]}}"#
        );
        assert_eq!(serde_json::from_str::<PiCommand>(&json).unwrap(), command);
        let upload = PiCommand::UploadChunk {
            request_id: "req-2".into(),
            attachment_id: "att-1".into(),
            offset: 3,
            data: "aGk=".into(),
        };
        assert_eq!(serde_json::from_str::<PiCommand>(&serde_json::to_string(&upload).unwrap()).unwrap(), upload);
    }

    #[test]
    fn pi_subagent_commands_roundtrip_with_closed_rpc_fields() {
        let status = PiCommand::SubagentStatus { request_id: "status-1".into() };
        assert_eq!(serde_json::to_string(&status).unwrap(), r#"{"SubagentStatus":{"requestId":"status-1"}}"#);
        assert_eq!(serde_json::from_str::<PiCommand>(&serde_json::to_string(&status).unwrap()).unwrap(), status);

        let transcript = PiCommand::SubagentTranscript {
            request_id: "transcript-1".into(), run_id: "run-1".into(), index: Some(2),
        };
        assert_eq!(serde_json::to_string(&transcript).unwrap(), r#"{"SubagentTranscript":{"requestId":"transcript-1","runId":"run-1","index":2}}"#);
        assert_eq!(serde_json::from_str::<PiCommand>(&serde_json::to_string(&transcript).unwrap()).unwrap(), transcript);

        let control = PiCommand::SubagentControl {
            request_id: "control-1".into(), action: PiSubagentAction::Steer,
            run_id: "run-1".into(), child_id: None, index: None, message: Some("continue".into()),
        };
        assert_eq!(serde_json::to_string(&control).unwrap(), r#"{"SubagentControl":{"requestId":"control-1","action":"steer","runId":"run-1","message":"continue"}}"#);
        assert_eq!(serde_json::from_str::<PiCommand>(&serde_json::to_string(&control).unwrap()).unwrap(), control);
    }

    #[test]
    fn pi_subagent_validator_rejects_unsupported_targets_and_action_shapes() {
        assert!(validate_pi_command(&PiCommand::SubagentStatus { request_id: "status".into() }).is_ok());
        assert!(validate_pi_command(&PiCommand::SubagentTranscript {
            request_id: "transcript".into(), run_id: "run-1".into(), index: None,
        }).is_ok());
        assert!(validate_pi_command(&PiCommand::SubagentControl {
            request_id: "stop".into(), action: PiSubagentAction::Stop,
            run_id: "run-1".into(), child_id: Some("child-1".into()), index: None, message: None,
        }).is_err(), "child controls remain read-only until canonical identity resolution exists");
        assert!(validate_pi_command(&PiCommand::SubagentControl {
            request_id: "steer".into(), action: PiSubagentAction::Steer,
            run_id: "run-1".into(), child_id: None, index: None, message: None,
        }).is_err(), "steer requires an explicit message");
        assert!(validate_pi_command(&PiCommand::SubagentControl {
            request_id: "resume".into(), action: PiSubagentAction::Resume,
            run_id: "run-1".into(), child_id: None, index: None, message: Some(" ".into()),
        }).is_err(), "resume rejects blank messages");
        assert!(validate_pi_command(&PiCommand::SubagentControl {
            request_id: "interrupt".into(), action: PiSubagentAction::Interrupt,
            run_id: "run-1".into(), child_id: Some("child-1".into()), index: None, message: None,
        }).is_err(), "child targets are unsupported until canonical identity resolution exists");
        assert!(validate_pi_command(&PiCommand::SubagentControl {
            request_id: "index".into(), action: PiSubagentAction::Stop,
            run_id: "run-1".into(), child_id: None, index: Some(0), message: None,
        }).is_err(), "index targets are unsupported until canonical identity resolution exists");
        assert!(validate_pi_command(&PiCommand::SubagentTranscript {
            request_id: "bad\nrequest".into(), run_id: "run-1".into(), index: None,
        }).is_err());
        assert!(serde_json::from_str::<PiCommand>(r#"{"SubagentControl":{"requestId":"x","action":"spawn","runId":"run"}}"#).is_err());
        assert!(validate_pi_command(&PiCommand::SubagentTranscript {
            request_id: "transcript".into(), run_id: "run\u{2003}1".into(), index: None,
        }).is_err(), "Unicode whitespace must not cross the RPC boundary");
    }

    #[test]
    fn pi_command_validator_enforces_prompt_attachment_and_chunk_bounds() {
        assert!(validate_pi_command(&PiCommand::PromptWithAttachments {
            request_id: "r".into(), message: String::new(), delivery: PiDelivery::Now,
            attachments: vec!["a".into()],
        }).is_ok(), "image-only prompts are valid");
        assert!(validate_pi_command(&PiCommand::PromptWithAttachments {
            request_id: "r".into(), message: String::new(), delivery: PiDelivery::Now,
            attachments: Vec::new(),
        }).is_err());
        assert!(validate_pi_command(&PiCommand::UploadBegin {
            request_id: "r".into(), filename: "photo.png".into(), mime_type: "image/png".into(),
            size: PI_ATTACHMENT_MAX_BYTES + 1,
        }).is_err());
        assert!(validate_pi_command(&PiCommand::UploadBegin {
            request_id: "r\u{80}".into(), filename: "photo.png".into(), mime_type: "image/png".into(), size: 0,
        }).is_err(), "C1 controls must match char::is_control at the TS boundary");
        assert!(validate_pi_command(&PiCommand::UploadChunk {
            request_id: "r".into(), attachment_id: "a".into(), offset: 0, data: "aGk=".into(),
        }).is_ok());
        for bad in ["aGk", "aG!k", "aGk=\n", "ab=="] {
            assert!(decode_pi_upload_chunk(bad).is_err(), "{bad:?} must be rejected");
        }
        assert_eq!(decode_pi_upload_chunk("AA==").unwrap(), [0]);
        assert_eq!(decode_pi_upload_chunk("AAE=").unwrap(), [0, 1]);
        assert_eq!(decode_pi_upload_chunk("AAEC").unwrap(), [0, 1, 2]);
        assert_eq!(decode_pi_upload_chunk("YWJj").unwrap(), b"abc");
        let bytes = vec![b'x'; PI_UPLOAD_CHUNK_MAX_BYTES];
        let mut encoded = String::new();
        const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for chunk in bytes.chunks(3) {
            let a = chunk[0] as u32;
            let b = *chunk.get(1).unwrap_or(&0) as u32;
            let c = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (a << 16) | (b << 8) | c;
            encoded.push(ALPHABET[((n >> 18) & 63) as usize] as char);
            encoded.push(ALPHABET[((n >> 12) & 63) as usize] as char);
            encoded.push(if chunk.len() > 1 { ALPHABET[((n >> 6) & 63) as usize] as char } else { '=' });
            encoded.push(if chunk.len() > 2 { ALPHABET[(n & 63) as usize] as char } else { '=' });
        }
        assert_eq!(decode_pi_upload_chunk(&encoded).unwrap().len(), PI_UPLOAD_CHUNK_MAX_BYTES);
        let too_large = format!("{encoded}AAAA");
        assert!(decode_pi_upload_chunk(&too_large).is_err());
    }

    #[test]
    fn attach_without_raw_client_field_defaults_to_false() {
        // Backward compatibility lock: the Electron app (and older binaries)
        // send Attach without `raw_client`; they must decode as the
        // full-backlog behavior, not an error.
        let msg: ControlMsg = serde_json::from_str(r#"{"Attach":{"name":"a"}}"#).unwrap();
        assert_eq!(msg, ControlMsg::Attach { name: "a".into(), raw_client: false, preview: false, resume: None });
    }

    #[test]
    fn attach_without_preview_field_defaults_to_false() {
        // Same back-compat guarantee for the new field: an older client (or an
        // older binary's own recorded fixtures) that never heard of `preview`
        // must still decode, as `false` = today's full-backlog attach.
        let msg: ControlMsg =
            serde_json::from_str(r#"{"Attach":{"name":"a","raw_client":true}}"#).unwrap();
        assert_eq!(msg, ControlMsg::Attach { name: "a".into(), raw_client: true, preview: false, resume: None });
    }

    #[test]
    fn attach_resume_is_absent_from_the_wire_when_unset() {
        // The KEY's presence is the opt-in for AttachBacklog replies, so a
        // first attach must serialize byte-identically to the legacy form.
        let json = serde_json::to_string(&ControlMsg::Attach {
            name: "a".into(),
            raw_client: false,
            preview: false,
            resume: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"Attach":{"name":"a","raw_client":false,"preview":false}}"#);
    }

    #[test]
    fn attach_resume_roundtrips_with_a_string_epoch() {
        // The epoch exceeds 2^53, so it MUST be a JSON string — a number would
        // be silently rounded by JS and never match again.
        let msg = ControlMsg::Attach {
            name: "a".into(),
            raw_client: false,
            preview: false,
            resume: Some(AttachResume { epoch: 1_712_345_678_901_234_567, offset: 42 }),
        };
        assert_eq!(roundtrip(&Frame::Control(msg.clone())), Frame::Control(msg.clone()));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.contains(r#""resume":{"epoch":"1712345678901234567","offset":42}"#),
            "epoch must ride as a string: {json}"
        );
        // And decodes back from that exact shape.
        let decoded: ControlMsg = serde_json::from_str(
            r#"{"Attach":{"name":"a","resume":{"epoch":"7","offset":9}}}"#,
        )
        .unwrap();
        assert_eq!(
            decoded,
            ControlMsg::Attach {
                name: "a".into(),
                raw_client: false,
                preview: false,
                resume: Some(AttachResume { epoch: 7, offset: 9 }),
            }
        );
    }

    #[test]
    fn attach_backlog_roundtrips() {
        let msg = ControlMsg::AttachBacklog {
            name: "amber-1-1-0-a".into(),
            epoch: 9_007_199_254_740_993, // 2^53 + 1: string-encoded
            end_offset: 2048,
            full: false,
        };
        assert_eq!(roundtrip(&Frame::Control(msg.clone())), Frame::Control(msg.clone()));
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""epoch":"9007199254740993""#), "{json}");
    }

    #[test]
    fn memory_budget_messages_roundtrip_with_additive_defaults() {
        let set = Frame::Control(ControlMsg::SetMemoryBudget { mb: 20_480 });
        assert_eq!(roundtrip(&set), set);
        assert_eq!(roundtrip(&Frame::Control(ControlMsg::GetMemoryBudget)), Frame::Control(ControlMsg::GetMemoryBudget));

        // A peer that predates the numeric fields decodes them as 0.
        let applied: ControlMsg =
            serde_json::from_str(r#"{"BudgetApplied":{"mb":20480}}"#).unwrap();
        assert_eq!(
            applied,
            ControlMsg::BudgetApplied { mb: 20_480, effective_budget_kb: 0, cgroup_limit_kb: 0, session_high_kb: 0 }
        );

        let full = Frame::Control(ControlMsg::BudgetApplied {
            mb: 0, // auto
            effective_budget_kb: 8_388_608,
            cgroup_limit_kb: 8_388_608,
            session_high_kb: 4_194_304,
        });
        assert_eq!(roundtrip(&full), full);
    }

    #[test]
    fn capability_and_memory_details_messages_roundtrip() {
        for frame in [
            Frame::Control(ControlMsg::GetCapabilities),
            Frame::Control(ControlMsg::GetMemoryDetails),
            Frame::Control(ControlMsg::Capabilities {
                features: supported_features(),
            }),
        ] {
            assert_eq!(roundtrip(&frame), frame);
        }
        // Golden wire shapes (externally tagged, unit variants are bare).
        let json = serde_json::to_string(&ControlMsg::GetCapabilities).unwrap();
        assert_eq!(json, r#""GetCapabilities""#);
        let json = serde_json::to_string(&ControlMsg::Capabilities {
            features: vec!["capabilities".into(), "memory-details".into()],
        })
        .unwrap();
        assert_eq!(json, r#"{"Capabilities":{"features":["capabilities","memory-details"]}}"#);

        let report = MemoryDetailsReport {
            source: MEMORY_SOURCE_CGROUP2.into(),
            sampled_at_ms: 1_700_000_000_000,
            partial: true,
            sessions_total: 2,
            charged_kib: Some(3000),
            anon_kib: Some(1000),
            file_kib: Some(1500),
            kernel_kib: Some(500),
            swap_kib: None,
            rss_kib: None,
            sessions: vec![MemoryDetail {
                name: "amber-1-1-0-a".into(),
                slot: 3,
                incarnation: 9_007_199_254_740_993,
                source: MEMORY_SOURCE_CGROUP2.into(),
                partial: true,
                charged_kib: Some(3000),
                anon_kib: Some(1000),
                file_kib: Some(1500),
                kernel_kib: Some(500),
                swap_kib: None,
                rss_kib: None,
            }],
        };
        let frame = Frame::Control(ControlMsg::MemoryDetails { report: report.clone() });
        assert_eq!(roundtrip(&frame), frame);
        // The incarnation rides as a string (beyond JS safe-integer range).
        let json = serde_json::to_string(&ControlMsg::MemoryDetails { report }).unwrap();
        assert!(json.contains(r#""incarnation":"9007199254740993""#), "{json}");
        assert!(!json.contains("swap_kib"), "absent counters are omitted, not zeroed: {json}");
    }

    #[test]
    fn memory_details_missing_counters_decode_as_absent_not_zero() {
        // An older/partial peer omits counters entirely: every one must
        // decode as None (unknown), never as a measured 0.
        let msg: ControlMsg = serde_json::from_str(
            r#"{"MemoryDetails":{"report":{"source":"cgroup2","sessions":[{"name":"s","source":"cgroup2"}]}}}"#,
        )
        .unwrap();
        let ControlMsg::MemoryDetails { report } = msg else {
            panic!("expected MemoryDetails, got {msg:?}")
        };
        assert_eq!(report.charged_kib, None);
        assert_eq!(report.swap_kib, None);
        assert_eq!(report.sessions_total, 0);
        let row = &report.sessions[0];
        assert_eq!(row.charged_kib, None);
        assert_eq!(row.anon_kib, None);
        assert_eq!(row.incarnation, 0);
        assert!(!row.partial);
        // An explicit zero IS a measurement and survives as Some(0).
        let msg: ControlMsg = serde_json::from_str(
            r#"{"MemoryDetails":{"report":{"source":"cgroup2","swap_kib":0,"sessions":[{"name":"s","source":"cgroup2","swap_kib":0}]}}}"#,
        )
        .unwrap();
        let ControlMsg::MemoryDetails { report } = msg else {
            panic!("expected MemoryDetails, got {msg:?}")
        };
        assert_eq!(report.swap_kib, Some(0));
        assert_eq!(report.sessions[0].swap_kib, Some(0));
    }

    #[test]
    fn malformed_capabilities_is_not_skipped_as_an_unknown_variant() {
        // Known variant + malformed fields is a hard error (not the
        // log-and-skip path reserved for genuinely unknown variants).
        let mut d = Decoder::new();
        d.feed(&encode_raw_control(br#"{"Capabilities":{"features":"memory-details"}}"#));
        assert!(d.next_decoded().is_err());
        let mut d = Decoder::new();
        d.feed(&encode_raw_control(br#"{"MemoryDetails":{"report":{"source":7}}}"#));
        assert!(d.next_decoded().is_err());
    }

    #[test]
    fn snapshot_control_roundtrips() {
        let req = Frame::Control(ControlMsg::Snapshot);
        assert_eq!(roundtrip(&req), req);
        let ack = Frame::Control(ControlMsg::SnapshotOk);
        assert_eq!(roundtrip(&ack), ack);
    }

    #[test]
    fn focus_control_roundtrips() {
        let frame = Frame::Control(ControlMsg::Focus {
            name: "amber-1-1-0-x".into(),
        });
        assert_eq!(roundtrip(&frame), frame);
    }

    #[test]
    fn memory_pressure_roundtrips_with_additive_fields() {
        let frame = Frame::Control(ControlMsg::MemoryPressure {
            level: "critical".into(),
            current_kb: 7_000_000,
            budget_kb: 8_000_000,
            blocked: true,
        });
        assert_eq!(roundtrip(&frame), frame);
    }

    #[test]
    fn memory_pressure_defaults_only_additive_fields() {
        let msg: ControlMsg =
            serde_json::from_str(r#"{"MemoryPressure":{"level":"warning"}}"#).unwrap();
        assert_eq!(
            msg,
            ControlMsg::MemoryPressure {
                level: "warning".into(),
                current_kb: 0,
                budget_kb: 0,
                blocked: false,
            }
        );
        assert!(serde_json::from_str::<ControlMsg>(r#"{"MemoryPressure":{}}"#).is_err());
    }

    #[test]
    fn resource_pressure_uses_the_approved_json_shape() {
        // Watcher clients match this additive control message exactly; a field
        // rename or enum spelling change would silently break their banner.
        let message = ControlMsg::ResourcePressure {
            level: ResourcePressureLevel::Critical,
            causes: vec![ResourcePressureCause::Cpu, ResourcePressureCause::Io],
            blocked: false,
        };
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"ResourcePressure":{"level":"critical","causes":["cpu","io"],"blocked":false}}"#,
        );
        assert_eq!(roundtrip(&Frame::Control(message.clone())), Frame::Control(message));
    }

    #[test]
    fn resource_pressure_rejects_unknown_levels_and_causes() {
        // Strict decode prevents a newer or corrupt peer from showing a
        // made-up pressure state as trustworthy host policy.
        assert!(serde_json::from_str::<ControlMsg>(
            r#"{"ResourcePressure":{"level":"urgent","causes":["cpu"],"blocked":false}}"#,
        )
        .is_err());
        assert!(serde_json::from_str::<ControlMsg>(
            r#"{"ResourcePressure":{"level":"critical","causes":["network"],"blocked":false}}"#,
        )
        .is_err());
    }

    #[test]
    fn malformed_resource_pressure_is_not_skipped_as_an_unknown_variant() {
        // Lenient decoding may skip future variants, but this build knows
        // ResourcePressure and must reject a malformed instance outright.
        let mut decoder = Decoder::new();
        decoder.feed(&encode_raw_control(
            br#"{"ResourcePressure":{"level":"urgent","causes":["cpu"],"blocked":false}}"#,
        ));
        assert!(decoder.next_decoded().is_err());
    }

    #[test]
    fn memory_pressure_serialization_remains_byte_compatible() {
        // ResourcePressure is additive. Existing version-1 watcher payloads
        // must retain their exact serialized form during mixed upgrades.
        let message = ControlMsg::MemoryPressure {
            level: "critical".into(),
            current_kb: 7_000_000,
            budget_kb: 8_000_000,
            blocked: true,
        };
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"MemoryPressure":{"level":"critical","current_kb":7000000,"budget_kb":8000000,"blocked":true}}"#,
        );
    }

    #[test]
    fn data_frame_preserves_raw_bytes() {
        // bytes that look like length prefixes / contain NULs must survive.
        let f = Frame::Data {
            session: "s".into(),
            bytes: vec![0, 1, 255, 0, 0, 0, 5, 27, b'[', b'2', b'J'],
        };
        assert_eq!(roundtrip(&f), f);
    }

    #[test]
    fn data_frame_empty_bytes() {
        let f = Frame::Data { session: "x".into(), bytes: vec![] };
        assert_eq!(roundtrip(&f), f);
    }

    #[test]
    fn multibyte_session_name() {
        let f = Frame::Data { session: "amber-≈-café".into(), bytes: b"hi".to_vec() };
        assert_eq!(roundtrip(&f), f);
    }

    #[test]
    fn decoder_returns_none_until_full_frame() {
        let bytes = encode(&Frame::Control(ControlMsg::Hello));
        let mut d = Decoder::new();
        // split across the length prefix
        d.feed(&bytes[..2]);
        assert_eq!(d.next_frame().unwrap(), None);
        d.feed(&bytes[2..]);
        assert_eq!(
            d.next_frame().unwrap(),
            Some(Frame::Control(ControlMsg::Hello))
        );
        assert_eq!(d.next_frame().unwrap(), None);
    }

    #[test]
    fn decoder_yields_multiple_frames_from_one_buffer() {
        let a = Frame::Control(ControlMsg::ListSessions);
        let b = Frame::Data { session: "s".into(), bytes: b"abc".to_vec() };
        let mut buf = encode(&a);
        buf.extend_from_slice(&encode(&b));
        let mut d = Decoder::new();
        d.feed(&buf);
        assert_eq!(d.next_frame().unwrap(), Some(a));
        assert_eq!(d.next_frame().unwrap(), Some(b));
        assert_eq!(d.next_frame().unwrap(), None);
    }

    #[test]
    fn decoder_rejects_oversized_frame_length() {
        // A corrupt/malicious length prefix must error out instead of making
        // the decoder buffer up to 4 GiB.
        let mut d = Decoder::new();
        let mut bytes = ((MAX_FRAME_LEN as u32) + 1).to_be_bytes().to_vec();
        bytes.push(TAG_CONTROL);
        d.feed(&bytes);
        assert!(d.next_frame().is_err());
    }

    #[test]
    fn decoder_accepts_frame_at_exact_max_len() {
        // A Data frame whose body is exactly MAX_FRAME_LEN must still decode.
        let payload = vec![7u8; MAX_FRAME_LEN - 1 /*tag*/ - 2 /*name len*/ - 1 /*name*/];
        let f = Frame::Data { session: "s".into(), bytes: payload };
        let mut d = Decoder::new();
        d.feed(&encode(&f));
        assert_eq!(d.next_frame().unwrap(), Some(f));
    }

    #[test]
    fn session_info_variants_roundtrip() {
        let info = SessionInfo {
            branch: None,
            name: "amber-1-1-0-abc".into(),
            cwd: "/home/u/proj".into(),
            kind: "claude".into(),
            alive: true,
            updated: 1_700_000_000,
            title: Some("Project shell".into()),
            run_state: Some("claude-retrying".into()),
            claude_id: Some("sid-abc".into()),
            cols: 120,
            rows: 40,
            slot: 3,
            protected: false,
            memory_limit_kb: 0,
            memory_limit_custom: false,
            paused: None,
        };
        let full = Frame::Control(ControlMsg::Sessions { sessions: vec![info.clone()] });
        assert_eq!(roundtrip(&full), full);

        let delta = Frame::Control(ControlMsg::SessionsChanged {
            added: vec![info],
            removed: vec!["amber-1-1-1-def".into()],
        });
        assert_eq!(roundtrip(&delta), delta);

        for unit in [ControlMsg::WatchSessions, ControlMsg::ListSessionsDetailed] {
            let f = Frame::Control(unit);
            assert_eq!(roundtrip(&f), f);
        }
    }

    fn full_tasks_report() -> TasksReport {
        TasksReport {
            sampled_at_ms: 1_798_100_000_000,
            source: TASKS_SOURCE_CGROUP2.into(),
            machine: MachineLoad {
                cores: 16,
                cpu: Some(410),
                total_kb: Some(32_000_000),
                available_kb: Some(12_000_000),
                swap_total_kb: Some(8_000_000),
                swap_free_kb: Some(7_600_000),
            },
            panes: vec![PaneTasks {
                name: "amber-1-1-0-a".into(),
                slot: 3,
                cpu: Some(2120),
                memory_kb: Some(2_200_000),
                swap_kb: Some(0),
                process_count: 14,
                paused_count: 1,
                left_behind_count: 1,
                main: Some(MainProcess { pid: 4101, is_agent: true }),
                history: Some(PaneHistory { cpu: vec![0, 2120], memory_mb: vec![2100, 2148] }),
                processes: Some(vec![TaskProcess {
                    pid: 5133,
                    parent: 5120,
                    start_time: 123_456,
                    name: "node".into(),
                    script: Some("vite.js".into()),
                    folder: Some("/home/u/api".into()),
                    ports: vec![5173],
                    age_s: Some(720),
                    cpu: Some(2080),
                    memory_kb: 1_500_000,
                    paused: false,
                    left_behind: false,
                }]),
                not_listed: 0,
            }],
            outside: vec![OutsideLoad { label: "firefox".into(), cpu: Some(380), memory_kb: 3_400_000 }],
        }
    }

    #[test]
    fn task_messages_round_trip() {
        let mut messages = vec![
            ControlMsg::GetTasks { request_id: 7, open: vec!["amber-1-1-0-a".into()], history: true },
            ControlMsg::Tasks { request_id: 7, report: full_tasks_report() },
            ControlMsg::TaskActionDone { request_id: 8, reached: 3, error: None },
            ControlMsg::TaskActionDone { request_id: 8, reached: 0, error: Some("no".into()) },
        ];
        for action in [
            TaskSignal::Interrupt,
            TaskSignal::Pause,
            TaskSignal::Continue,
            TaskSignal::End,
            TaskSignal::ForceEnd,
        ] {
            messages.push(ControlMsg::TaskAction {
                request_id: 8,
                pane: "amber-1-1-0-a".into(),
                pid: 5133,
                start_time: 123_456,
                whole_tree: true,
                action,
            });
        }
        for message in messages {
            let frame = Frame::Control(message);
            assert_eq!(roundtrip(&frame), frame);
        }
        // The exact shapes app/src/shared/proto.test.ts expects.
        assert_eq!(
            serde_json::to_string(&ControlMsg::GetTasks {
                request_id: 7,
                open: vec!["s".into()],
                history: true,
            })
            .unwrap(),
            r#"{"GetTasks":{"request_id":7,"open":["s"],"history":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&ControlMsg::TaskAction {
                request_id: 8,
                pane: "s".into(),
                pid: 5,
                start_time: 6,
                whole_tree: false,
                action: TaskSignal::ForceEnd,
            })
            .unwrap(),
            r#"{"TaskAction":{"request_id":8,"pane":"s","pid":5,"start_time":6,"whole_tree":false,"action":"force-end"}}"#
        );
    }

    #[test]
    fn task_messages_are_known_variants() {
        for name in ["GetTasks", "Tasks", "TaskAction", "TaskActionDone"] {
            assert!(known_control_variant(name), "{name}");
        }
    }

    #[test]
    fn unmeasured_task_values_are_absent_on_the_wire() {
        let mut report = full_tasks_report();
        report.machine = MachineLoad { cores: 16, ..MachineLoad::default() };
        report.outside[0].cpu = None;
        let pane = &mut report.panes[0];
        pane.cpu = None;
        pane.memory_kb = None;
        pane.swap_kb = None;
        pane.main = None;
        pane.history = None;
        let process = &mut pane.processes.as_mut().unwrap()[0];
        process.script = None;
        process.folder = None;
        process.age_s = None;
        process.cpu = None;
        let message = ControlMsg::Tasks { request_id: 1, report };
        let json = serde_json::to_string(&message).unwrap();
        assert!(!json.contains("null"), "{json}");
        assert!(!json.contains("\"cpu\""), "{json}");
        assert_eq!(serde_json::from_str::<ControlMsg>(&json).unwrap(), message);
    }

    #[test]
    fn pane_memory_limit_is_additive_on_the_wire() {
        for mb in [Some(3072), None] {
            let set = Frame::Control(ControlMsg::SetPaneMemoryLimit { name: "s".into(), mb });
            assert_eq!(roundtrip(&set), set);
        }
        let short: ControlMsg =
            serde_json::from_str(r#"{"SetPaneMemoryLimit":{"name":"s"}}"#).unwrap();
        assert_eq!(short, ControlMsg::SetPaneMemoryLimit { name: "s".into(), mb: None });
        assert!(known_control_variant("SetPaneMemoryLimit"));
        assert!(supported_features().iter().any(|f| f == FEATURE_MEMORY_GUARD));

        let old: SessionInfo =
            serde_json::from_str(r#"{"name":"s","cwd":"/","kind":"shell","alive":true}"#).unwrap();
        assert_eq!(old.memory_limit_kb, 0);
        assert!(!old.memory_limit_custom);
    }

    #[test]
    fn a_paused_pane_is_additive_on_the_wire() {
        let old: SessionInfo =
            serde_json::from_str(r#"{"name":"s","cwd":"/","kind":"shell","alive":true}"#).unwrap();
        assert_eq!(old.paused, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("paused"));

        let paused = SessionInfo {
            paused: Some(PauseInfo {
                since: 1,
                grew_kb: 2,
                over_ms: 3,
                current_kb: 4,
                biggest: Some(JobInfo { label: "node".into(), rss_kb: 5, certain: true }),
                can_freeze: true,
                auto_resume: true,
            }),
            ..old
        };
        let frame = Frame::Control(ControlMsg::Sessions { sessions: vec![paused] });
        assert_eq!(roundtrip(&frame), frame);

        for (action, wire) in [
            (PauseAction::Continue, "continue"),
            (PauseAction::StopBiggestJob, "stop-biggest-job"),
            (PauseAction::Freeze, "freeze"),
        ] {
            assert_eq!(serde_json::to_string(&action).unwrap(), format!("\"{wire}\""));
            let frame = Frame::Control(ControlMsg::ResolvePause { name: "s".into(), action, since: 7 });
            assert_eq!(roundtrip(&frame), frame);
        }
        assert!(known_control_variant("ResolvePause"));
    }

    #[test]
    fn memory_guard_events_roundtrip_and_tolerate_missing_fields() {
        let event = Frame::Control(ControlMsg::MemoryGuard {
            kind: MemoryGuardKind::JobKilled,
            name: Some("s".into()),
            job: Some(JobInfo { label: "node".into(), rss_kb: 5, certain: true }),
            limit_kb: 8,
            suggested_limit_kb: 16,
            at: 1,
        });
        assert_eq!(roundtrip(&event), event);
        let watch = Frame::Control(ControlMsg::WatchMemoryGuard { version: 1 });
        assert_eq!(roundtrip(&watch), watch);
        assert!(known_control_variant("MemoryGuard"));
        assert!(known_control_variant("WatchMemoryGuard"));

        let short: ControlMsg =
            serde_json::from_str(r#"{"MemoryGuard":{"kind":"job-killed"}}"#).unwrap();
        assert_eq!(
            short,
            ControlMsg::MemoryGuard {
                kind: MemoryGuardKind::JobKilled,
                name: None,
                job: None,
                limit_kb: 0,
                suggested_limit_kb: 0,
                at: 0,
            }
        );
    }

    #[test]
    fn title_set_ack_roundtrips_with_name_and_title() {
        let set = Frame::Control(ControlMsg::TitleSet {
            name: "amber-1-1-0-a".into(),
            title: Some("Build".into()),
        });
        assert_eq!(roundtrip(&set), set);
        assert_eq!(
            serde_json::to_string(&ControlMsg::TitleSet {
                name: "amber-1-1-0-a".into(),
                title: None,
            })
            .unwrap(),
            r#"{"TitleSet":{"name":"amber-1-1-0-a","title":null}}"#,
        );
    }

    #[test]
    fn friendly_title_is_optional_on_the_wire() {
        let no_title = serde_json::to_string(&ControlMsg::Create {
            name: "amber-1-1-0-a".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: None,
        })
        .unwrap();
        assert_eq!(no_title, r#"{"Create":{"name":"amber-1-1-0-a","cwd":"/tmp","kind":"shell"}}"#);
        let titled = serde_json::to_string(&ControlMsg::Create {
            name: "amber-1-1-0-a".into(),
            cwd: "/tmp".into(),
            kind: "shell".into(),
            title: Some("Build".into()),
        })
        .unwrap();
        assert!(titled.contains(r#""title":"Build""#));
        let legacy: SessionInfo = serde_json::from_str(
            r#"{"name":"s","cwd":"/tmp","kind":"shell","alive":true}"#,
        )
        .unwrap();
        assert_eq!(legacy.title, None);
    }

    #[test]
    fn session_info_updated_defaults_when_absent() {
        // A peer that predates the `updated`/`run_state` fields omits them from
        // the JSON; `#[serde(default)]` must decode that as 0/None, not fail.
        let legacy = r#"{"name":"s","cwd":"/tmp","kind":"shell","alive":true}"#;
        let info: SessionInfo = serde_json::from_str(legacy).unwrap();
        assert_eq!(info.updated, 0);
        assert_eq!(info.run_state, None);
        assert_eq!((info.cols, info.rows), (0, 0));
        assert_eq!(info.name, "s");
    }

    #[test]
    fn report_run_state_control_roundtrips() {
        let f = Frame::Control(ControlMsg::ReportRunState {
            name: "amber-1-1-0-a".into(),
            state: "claude-retrying".into(),
            seq: 7,
        });
        assert_eq!(roundtrip(&f), f);
        // Lock the externally-tagged JSON shape the supervisor emits.
        let json = serde_json::to_string(&ControlMsg::ReportRunState {
            name: "s".into(),
            state: "shell-fallback".into(),
            seq: 0,
        })
        .unwrap();
        assert_eq!(json, r#"{"ReportRunState":{"name":"s","state":"shell-fallback"}}"#);
    }

    #[test]
    fn session_info_carries_run_state_on_the_wire() {
        // A claude session's reported phase must survive encode/decode so the
        // app can render the pane's supervision state.
        let info = SessionInfo {
            branch: None,
            name: "amber-1-1-0-a".into(),
            cwd: "/tmp".into(),
            kind: "claude".into(),
            alive: true,
            updated: 0,
            title: None,
            run_state: Some("shell-fallback".into()),
            claude_id: None,
            cols: 80,
            rows: 24,
            slot: 1,
            protected: false,
            memory_limit_kb: 0,
            memory_limit_custom: false,
            paused: None,
        };
        let f = Frame::Control(ControlMsg::Sessions { sessions: vec![info] });
        assert_eq!(roundtrip(&f), f);
    }

    #[test]
    fn activity_control_roundtrips() {
        let f = Frame::Control(ControlMsg::Activity { name: "amber-1-1-0-a".into() });
        assert_eq!(roundtrip(&f), f);
        // Lock the externally-tagged JSON shape the TS client decodes.
        let json = serde_json::to_string(&ControlMsg::Activity { name: "s".into() }).unwrap();
        assert_eq!(json, r#"{"Activity":{"name":"s"}}"#);
    }

    #[test]
    fn search_controls_roundtrip() {
        let request = Frame::Control(ControlMsg::SearchScrollback {
            request_id: 7,
            query: "needle".into(),
            names: vec!["a".into(), "b".into()],
            limit: 25,
        });
        assert_eq!(roundtrip(&request), request);
        let reply = Frame::Control(ControlMsg::SearchResults {
            request_id: 7,
            query: "needle".into(),
            results: vec![SearchResult {
                name: "a".into(),
                line: 3,
                preview: "a needle here".into(),
            }],
        });
        assert_eq!(roundtrip(&reply), reply);
        assert!(serde_json::to_string(&ControlMsg::SearchScrollback {
            request_id: 7,
            query: "needle".into(),
            names: vec![],
            limit: 0,
        })
        .unwrap()
        .contains("SearchScrollback"));
    }

    #[test]
    fn recovery_controls_roundtrip() {
        let event = RecoveryEvent {
            at: 1_700_000_000,
            sequence: 4,
            level: "error".into(),
            event: "session.restore_failed".into(),
            session: Some("s".into()),
            detail: "spawn failed".into(),
            code: Some(127),
        };
        for message in [
            ControlMsg::ListRecoveryEvents { limit: 200 },
            ControlMsg::ClearRecoveryEvents,
            ControlMsg::RecoveryEvents { events: vec![event] },
            ControlMsg::RecoveryEventsCleared,
        ] {
            let frame = Frame::Control(message);
            assert_eq!(roundtrip(&frame), frame);
        }
        let request: ControlMsg = serde_json::from_str(
            r#"{"ListRecoveryEvents":{}}"#,
        )
        .unwrap();
        assert_eq!(request, ControlMsg::ListRecoveryEvents { limit: 0 });
    }

    #[test]
    fn search_request_additive_fields_default() {
        let msg: ControlMsg = serde_json::from_str(
            r#"{"SearchScrollback":{"request_id":1,"query":"x"}}"#,
        )
        .unwrap();
        assert_eq!(
            msg,
            ControlMsg::SearchScrollback {
                request_id: 1,
                query: "x".into(),
                names: vec![],
                limit: 0,
            }
        );
    }

    #[test]
    fn dump_backlog_and_backlog_roundtrip() {
        let req = Frame::Control(ControlMsg::DumpBacklog { name: "amber-1-1-0-a".into() });
        assert_eq!(roundtrip(&req), req);
        let reply = Frame::Control(ControlMsg::Backlog {
            name: "amber-1-1-0-a".into(),
            data: vec![0, 1, 255, 27, b'[', b'2', b'J'],
        });
        assert_eq!(roundtrip(&reply), reply);
    }

    #[test]
    fn backlog_data_is_a_json_numeric_array() {
        // Shape-lock for the TS port: serde_json serializes `Vec<u8>` as a JSON
        // array of numbers (NOT base64). proto.ts must decode `data` the same
        // way. Locking it here catches a serde/serde_bytes change that would
        // silently break the wire.
        let json = serde_json::to_string(&ControlMsg::Backlog {
            name: "s".into(),
            data: vec![0, 65, 255],
        })
        .unwrap();
        assert_eq!(json, r#"{"Backlog":{"name":"s","data":[0,65,255]}}"#);
        // And the request side.
        let json = serde_json::to_string(&ControlMsg::DumpBacklog { name: "s".into() }).unwrap();
        assert_eq!(json, r#"{"DumpBacklog":{"name":"s"}}"#);
    }

    #[test]
    fn control_enum_is_externally_tagged() {
        // The TS client mirrors this exact JSON. Lock the shape so a serde
        // change that breaks the wire is caught here.
        let json = serde_json::to_string(&ControlMsg::WatchSessions).unwrap();
        assert_eq!(json, "\"WatchSessions\"");
        let json = serde_json::to_string(&ControlMsg::SessionsChanged {
            added: vec![],
            removed: vec!["x".into()],
        })
        .unwrap();
        assert_eq!(json, r#"{"SessionsChanged":{"added":[],"removed":["x"]}}"#);
    }

    #[test]
    fn decoder_handles_byte_at_a_time() {
        let f = Frame::Data { session: "s".into(), bytes: vec![0u8, 10, 13, 255] };
        let bytes = encode(&f);
        let mut d = Decoder::new();
        for b in &bytes {
            assert_eq!(d.next_frame().unwrap(), None);
            d.feed(std::slice::from_ref(b));
        }
        assert_eq!(d.next_frame().unwrap(), Some(f));
    }

    #[test]
    fn usage_control_roundtrips() {
        let msg = ControlMsg::Usage {
            providers: vec![ProviderUsage {
                provider: "claude".into(),
                plan: Some("pro".into()),
                gauges: vec![Gauge {
                    kind: "session".into(),
                    label: "5h window".into(),
                    percent: 15.0,
                    resets_at: Some(1_788_321_600),
                    stale: false,
                }],
                updated: 1_788_300_000,
                state: "ok".into(),
                detail: None,
            }],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(serde_json::from_str::<ControlMsg>(&json).unwrap(), msg);
    }

    #[test]
    fn get_usage_is_a_unit_variant_on_the_wire() {
        // Unit variants serialize as a bare string; the TS decoder relies on it.
        assert_eq!(serde_json::to_string(&ControlMsg::GetUsage).unwrap(), "\"GetUsage\"");
    }

    #[test]
    fn provider_usage_tolerates_a_minimal_peer_payload() {
        // Every optional field defaults, so a leaner/older sender still decodes.
        let p: ProviderUsage =
            serde_json::from_str(r#"{"provider":"grok","state":"unavailable"}"#).unwrap();
        assert_eq!(p.provider, "grok");
        assert!(p.gauges.is_empty());
        assert_eq!(p.plan, None);
        assert_eq!(p.detail, None);
        assert_eq!(p.updated, 0);
    }
}
