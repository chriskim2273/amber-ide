//! Golden fixtures for the wire protocol, read by the Blood port.
//!
//! `AMBER_BLESS=1 cargo test -p amber-core --test golden_proto` rewrites
//! `blood/fixtures/proto/`. Without it the test fails if any file there differs
//! from what this build produces. The Rust code is the oracle.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use amber_core::proto::*;
use amber_core::tasks::*;
use serde_json::{json, Value};

/// Names every variant once. The generated match has no wildcard arm, so a new
/// variant does not compile until it is listed here, and once listed it must
/// have a fixture.
macro_rules! variants {
    ($ty:ident, $all:ident, $name:ident: $($v:ident),+ $(,)?) => {
        const $all: &[&str] = &[$(stringify!($v)),+];
        fn $name(value: &$ty) -> &'static str {
            match value { $($ty::$v { .. } => stringify!($v)),+ }
        }
    };
}

variants!(ControlMsg, CONTROL_ALL, control_name:
    Hello, ListSessions, Create, Attach, Detach, Focus, Resize, Kill, Rename, SetTitle, TitleSet,
    ReportRunState, PiHook, PiHookAck, AgentHook, SupervisorHello, SupervisorCommand, Suspend,
    Resume, SetProtected, SetPaneMemoryLimit, ResolvePause, Snapshot, SnapshotOk, DumpBacklog,
    SearchScrollback, SearchResults, ListRecoveryEvents, ClearRecoveryEvents, RecoveryEvents,
    RecoveryEventsCleared, ListClosed, ClosedSessions, ReopenClosed, ForgetClosed, Backlog,
    WatchSessions, WatchMemoryPressure, WatchPiEvents, WatchMemoryGuard, PiBridgeHello,
    PiBridgeCommand, PiEvent, PiBridgeStatus, ListSessionsDetailed, Sessions, SessionsChanged,
    Activity, MemoryStat, MemoryGuard, MemoryPressure, ResourcePressure, RunStateAck,
    AttachBacklog, SetMemoryBudget, GetMemoryBudget, BudgetApplied, GetCapabilities,
    Capabilities, GetMemoryDetails, MemoryDetails, GetTasks, Tasks, TaskAction, TaskActionDone,
    GetUsage, RefreshUsage, Usage, SessionList, Created, Killed, Exit, Error);
variants!(PiCommand, PI_COMMAND_ALL, pi_command_name:
    Snapshot, Prompt, PromptWithAttachments, UploadBegin, UploadChunk, UploadFinish,
    UploadCancel, SubagentStatus, SubagentTranscript, SubagentControl, Abort, SetThinkingLevel);
variants!(PauseAction, PAUSE_ALL, pause_name: Continue, StopBiggestJob, Freeze);
variants!(MemoryGuardKind, GUARD_ALL, guard_name:
    JobKilled, AgentKilled, AgentParked, Paused, Resumed, OutsidePressure, LimitUnavailable);
variants!(ResourcePressureLevel, LEVEL_ALL, level_name: Normal, Critical);
variants!(ResourcePressureCause, CAUSE_ALL, cause_name: Cpu, Io, Memory);
variants!(PiDelivery, DELIVERY_ALL, delivery_name: Now, Steer, FollowUp);
variants!(PiSubagentAction, ACTION_ALL, action_name: Stop, Steer, Interrupt, Resume);
variants!(TaskSignal, SIGNAL_ALL, signal_name: Interrupt, Pause, Continue, End, ForceEnd);

const PAUSES: [PauseAction; 3] =
    [PauseAction::Continue, PauseAction::StopBiggestJob, PauseAction::Freeze];
const GUARDS: [MemoryGuardKind; 7] = [
    MemoryGuardKind::JobKilled,
    MemoryGuardKind::AgentKilled,
    MemoryGuardKind::AgentParked,
    MemoryGuardKind::Paused,
    MemoryGuardKind::Resumed,
    MemoryGuardKind::OutsidePressure,
    MemoryGuardKind::LimitUnavailable,
];
const LEVELS: [ResourcePressureLevel; 2] =
    [ResourcePressureLevel::Normal, ResourcePressureLevel::Critical];
const CAUSES: [ResourcePressureCause; 3] =
    [ResourcePressureCause::Cpu, ResourcePressureCause::Io, ResourcePressureCause::Memory];
const DELIVERIES: [PiDelivery; 3] = [PiDelivery::Now, PiDelivery::Steer, PiDelivery::FollowUp];
const ACTIONS: [PiSubagentAction; 4] = [
    PiSubagentAction::Stop,
    PiSubagentAction::Steer,
    PiSubagentAction::Interrupt,
    PiSubagentAction::Resume,
];
const SIGNALS: [TaskSignal; 5] = [
    TaskSignal::Interrupt,
    TaskSignal::Pause,
    TaskSignal::Continue,
    TaskSignal::End,
    TaskSignal::ForceEnd,
];

/// Above 2^53, so a port that goes through a double loses it.
const BIG: u64 = (1 << 53) + 1;

const STRESS: &str = "q\"uote back\\slash / nul\u{0} soh\u{1} bs\u{8} tab\t nl\n vt\u{b} ff\u{c} cr\r us\u{1f} del\u{7f} c1\u{80} ls\u{2028} ps\u{2029} e\u{e9} comb e\u{301} emoji \u{1f600} zwj \u{1f468}\u{200d}\u{1f469} bom\u{feff} nonchar\u{ffff} <>&'";

fn s(value: &str) -> String {
    value.to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn pretty(value: &Value) -> Vec<u8> {
    let mut out = serde_json::to_vec_pretty(value).unwrap();
    out.push(b'\n');
    out
}

// ---------------------------------------------------------------- encode cases

fn session_full() -> SessionInfo {
    SessionInfo {
        name: s("amber-1-1-0-ab12"),
        cwd: s("/home/example/project"),
        kind: s("claude"),
        alive: true,
        title: Some(s(STRESS)),
        branch: Some(s("feat/example")),
        updated: BIG,
        run_state: Some(s("claude-retrying")),
        claude_id: Some(s("00000000-0000-4000-8000-000000000001")),
        cols: u16::MAX,
        rows: 50,
        slot: u32::MAX,
        protected: true,
        memory_limit_kb: u64::MAX,
        memory_limit_custom: true,
        paused: Some(pause_full()),
    }
}

fn session_min() -> SessionInfo {
    SessionInfo {
        name: s("work"),
        cwd: s("/"),
        kind: s("shell"),
        alive: false,
        title: None,
        branch: None,
        updated: 0,
        run_state: None,
        claude_id: None,
        cols: 0,
        rows: 0,
        slot: 0,
        protected: false,
        memory_limit_kb: 0,
        memory_limit_custom: false,
        paused: None,
    }
}

fn job_full() -> JobInfo {
    JobInfo { label: s("cargo"), rss_kb: BIG, certain: true }
}

fn job_min() -> JobInfo {
    JobInfo { label: s(""), rss_kb: 0, certain: false }
}

fn pause_full() -> PauseInfo {
    PauseInfo {
        since: 1_800_000_000,
        grew_kb: 2048,
        over_ms: 1500,
        current_kb: 4096,
        biggest: Some(job_full()),
        can_freeze: true,
        auto_resume: true,
    }
}

fn pause_min() -> PauseInfo {
    PauseInfo {
        since: 0,
        grew_kb: 0,
        over_ms: 0,
        current_kb: 0,
        biggest: None,
        can_freeze: false,
        auto_resume: false,
    }
}

fn detail_full() -> MemoryDetail {
    MemoryDetail {
        name: s("amber-1-1-0-ab12"),
        slot: 3,
        incarnation: u64::MAX,
        source: s(MEMORY_SOURCE_CGROUP2),
        partial: true,
        charged_kib: Some(1),
        anon_kib: Some(2),
        file_kib: Some(3),
        kernel_kib: Some(4),
        swap_kib: Some(0),
        rss_kib: Some(BIG),
    }
}

fn detail_min() -> MemoryDetail {
    MemoryDetail {
        name: s("work"),
        slot: 0,
        incarnation: 0,
        source: s(MEMORY_SOURCE_UNAVAILABLE),
        partial: false,
        charged_kib: None,
        anon_kib: None,
        file_kib: None,
        kernel_kib: None,
        swap_kib: None,
        rss_kib: None,
    }
}

fn report_full() -> MemoryDetailsReport {
    MemoryDetailsReport {
        source: s(MEMORY_SOURCE_PROCESS_TREE_RSS),
        sampled_at_ms: 1_800_000_000_123,
        partial: true,
        sessions_total: 2,
        charged_kib: Some(1),
        anon_kib: Some(2),
        file_kib: Some(3),
        kernel_kib: Some(4),
        swap_kib: Some(5),
        rss_kib: Some(6),
        sessions: vec![detail_full(), detail_min()],
    }
}

fn report_min() -> MemoryDetailsReport {
    MemoryDetailsReport {
        source: s(MEMORY_SOURCE_UNAVAILABLE),
        sampled_at_ms: 0,
        partial: false,
        sessions_total: 0,
        charged_kib: None,
        anon_kib: None,
        file_kib: None,
        kernel_kib: None,
        swap_kib: None,
        rss_kib: None,
        sessions: vec![],
    }
}

fn gauge(percent: f64) -> Gauge {
    Gauge { kind: s("session"), label: s("5h window"), percent, resets_at: None, stale: false }
}

fn tasks_full() -> TasksReport {
    TasksReport {
        sampled_at_ms: 1_800_000_000_123,
        source: s(TASKS_SOURCE_CGROUP2),
        machine: MachineLoad {
            cores: 16,
            cpu: Some(1000),
            total_kb: Some(32_000_000),
            available_kb: Some(1),
            swap_total_kb: Some(BIG),
            swap_free_kb: Some(0),
        },
        panes: vec![PaneTasks {
            name: s("amber-1-1-0-ab12"),
            slot: 1,
            cpu: Some(2500),
            memory_kb: Some(10),
            swap_kb: Some(0),
            process_count: 2,
            paused_count: 1,
            left_behind_count: 1,
            main: Some(MainProcess { pid: 100, is_agent: true }),
            history: Some(PaneHistory { cpu: vec![0, 1000], memory_mb: vec![5, 6] }),
            processes: Some(vec![
                TaskProcess {
                    pid: 101,
                    parent: 100,
                    start_time: BIG,
                    name: s(STRESS),
                    script: Some(s("serve.py")),
                    folder: Some(s("/home/example/project")),
                    ports: vec![0, 8080, u16::MAX],
                    age_s: Some(0),
                    cpu: Some(0),
                    memory_kb: u64::MAX,
                    paused: true,
                    left_behind: true,
                },
                TaskProcess {
                    pid: 0,
                    parent: 0,
                    start_time: 0,
                    name: s(""),
                    script: None,
                    folder: None,
                    ports: vec![],
                    age_s: None,
                    cpu: None,
                    memory_kb: 0,
                    paused: false,
                    left_behind: false,
                },
            ]),
            not_listed: 7,
        }],
        outside: vec![OutsideLoad { label: s("browser"), cpu: Some(3), memory_kb: 4 }],
    }
}

fn tasks_min() -> TasksReport {
    TasksReport {
        sampled_at_ms: 0,
        source: s(TASKS_SOURCE_UNAVAILABLE),
        machine: MachineLoad {
            cores: 0,
            cpu: None,
            total_kb: None,
            available_kb: None,
            swap_total_kb: None,
            swap_free_kb: None,
        },
        panes: vec![],
        outside: vec![],
    }
}

/// Nested structs with every optional field empty, inside a non-empty report.
fn tasks_sparse() -> TasksReport {
    let mut report = tasks_min();
    report.source = s(TASKS_SOURCE_PROCESS_TREE);
    report.panes = vec![PaneTasks {
        name: s("work"),
        slot: 0,
        cpu: None,
        memory_kb: None,
        swap_kb: None,
        process_count: 0,
        paused_count: 0,
        left_behind_count: 0,
        main: None,
        history: None,
        processes: None,
        not_listed: 0,
    }];
    report.outside = vec![OutsideLoad { label: s(""), cpu: None, memory_kb: 0 }];
    report
}

fn pi_commands() -> Vec<(String, PiCommand)> {
    let r = || s("req-1");
    let a = || s("att_1-A");
    let mut out = vec![
        (s("snapshot"), PiCommand::Snapshot),
        (s("abort"), PiCommand::Abort),
        (s("prompt_with_attachments_full"), PiCommand::PromptWithAttachments {
            request_id: r(),
            message: s(STRESS),
            delivery: PiDelivery::FollowUp,
            attachments: vec![a(), s("att2")],
        }),
        (s("prompt_with_attachments_empty"), PiCommand::PromptWithAttachments {
            request_id: r(),
            message: s(""),
            delivery: PiDelivery::Now,
            attachments: vec![],
        }),
        (s("upload_begin"), PiCommand::UploadBegin {
            request_id: r(),
            filename: s("notes \u{1f600}.txt"),
            mime_type: s("text/plain"),
            size: BIG,
        }),
        (s("upload_chunk"), PiCommand::UploadChunk {
            request_id: r(),
            attachment_id: a(),
            offset: u64::MAX,
            data: s("AAEC/w=="),
        }),
        (s("upload_finish"), PiCommand::UploadFinish { request_id: r(), attachment_id: a() }),
        (s("upload_cancel"), PiCommand::UploadCancel { request_id: r(), attachment_id: a() }),
        (s("subagent_status"), PiCommand::SubagentStatus { request_id: r() }),
        (s("subagent_transcript_full"), PiCommand::SubagentTranscript {
            request_id: r(),
            run_id: s("run-1"),
            index: Some(0),
        }),
        (s("subagent_transcript_min"), PiCommand::SubagentTranscript {
            request_id: r(),
            run_id: s("run-1"),
            index: None,
        }),
        (s("subagent_control_full"), PiCommand::SubagentControl {
            request_id: r(),
            action: PiSubagentAction::Steer,
            run_id: s("run-1"),
            child_id: Some(s("child-1")),
            index: Some(500),
            message: Some(s(STRESS)),
        }),
    ];
    for d in DELIVERIES {
        out.push((
            format!("prompt_{}", delivery_name(&d)),
            PiCommand::Prompt { message: s("hello"), delivery: d },
        ));
    }
    for action in ACTIONS {
        out.push((
            format!("subagent_control_{}", action_name(&action)),
            PiCommand::SubagentControl {
                request_id: r(),
                action,
                run_id: s("run-1"),
                child_id: None,
                index: None,
                message: None,
            },
        ));
    }
    for level in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
        out.push((format!("thinking_{level}"), PiCommand::SetThinkingLevel { level: s(level) }));
    }
    out
}

fn control_cases() -> Vec<(String, ControlMsg)> {
    use ControlMsg as M;
    let mut out: Vec<(String, ControlMsg)> = Vec::new();
    let mut add = |name: &str, msg: ControlMsg| out.push((name.to_string(), msg));
    let n = || s("amber-1-1-0-ab12");

    add("hello", M::Hello);
    add("list_sessions", M::ListSessions);
    add("create_full", M::Create { name: n(), cwd: s("/home/example/project"), kind: s("claude"), title: Some(s(STRESS)) });
    add("create_min", M::Create { name: n(), cwd: s(""), kind: s("shell"), title: None });
    for kind in ["grok", "codex", "opencode", "pi"] {
        add(&format!("create_kind_{kind}"), M::Create { name: n(), cwd: s("/"), kind: s(kind), title: None });
    }
    add("attach_full", M::Attach { name: n(), raw_client: true, preview: true, resume: Some(AttachResume { epoch: u64::MAX, offset: BIG }) });
    add("attach_min", M::Attach { name: n(), raw_client: false, preview: false, resume: None });
    add("attach_first", M::Attach { name: n(), raw_client: false, preview: false, resume: Some(AttachResume { epoch: 0, offset: 0 }) });
    add("detach", M::Detach { name: n() });
    add("focus", M::Focus { name: n() });
    add("resize", M::Resize { name: n(), cols: 80, rows: 24 });
    add("resize_extremes", M::Resize { name: n(), cols: 0, rows: u16::MAX });
    add("kill", M::Kill { name: n() });
    add("rename", M::Rename { from: n(), to: s("amber-2-1-0-ab12") });
    add("set_title_full", M::SetTitle { name: n(), title: Some(s(STRESS)) });
    add("set_title_min", M::SetTitle { name: n(), title: None });
    add("title_set_full", M::TitleSet { name: n(), title: Some(s("Build")) });
    add("title_set_min", M::TitleSet { name: n(), title: None });
    for (i, state) in ["claude", "claude-retrying", "shell-fallback", "suspended"].into_iter().enumerate() {
        add(&format!("report_run_state_{i}"), M::ReportRunState { name: n(), state: s(state), seq: BIG + i as u64 });
    }
    add("report_run_state_min", M::ReportRunState { name: n(), state: s("claude"), seq: 0 });
    add("pi_hook_full", M::PiHook { name: n(), event: s("session_start"), session_id: s("sess-1"), session_file: Some(s("/home/example/s.jsonl")), cwd: s("/home/example/project"), pid: u32::MAX, pid_start_time: BIG });
    add("pi_hook_min", M::PiHook { name: n(), event: s("session_shutdown"), session_id: s("sess-1"), session_file: None, cwd: s("/"), pid: 1, pid_start_time: 0 });
    add("pi_hook_ack", M::PiHookAck { name: n() });
    add("agent_hook", M::AgentHook { name: n() });
    add("supervisor_hello", M::SupervisorHello { name: n() });
    add("supervisor_command", M::SupervisorCommand { name: n(), command: s("reload") });
    add("suspend", M::Suspend { name: n() });
    add("resume", M::Resume { name: n() });
    add("set_protected_true", M::SetProtected { name: n(), protected: true });
    add("set_protected_false", M::SetProtected { name: n(), protected: false });
    add("set_pane_memory_limit_full", M::SetPaneMemoryLimit { name: n(), mb: Some(u64::MAX) });
    add("set_pane_memory_limit_min", M::SetPaneMemoryLimit { name: n(), mb: None });
    for action in PAUSES {
        add(&format!("resolve_pause_{}", pause_name(&action)), M::ResolvePause { name: n(), action, since: BIG });
    }
    add("snapshot", M::Snapshot);
    add("snapshot_ok", M::SnapshotOk);
    add("dump_backlog", M::DumpBacklog { name: n() });
    add("search_scrollback_full", M::SearchScrollback { request_id: u32::MAX, query: s(STRESS), names: vec![n(), s("work")], limit: u16::MAX });
    add("search_scrollback_min", M::SearchScrollback { request_id: 0, query: s(""), names: vec![], limit: 0 });
    add("search_results_full", M::SearchResults { request_id: 1, query: s("err"), results: vec![SearchResult { name: n(), line: u32::MAX, preview: s(STRESS) }] });
    add("search_results_min", M::SearchResults { request_id: 1, query: s(""), results: vec![] });
    add("list_recovery_events_full", M::ListRecoveryEvents { limit: 200 });
    add("list_recovery_events_min", M::ListRecoveryEvents { limit: 0 });
    add("clear_recovery_events", M::ClearRecoveryEvents);
    add("recovery_events_full", M::RecoveryEvents { events: vec![RecoveryEvent { at: BIG, sequence: u32::MAX, level: s("warn"), event: s("restore"), session: Some(n()), detail: s(STRESS), code: Some(i32::MIN) }] });
    add("recovery_events_min", M::RecoveryEvents { events: vec![RecoveryEvent { at: 0, sequence: 0, level: s("info"), event: s("start"), session: None, detail: s(""), code: None }] });
    add("recovery_events_empty", M::RecoveryEvents { events: vec![] });
    add("recovery_events_cleared", M::RecoveryEventsCleared);
    add("list_closed", M::ListClosed);
    add("closed_sessions_full", M::ClosedSessions { sessions: vec![ClosedSessionInfo { id: s("c1"), closed_at: BIG, name: n(), cwd: s("/home/example"), kind: s("codex"), title: Some(s(STRESS)), resumable: true }] });
    add("closed_sessions_min", M::ClosedSessions { sessions: vec![ClosedSessionInfo { id: s("c2"), closed_at: 0, name: s("work"), cwd: s("/"), kind: s("shell"), title: None, resumable: false }] });
    add("closed_sessions_empty", M::ClosedSessions { sessions: vec![] });
    add("reopen_closed", M::ReopenClosed { id: s("c1"), name: n() });
    add("forget_closed", M::ForgetClosed { id: s("c1") });
    add("backlog_control", M::Backlog { name: n(), data: vec![0, 1, 127, 128, 255] });
    add("backlog_control_empty", M::Backlog { name: n(), data: vec![] });
    add("watch_sessions", M::WatchSessions);
    add("watch_memory_pressure", M::WatchMemoryPressure { version: 2 });
    add("watch_pi_events", M::WatchPiEvents { version: 1 });
    add("watch_memory_guard", M::WatchMemoryGuard { version: u16::MAX });
    add("pi_bridge_hello", M::PiBridgeHello { name: n() });
    for (label, command) in pi_commands() {
        add(&format!("pi_bridge_command_{label}"), M::PiBridgeCommand { name: n(), command });
    }
    // Object keys come out sorted by byte value, whatever the insertion order.
    add("pi_event_object", M::PiEvent { name: n(), seq: BIG, event: json!({
        "zeta": 1, "alpha": [null, true, false, [], {}], "Beta": {"b": 2, "a": 1},
        "\u{e9}": STRESS, "\u{1f600}": 0, "\u{ffff}": 0, "10": 0, "9": 0, "": ""
    }) });
    add("pi_event_numbers", M::PiEvent { name: n(), seq: 0, event: json!({
        "u64max": u64::MAX, "i64min": i64::MIN, "big": BIG, "zero": 0.0, "negzero": -0.0,
        "one": 1.0, "tenth": 0.1, "third": 1.0 / 3.0, "e-5": 1e-5, "e-6": 1e-6, "e-7": 1e-7,
        "e15": 1e15, "e16": 1e16, "e17": 1e17, "e21": 1e21, "neg": -2.5e-9,
        "max": f64::MAX, "min_positive": f64::MIN_POSITIVE, "denormal": 5e-324
    }) });
    add("pi_event_null", M::PiEvent { name: n(), seq: 1, event: Value::Null });
    add("pi_event_string", M::PiEvent { name: n(), seq: 1, event: json!("text") });
    add("pi_bridge_status_true", M::PiBridgeStatus { name: n(), available: true });
    add("pi_bridge_status_false", M::PiBridgeStatus { name: n(), available: false });
    add("list_sessions_detailed", M::ListSessionsDetailed);
    add("sessions_full", M::Sessions { sessions: vec![session_full()] });
    add("sessions_min", M::Sessions { sessions: vec![session_min()] });
    let mut paused_min = session_min();
    paused_min.paused = Some(pause_min());
    let mut paused_job_min = session_min();
    paused_job_min.paused = Some(PauseInfo { biggest: Some(job_min()), ..pause_min() });
    add("sessions_paused_min", M::Sessions { sessions: vec![paused_min, paused_job_min] });
    add("sessions_empty", M::Sessions { sessions: vec![] });
    add("sessions_changed_full", M::SessionsChanged { added: vec![session_full(), session_min()], removed: vec![n()] });
    add("sessions_changed_min", M::SessionsChanged { added: vec![], removed: vec![] });
    add("activity", M::Activity { name: n() });
    add("memory_stat_full", M::MemoryStat { name: n(), rss_kb: BIG, growing: true });
    add("memory_stat_min", M::MemoryStat { name: n(), rss_kb: 0, growing: false });
    for kind in GUARDS {
        add(&format!("memory_guard_{}", guard_name(&kind)), M::MemoryGuard { kind, name: Some(n()), job: Some(job_full()), limit_kb: 8_388_608, suggested_limit_kb: 16_777_216, at: 1_800_000_000 });
    }
    add("memory_guard_min", M::MemoryGuard { kind: MemoryGuardKind::OutsidePressure, name: None, job: None, limit_kb: 0, suggested_limit_kb: 0, at: 0 });
    add("memory_pressure_full", M::MemoryPressure { level: s("critical"), current_kb: BIG, budget_kb: u64::MAX, blocked: true });
    add("memory_pressure_min", M::MemoryPressure { level: s("normal"), current_kb: 0, budget_kb: 0, blocked: false });
    for level in LEVELS {
        add(&format!("resource_pressure_{}", level_name(&level)), M::ResourcePressure { level, causes: CAUSES.to_vec(), blocked: true });
    }
    for cause in CAUSES {
        add(&format!("resource_pressure_cause_{}", cause_name(&cause)), M::ResourcePressure { level: ResourcePressureLevel::Critical, causes: vec![cause], blocked: false });
    }
    add("resource_pressure_min", M::ResourcePressure { level: ResourcePressureLevel::Normal, causes: vec![], blocked: false });
    add("run_state_ack", M::RunStateAck { name: n(), seq: u64::MAX });
    add("attach_backlog_full", M::AttachBacklog { name: n(), epoch: u64::MAX, end_offset: BIG, full: true });
    add("attach_backlog_delta", M::AttachBacklog { name: n(), epoch: BIG, end_offset: 0, full: false });
    add("set_memory_budget", M::SetMemoryBudget { mb: 8192 });
    add("set_memory_budget_auto", M::SetMemoryBudget { mb: 0 });
    add("get_memory_budget", M::GetMemoryBudget);
    add("budget_applied_full", M::BudgetApplied { mb: 8192, effective_budget_kb: 8_388_608, cgroup_limit_kb: BIG, session_high_kb: 1 });
    add("budget_applied_min", M::BudgetApplied { mb: 0, effective_budget_kb: 0, cgroup_limit_kb: 0, session_high_kb: 0 });
    add("get_capabilities", M::GetCapabilities);
    add("capabilities_full", M::Capabilities { features: supported_features() });
    add("capabilities_empty", M::Capabilities { features: vec![] });
    add("get_memory_details", M::GetMemoryDetails);
    add("memory_details_full", M::MemoryDetails { report: report_full() });
    add("memory_details_min", M::MemoryDetails { report: report_min() });
    add("get_tasks_full", M::GetTasks { request_id: BIG, open: vec![n()], history: true });
    add("get_tasks_min", M::GetTasks { request_id: 0, open: vec![], history: false });
    add("tasks_full", M::Tasks { request_id: u64::MAX, report: tasks_full() });
    add("tasks_min", M::Tasks { request_id: 0, report: tasks_min() });
    add("tasks_sparse", M::Tasks { request_id: 1, report: tasks_sparse() });
    let mut history_empty = tasks_sparse();
    history_empty.panes[0].history = Some(PaneHistory { cpu: vec![], memory_mb: vec![] });
    history_empty.panes[0].main = Some(MainProcess { pid: 1, is_agent: false });
    history_empty.panes[0].processes = Some(vec![]);
    add("tasks_empty_collections", M::Tasks { request_id: 1, report: history_empty });
    for action in SIGNALS {
        add(&format!("task_action_{}", signal_name(&action)), M::TaskAction { request_id: BIG, pane: n(), pid: u32::MAX, start_time: u64::MAX, whole_tree: true, action });
    }
    add("task_action_min", M::TaskAction { request_id: 0, pane: n(), pid: 1, start_time: 0, whole_tree: false, action: TaskSignal::End });
    add("task_action_done_full", M::TaskActionDone { request_id: BIG, reached: u32::MAX, error: Some(s(STRESS)) });
    add("task_action_done_min", M::TaskActionDone { request_id: 0, reached: 0, error: None });
    add("get_usage", M::GetUsage);
    add("refresh_usage", M::RefreshUsage);

    let floats: &[(&str, f64)] = &[
        ("zero", 0.0), ("neg_zero", -0.0), ("one", 1.0), ("whole", 56.0), ("hundred", 100.0),
        ("neg", -1.5), ("fraction", 0.1), ("sum", 0.1 + 0.2), ("third", 100.0 / 3.0),
        ("e_minus_5", 1e-5), ("e_minus_6", 1e-6), ("e_minus_7", 1e-7), ("tiny", 1.25e-300),
        ("denormal", 5e-324), ("min_positive", f64::MIN_POSITIVE), ("e15", 1e15),
        ("e16", 1e16), ("e17", 1e17), ("e21", 1e21), ("e22", 1e22), ("long", 123456789.12345679),
        ("two_pow_53", 9007199254740992.0), ("max", f64::MAX), ("lowest", f64::MIN),
        ("nan", f64::NAN), ("infinity", f64::INFINITY),
    ];
    for (label, value) in floats {
        add(&format!("usage_float_{label}"), M::Usage { providers: vec![ProviderUsage { provider: s("claude"), plan: None, gauges: vec![gauge(*value)], updated: 0, state: s("ok"), detail: None }] });
    }
    add("usage_full", M::Usage { providers: vec![ProviderUsage { provider: s("codex"), plan: Some(s("pro")), gauges: vec![
        Gauge { kind: s("weekly"), label: s("weekly"), percent: 6.0, resets_at: Some(i64::MAX), stale: true },
        Gauge { kind: s("session"), label: s("5h window"), percent: 56.5, resets_at: Some(i64::MIN), stale: false },
    ], updated: BIG, state: s("ok"), detail: Some(s(STRESS)) }] });
    for state in ["unavailable", "needs-auth", "error"] {
        add(&format!("usage_state_{state}"), M::Usage { providers: vec![ProviderUsage { provider: s("grok"), plan: None, gauges: vec![], updated: 0, state: s(state), detail: None }] });
    }
    add("usage_empty", M::Usage { providers: vec![] });
    add("session_list", M::SessionList { names: vec![n(), s(STRESS)] });
    add("session_list_empty", M::SessionList { names: vec![] });
    add("created", M::Created { name: n() });
    add("killed", M::Killed { name: n() });
    add("exit_zero", M::Exit { name: n(), code: 0 });
    add("exit_min", M::Exit { name: n(), code: i32::MIN });
    add("exit_max", M::Exit { name: n(), code: i32::MAX });
    add("error_stress", M::Error { msg: s(STRESS) });
    add("error_all_c0", M::Error { msg: (0u8..=127).map(char::from).collect() });
    out
}

fn binary_cases() -> Vec<(String, Frame)> {
    let all: Vec<u8> = (0u8..=255).collect();
    let payloads: [(&str, Vec<u8>); 4] = [
        ("empty", vec![]),
        ("all_bytes", all),
        ("non_utf8", vec![0xff, 0xfe, 0xc0, 0x80, 0xed, 0xa0, 0x80, 0x1b, b'[', b'm']),
        ("text", b"hello\r\n".to_vec()),
    ];
    let sessions = [
        ("ascii", "amber-1-1-0-ab12"),
        ("multibyte", "s\u{e9}ance-\u{6f22}\u{5b57}-\u{1f600}"),
        ("noname", ""),
    ];
    let mut out = Vec::new();
    for (p, bytes) in &payloads {
        for (n, session) in sessions {
            out.push((format!("data_{p}_{n}"), Frame::Data { session: s(session), bytes: bytes.clone() }));
            out.push((format!("backlog_{p}_{n}"), Frame::Backlog { session: s(session), bytes: bytes.clone() }));
        }
    }
    out
}

// ---------------------------------------------------------------- decoding

fn frame_value(frame: &Frame) -> Value {
    match frame {
        Frame::Control(msg) => json!({
            "outcome": "frame", "kind": "control", "variant": control_name(msg),
            "json": serde_json::to_string(msg).unwrap(),
        }),
        Frame::Data { session, bytes } => json!({
            "outcome": "frame", "kind": "data", "session": session, "payload_hex": hex(bytes),
        }),
        Frame::Backlog { session, bytes } => json!({
            "outcome": "frame", "kind": "backlog", "session": session, "payload_hex": hex(bytes),
        }),
    }
}

/// Pull until the decoder wants more or fails.
fn drain(decoder: &mut Decoder) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        match decoder.next_decoded() {
            Ok(Some(Decoded::Frame(frame))) => out.push(frame_value(&frame)),
            Ok(Some(Decoded::UndecodableControl(e))) => {
                out.push(json!({"outcome": "undecodable-control", "error": e.to_string()}));
            }
            Ok(None) => {
                out.push(json!({"outcome": "needs-more"}));
                return out;
            }
            Err(e) => {
                out.push(json!({"outcome": "hard-error", "error": e.to_string()}));
                return out;
            }
        }
    }
}

fn decode_all(bytes: &[u8]) -> Vec<Value> {
    let mut decoder = Decoder::new();
    decoder.feed(bytes);
    drain(&mut decoder)
}

fn raw(body: &[u8]) -> Vec<u8> {
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

fn control(json: &[u8]) -> Vec<u8> {
    let mut body = vec![0];
    body.extend_from_slice(json);
    raw(&body)
}

fn decode_inputs() -> Vec<(String, Vec<u8>)> {
    let c = |text: &str| control(text.as_bytes());
    let mut out: Vec<(&'static str, Vec<u8>)> = vec![
        // Missing defaulted and optional fields.
        ("legacy_create", c(r#"{"Create":{"name":"a","cwd":"/","kind":"shell"}}"#)),
        ("legacy_attach", c(r#"{"Attach":{"name":"a"}}"#)),
        ("legacy_attach_resume_null", c(r#"{"Attach":{"name":"a","resume":null}}"#)),
        ("legacy_set_title", c(r#"{"SetTitle":{"name":"a"}}"#)),
        ("legacy_title_set", c(r#"{"TitleSet":{"name":"a"}}"#)),
        ("legacy_report_run_state", c(r#"{"ReportRunState":{"name":"a","state":"claude"}}"#)),
        ("legacy_pi_hook", c(r#"{"PiHook":{"name":"a","event":"e","session_id":"i","cwd":"/","pid":2}}"#)),
        ("legacy_set_pane_memory_limit", c(r#"{"SetPaneMemoryLimit":{"name":"a"}}"#)),
        ("legacy_search_scrollback", c(r#"{"SearchScrollback":{"request_id":1,"query":"q"}}"#)),
        ("legacy_list_recovery_events", c(r#"{"ListRecoveryEvents":{}}"#)),
        ("legacy_recovery_event", c(r#"{"RecoveryEvents":{"events":[{"at":1,"level":"info","event":"e","detail":"d"}]}}"#)),
        ("legacy_closed_session", c(r#"{"ClosedSessions":{"sessions":[{"id":"i","closed_at":1,"name":"a","cwd":"/","kind":"shell"}]}}"#)),
        ("legacy_session_info", c(r#"{"Sessions":{"sessions":[{"name":"a","cwd":"/","kind":"shell","alive":true}]}}"#)),
        ("legacy_pause_info", c(r#"{"Sessions":{"sessions":[{"name":"a","cwd":"/","kind":"shell","alive":true,"paused":{"since":5}}]}}"#)),
        ("legacy_job_info", c(r#"{"MemoryGuard":{"kind":"job-killed","job":{"label":"cc"}}}"#)),
        ("legacy_memory_guard", c(r#"{"MemoryGuard":{"kind":"resumed"}}"#)),
        ("legacy_memory_stat", c(r#"{"MemoryStat":{"name":"a"}}"#)),
        ("legacy_memory_pressure", c(r#"{"MemoryPressure":{"level":"critical"}}"#)),
        ("legacy_resource_pressure", c(r#"{"ResourcePressure":{"level":"normal","causes":[]}}"#)),
        ("legacy_budget_applied", c(r#"{"BudgetApplied":{"mb":0}}"#)),
        ("legacy_memory_details", c(r#"{"MemoryDetails":{"report":{"source":"cgroup2"}}}"#)),
        ("legacy_memory_detail_row", c(r#"{"MemoryDetails":{"report":{"source":"cgroup2","sessions":[{"name":"a","source":"cgroup2"}]}}}"#)),
        ("legacy_gauge_and_provider", c(r#"{"Usage":{"providers":[{"provider":"p","state":"ok","gauges":[{"kind":"k","label":"l","percent":50}]},{"provider":"q","state":"error"}]}}"#)),
        ("legacy_get_tasks", c(r#"{"GetTasks":{"request_id":1}}"#)),
        ("legacy_tasks_report", c(r#"{"Tasks":{"request_id":1,"report":{"source":"cgroup2"}}}"#)),
        ("legacy_tasks_nested", c(r#"{"Tasks":{"request_id":1,"report":{"source":"cgroup2","machine":{},"panes":[{"name":"a"},{"name":"b","main":{"pid":1},"history":{},"processes":[{"pid":2,"parent":1,"start_time":3,"name":"n","memory_kb":4}]}],"outside":[{"label":"o","memory_kb":1}]}}}"#)),
        ("legacy_task_action", c(r#"{"TaskAction":{"request_id":1,"pane":"a","pid":2,"start_time":3,"action":"force-end"}}"#)),
        ("legacy_task_action_done", c(r#"{"TaskActionDone":{"request_id":1}}"#)),
        ("legacy_subagent_transcript", c(r#"{"PiBridgeCommand":{"name":"a","command":{"SubagentTranscript":{"requestId":"r","runId":"u"}}}}"#)),
        ("legacy_subagent_control", c(r#"{"PiBridgeCommand":{"name":"a","command":{"SubagentControl":{"requestId":"r","action":"stop","runId":"u"}}}}"#)),
        // Unknown extras and alternative spellings that serde accepts or rejects.
        ("extra_field_variant", c(r#"{"Kill":{"name":"a","future":{"x":1}}}"#)),
        ("extra_field_nested", c(r#"{"Sessions":{"sessions":[{"name":"a","cwd":"/","kind":"shell","alive":true,"future":1}],"more":2}}"#)),
        ("extra_field_pi_command", c(r#"{"PiBridgeCommand":{"name":"a","command":{"UploadFinish":{"requestId":"r","attachmentId":"i","x":1}}}}"#)),
        ("duplicate_key", c(r#"{"Kill":{"name":"first","name":"second"}}"#)),
        ("whitespace_and_escapes", c(" \t\r\n{ \"Kill\" : { \"name\" : \"\\u0041\\/\\ud83d\\ude00\" } } \n")),
        ("unit_variant_object_null", c(r#"{"Hello":null}"#)),
        ("unit_variant_object_map", c(r#"{"Hello":{}}"#)),
        ("struct_variant_as_array", c(r#"{"Resize":["a",80,24]}"#)),
        ("pi_event_key_order", c(r#"{"PiEvent":{"name":"a","seq":1,"event":{"b":1,"a":2,"n":1E3,"m":-0,"h":18446744073709551616,"f":1.50}}}"#)),
        ("epoch_with_plus", c(r#"{"AttachBacklog":{"name":"a","epoch":"+007","end_offset":1,"full":true}}"#)),
        // Unknown future variants are skippable.
        ("future_variant_string", c(r#""FutureThing""#)),
        ("future_variant_object", c(r#"{"FutureThing":{"x":1}}"#)),
        // Everything else is a hard error.
        ("two_key_object", c(r#"{"Hello":null,"Kill":null}"#)),
        ("empty_object", c("{}")),
        ("number_body", c("5")),
        ("null_body", c("null")),
        ("array_body", c(r#"["Hello"]"#)),
        ("wrong_shape_missing_field", c(r#"{"Resize":{"name":"a","cols":80}}"#)),
        ("wrong_shape_type", c(r#"{"Kill":{"name":5}}"#)),
        ("wrong_shape_out_of_range", c(r#"{"Resize":{"name":"a","cols":65536,"rows":1}}"#)),
        ("wrong_shape_string_form", c(r#""Kill""#)),
        ("wrong_shape_null_for_default", c(r#"{"MemoryStat":{"name":"a","rss_kb":null}}"#)),
        ("wrong_shape_unknown_enum_value", c(r#"{"ResourcePressure":{"level":"high","causes":[]}}"#)),
        ("wrong_shape_unknown_pi_command", c(r#"{"PiBridgeCommand":{"name":"a","command":"Future"}}"#)),
        ("wrong_shape_epoch_number", c(r#"{"AttachBacklog":{"name":"a","epoch":1,"end_offset":1,"full":true}}"#)),
        ("wrong_shape_epoch_text", c(r#"{"AttachBacklog":{"name":"a","epoch":"x","end_offset":1,"full":true}}"#)),
        ("invalid_json", c("{\"Kill\":")),
        ("invalid_json_trailing", c("\"Hello\" x")),
        ("invalid_json_empty", c("")),
        ("invalid_json_utf8", control(b"{\"Kill\":{\"name\":\"\xff\"}}")),
        ("invalid_json_bom", control(b"\xef\xbb\xbf\"Hello\"")),
        ("invalid_json_raw_control_char", c("{\"Kill\":{\"name\":\"a\nb\"}}")),
        ("invalid_json_lone_surrogate", c(r#"{"Kill":{"name":"\ud800"}}"#)),
        ("invalid_json_number_range", c(r#"{"PiEvent":{"name":"a","seq":1,"event":1e400}}"#)),
        ("unknown_tag_3", raw(&[3, 1, 2])),
        ("unknown_tag_255", raw(&[255])),
        ("empty_body", raw(&[])),
        ("data_no_name_length", raw(&[1])),
        ("data_half_name_length", raw(&[1, 0])),
        ("data_name_longer_than_body", raw(&[1, 0, 5, b'a', b'b'])),
        ("data_invalid_utf8_name", raw(&[1, 0, 2, 0xff, 0xfe, b'x'])),
        ("data_name_splits_char", raw(&[1, 0, 1, 0xc3, 0xa9])),
        ("backlog_no_name_length", raw(&[2])),
        ("backlog_name_longer_than_body", raw(&[2, 255, 255])),
        ("backlog_invalid_utf8_name", raw(&[2, 0, 1, 0x80])),
        ("length_cap_plus_one", (MAX_FRAME_LEN as u32 + 1).to_be_bytes().to_vec()),
        ("length_u32_max", u32::MAX.to_be_bytes().to_vec()),
        ("length_cap_header_only", (MAX_FRAME_LEN as u32).to_be_bytes().to_vec()),
        ("no_bytes", vec![]),
        ("partial_header", vec![0, 0, 0]),
        ("partial_body", control(br#""Hello""#)[..8].to_vec()),
    ];
    // Streams.
    let hello = control(br#""Hello""#);
    let data = encode(&Frame::Data { session: s("a"), bytes: b"xy".to_vec() });
    out.push(("two_frames", [hello.clone(), data.clone()].concat()));
    out.push(("undecodable_then_frame", [control(br#""FutureThing""#), hello.clone()].concat()));
    out.push(("frame_then_partial", [hello.clone(), data[..5].to_vec()].concat()));
    out.push(("frame_then_bad_tag", [hello, raw(&[9]), data].concat()));
    // Recursion limit: 200 nested arrays.
    let deep = format!(r#"{{"PiEvent":{{"name":"a","seq":1,"event":{}{}}}}}"#, "[".repeat(200), "]".repeat(200));
    out.push(("invalid_json_too_deep", c(&deep)));
    // Float parsing: serde_json is not always correctly rounded.
    out.push(("float_parsing", c(r#"{"Usage":{"providers":[{"provider":"p","state":"ok","gauges":[{"kind":"k","label":"l","percent":1.25e-300},{"kind":"k","label":"l","percent":123456789.12345679},{"kind":"k","label":"l","percent":0.1000000000000000055511151231257827},{"kind":"k","label":"l","percent":-0},{"kind":"k","label":"l","percent":18446744073709551615}]}]}}"#)));
    let mut out: Vec<(String, Vec<u8>)> = out.into_iter().map(|(n, b)| (n.to_string(), b)).collect();
    // A wrong shape for every variant. This pins which names the decoder knows:
    // those give hard-error, any it does not list give undecodable-control.
    for name in CONTROL_ALL {
        out.push((format!("wrong_shape_variant_{name}"), c(&format!(r#"{{"{name}":false}}"#))));
    }
    out
}

// ---------------------------------------------------------------- Pi validation

/// Long strings are written as `{"$repeat": c, "count": n, "tail": t}`.
fn compress(value: Value) -> Value {
    match value {
        Value::String(text) if text.len() > 600 => {
            let first = text.chars().next().unwrap();
            let count = text.chars().take_while(|&c| c == first).count();
            let tail: String = text.chars().skip(count).collect();
            assert!(tail.len() <= 100, "long fixture strings must be one repeated character");
            assert_eq!(first.to_string().repeat(count) + &tail, text);
            json!({"$repeat": first.to_string(), "count": count, "tail": tail})
        }
        Value::Array(items) => Value::Array(items.into_iter().map(compress).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, compress(v))).collect()),
        other => other,
    }
}

fn pi_validation() -> Value {
    let r = || s("req-1");
    let a = || s("att-1");
    let x = |n: usize| "x".repeat(n);
    let mut commands: Vec<(String, PiCommand)> = Vec::new();
    let mut add = |name: &str, command: PiCommand| commands.push((name.to_string(), command));

    add("snapshot", PiCommand::Snapshot);
    add("abort", PiCommand::Abort);

    let prompt = |message: String| PiCommand::Prompt { message, delivery: PiDelivery::Now };
    add("prompt_ok", prompt(s("hi")));
    add("prompt_empty", prompt(s("")));
    add("prompt_ascii_space", prompt(s(" \t\r\n\u{b}\u{c}")));
    add("prompt_unicode_space", prompt(s("\u{85}\u{a0}\u{1680}\u{2000}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}")));
    add("prompt_bom_is_not_space", prompt(s("\u{feff}")));
    add("prompt_zero_width_is_not_space", prompt(s("\u{200b}")));
    add("prompt_control_chars_allowed", prompt(s("a\u{0}b")));
    add("prompt_max_bytes", prompt(x(PI_PROMPT_MAX_BYTES)));
    add("prompt_over_bytes", prompt(x(PI_PROMPT_MAX_BYTES + 1)));
    add("prompt_multibyte_max", prompt("\u{e9}".repeat(PI_PROMPT_MAX_BYTES / 2)));
    add("prompt_multibyte_over", prompt("\u{e9}".repeat(PI_PROMPT_MAX_BYTES / 2) + "x"));

    let with = |request_id: String, message: String, attachments: Vec<String>| {
        PiCommand::PromptWithAttachments { request_id, message, delivery: PiDelivery::Steer, attachments }
    };
    let ids = |n: usize| (0..n).map(|i| format!("a{i}")).collect::<Vec<_>>();
    add("request_id_empty", with(s(""), s("m"), vec![]));
    add("request_id_max", with(x(PI_REQUEST_ID_MAX_BYTES), s("m"), vec![]));
    add("request_id_over", with(x(PI_REQUEST_ID_MAX_BYTES + 1), s("m"), vec![]));
    add("request_id_multibyte_over", with("\u{e9}".repeat(PI_REQUEST_ID_MAX_BYTES / 2 + 1), s("m"), vec![]));
    add("request_id_newline", with(s("a\nb"), s("m"), vec![]));
    add("request_id_del", with(s("a\u{7f}"), s("m"), vec![]));
    add("request_id_c1", with(s("a\u{9f}"), s("m"), vec![]));
    add("request_id_space_allowed", with(s("a b/\u{2028}"), s("m"), vec![]));
    add("request_id_checked_first", with(s(""), s(""), vec![]));
    add("attachments_none_no_text", with(r(), s("  "), vec![]));
    add("attachments_only", with(r(), s(""), vec![a()]));
    add("attachments_prompt_over", with(r(), x(PI_PROMPT_MAX_BYTES + 1), ids(9)));
    add("attachments_max", with(r(), s(""), ids(PI_ATTACHMENTS_PER_PROMPT)));
    add("attachments_over", with(r(), s(""), ids(PI_ATTACHMENTS_PER_PROMPT + 1)));
    add("attachments_duplicate", with(r(), s(""), vec![a(), a()]));
    add("attachment_id_empty", with(r(), s(""), vec![s("")]));
    add("attachment_id_max", with(r(), s(""), vec![x(PI_ATTACHMENT_ID_MAX_BYTES)]));
    add("attachment_id_over", with(r(), s(""), vec![x(PI_ATTACHMENT_ID_MAX_BYTES + 1)]));
    add("attachment_id_control", with(r(), s(""), vec![s("a\tb")]));
    add("attachment_id_dot", with(r(), s(""), vec![s("a.b")]));
    add("attachment_id_non_ascii", with(r(), s(""), vec![s("\u{e9}")]));
    add("attachment_id_all_classes", with(r(), s(""), vec![s("AZaz09-_")]));

    let begin = |filename: String, mime_type: String, size: u64| {
        PiCommand::UploadBegin { request_id: r(), filename, mime_type, size }
    };
    let mime = || s("text/plain");
    add("upload_begin_ok", begin(s("a.txt"), mime(), 0));
    add("filename_empty", begin(s(""), mime(), 1));
    add("filename_max_chars", begin("\u{1f600}".repeat(PI_FILENAME_MAX_CHARS), mime(), 1));
    add("filename_over_chars", begin(x(PI_FILENAME_MAX_CHARS + 1), mime(), 1));
    add("filename_slash", begin(s("a/b"), mime(), 1));
    add("filename_backslash", begin(s("a\\b"), mime(), 1));
    add("filename_control", begin(s("a\u{0}"), mime(), 1));
    add("filename_dotdot_allowed", begin(s(".."), mime(), 1));
    add("mime_empty", begin(s("a"), s(""), 1));
    add("mime_max", begin(s("a"), x(PI_MIME_TYPE_MAX_BYTES), 1));
    add("mime_over", begin(s("a"), x(PI_MIME_TYPE_MAX_BYTES + 1), 1));
    add("mime_control", begin(s("a"), s("a\r"), 1));
    add("size_max", begin(s("a"), mime(), PI_ATTACHMENT_MAX_BYTES));
    add("size_over", begin(s("a"), mime(), PI_ATTACHMENT_MAX_BYTES + 1));

    let chunk = |offset: u64, data: &str| PiCommand::UploadChunk { request_id: r(), attachment_id: a(), offset, data: s(data) };
    add("chunk_ok", chunk(0, "QQ=="));
    add("chunk_offset_max", chunk(PI_ATTACHMENT_MAX_BYTES, "QQ=="));
    add("chunk_offset_over", chunk(PI_ATTACHMENT_MAX_BYTES + 1, "QQ=="));
    add("chunk_offset_checked_before_data", chunk(PI_ATTACHMENT_MAX_BYTES + 1, ""));
    add("chunk_bad_data", chunk(0, "QQ="));

    for (label, cancel) in [("finish", false), ("cancel", true)] {
        let make = |request_id: String, attachment_id: String| {
            if cancel {
                PiCommand::UploadCancel { request_id, attachment_id }
            } else {
                PiCommand::UploadFinish { request_id, attachment_id }
            }
        };
        add(&format!("{label}_ok"), make(r(), a()));
        add(&format!("{label}_bad_request"), make(s(""), a()));
        add(&format!("{label}_bad_attachment"), make(r(), s("a b")));
    }
    add("status_ok", PiCommand::SubagentStatus { request_id: r() });
    add("status_empty_request", PiCommand::SubagentStatus { request_id: s("") });

    let transcript = |run_id: String, index: Option<u32>| PiCommand::SubagentTranscript { request_id: r(), run_id, index };
    add("transcript_ok", transcript(s("run"), None));
    add("run_id_empty", transcript(s(""), None));
    add("run_id_max", transcript(x(PI_SUBAGENT_ID_MAX_BYTES), None));
    add("run_id_over", transcript(x(PI_SUBAGENT_ID_MAX_BYTES + 1), None));
    add("run_id_slash", transcript(s("a/b"), None));
    add("run_id_backslash", transcript(s("a\\b"), None));
    add("run_id_space", transcript(s("a b"), None));
    add("run_id_nbsp", transcript(s("a\u{a0}b"), None));
    add("run_id_control", transcript(s("a\n"), None));
    add("index_max", transcript(s("run"), Some(PI_SUBAGENT_INDEX_MAX)));
    add("index_over", transcript(s("run"), Some(PI_SUBAGENT_INDEX_MAX + 1)));

    let ctl = |action, child_id: Option<String>, index: Option<u32>, message: Option<String>| {
        PiCommand::SubagentControl { request_id: r(), action, run_id: s("run"), child_id, index, message }
    };
    add("control_child_id", ctl(PiSubagentAction::Stop, Some(s("c")), None, None));
    add("control_index", ctl(PiSubagentAction::Stop, None, Some(0), None));
    for action in ACTIONS {
        let n = action_name(&action);
        add(&format!("control_{n}_no_message"), ctl(action, None, None, None));
        add(&format!("control_{n}_message"), ctl(action, None, None, Some(s("go"))));
        add(&format!("control_{n}_blank_message"), ctl(action, None, None, Some(s(" "))));
    }
    add("control_message_max", ctl(PiSubagentAction::Steer, None, None, Some(x(PI_PROMPT_MAX_BYTES))));
    add("control_message_over", ctl(PiSubagentAction::Resume, None, None, Some(x(PI_PROMPT_MAX_BYTES + 1))));

    for level in ["off", "minimal", "low", "medium", "high", "xhigh", "max", "", "High", "ultra"] {
        add(&format!("thinking_{}", if level.is_empty() { "empty" } else { level }), PiCommand::SetThinkingLevel { level: s(level) });
    }

    let command_cases: Vec<Value> = commands
        .iter()
        .map(|(name, command)| {
            let error = validate_pi_command(command).err().map(|e| e.to_string());
            json!({
                "name": name,
                "command": compress(serde_json::to_value(command).unwrap()),
                "ok": error.is_none(),
                "error": error,
            })
        })
        .collect();

    // 48 KiB is a multiple of 3, so the largest chunk needs no padding.
    let max = PI_UPLOAD_CHUNK_MAX_ENCODED_BYTES;
    let chunks: Vec<(&str, String)> = vec![
        ("one_byte", s("QQ==")),
        ("two_bytes", s("QUI=")),
        ("three_bytes", s("QUJD")),
        ("full_alphabet", s("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/")),
        ("empty", s("")),
        ("length_not_multiple_of_4", s("QUJDRA")),
        ("padding_three", s("Q===")),
        ("padding_four", s("====")),
        ("padding_inside", s("QQ==QUJD")),
        ("padding_third_only", s("QU=J")),
        ("noncanonical_two_pad", s("QR==")),
        ("noncanonical_one_pad", s("QUJ=")),
        ("url_alphabet", s("ab-_")),
        ("whitespace", s("QU D")),
        ("newline", s("QUJD\nQUJ")),
        ("non_ascii", s("QU\u{e9}")),
        ("decoded_max", "A".repeat(max)),
        ("decoded_max_one_pad", "A".repeat(max - 4) + "AAA="),
        ("encoded_over", "A".repeat(max + 4)),
    ];
    let chunk_cases: Vec<Value> = chunks
        .into_iter()
        .map(|(name, input)| {
            let (ok, error, len, decoded) = match decode_pi_upload_chunk(&input) {
                // Long outputs here are all zero bytes: length says enough.
                Ok(bytes) if bytes.len() > 600 => {
                    assert!(bytes.iter().all(|&b| b == 0));
                    (true, None, Some(bytes.len()), json!({"$repeat_byte": 0, "count": bytes.len()}))
                }
                Ok(bytes) => (true, None, Some(bytes.len()), json!(hex(&bytes))),
                Err(e) => (false, Some(e.to_string()), None, Value::Null),
            };
            json!({
                "name": name, "input": compress(Value::String(input)), "ok": ok, "error": error,
                "decoded_len": len, "decoded_hex": decoded,
            })
        })
        .collect();

    json!({
        "format": "Any string may be written as {\"$repeat\": c, \"count\": n, \"tail\": t}, meaning c n times then t. command is the serde JSON of PiCommand.",
        "validate_pi_command": command_cases,
        "decode_pi_upload_chunk": chunk_cases,
    })
}

// ---------------------------------------------------------------- the fixtures

const README: &str = r#"# Wire protocol fixtures

Generated by crates/amber-core/tests/golden_proto.rs. Do not edit by hand.

A frame is `u32 big-endian body length` followed by the body. The length does
not count itself and may be at most 67108864 (64 MiB). The first body byte is
the tag:

- 0 control: the rest is UTF-8 JSON. A unit variant is the string "Name", any
  other is the object {"Name": {...}}.
- 1 data, 2 backlog: `u16 big-endian name length`, the UTF-8 session name, then
  raw terminal bytes to the end of the body.

## index.json (what the encoder writes)

One entry per file in frames/, each holding exactly one frame. `kind` is
control, data or backlog. `json` is the exact control JSON text (key order and
escaping included). `session` and `payload_hex` describe data and backlog
frames. `expect` is what decoding the file gives, as in decode.json, with
`error` when it is not a frame. `reencoded_json`, when present, is what the
oracle writes after decoding the frame: it differs from `json` because float
parsing is not always correctly rounded.

## decode.json (what the decoder accepts)

See its `format` field. Outcomes are frame, needs-more, undecodable-control
(the frame is skipped and decoding goes on) and hard-error (the connection is
unusable). `error` texts are the oracle's. A control frame's `json` is the
message re-encoded, not the input bytes.

## pi_validation.json

Inputs and results of the Pi command validator and upload chunk decoder; see
its `format` field.
"#;

fn build() -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut index = Vec::new();
    let mut names = BTreeSet::new();

    let mut seen_control = BTreeSet::new();
    let mut seen_pi = BTreeSet::new();
    let cases = control_cases()
        .into_iter()
        .map(|(n, m)| (n, Frame::Control(m)))
        .chain(binary_cases());
    for (name, frame) in cases {
        assert!(names.insert(name.to_lowercase()), "duplicate fixture name {name}");
        let bytes = encode(&frame);
        let file = format!("frames/{name}.bin");
        let (kind, variant, json_text, session, payload) = match &frame {
            Frame::Control(msg) => {
                seen_control.insert(control_name(msg));
                if let ControlMsg::PiBridgeCommand { command, .. } = msg {
                    seen_pi.insert(pi_command_name(command));
                }
                let text = String::from_utf8(bytes[5..].to_vec()).unwrap();
                ("control", control_name(msg), Some(text), None, None)
            }
            Frame::Data { session, bytes } => ("data", "Data", None, Some(session.clone()), Some(hex(bytes))),
            Frame::Backlog { session, bytes } => ("backlog", "Backlog", None, Some(session.clone()), Some(hex(bytes))),
        };
        let mut entry = json!({
            "name": name, "file": file, "kind": kind, "variant": variant, "json": json_text,
            "session": session, "payload_hex": payload,
        });
        // What decoding these bytes gives back.
        let outcome = decode_all(&bytes).remove(0);
        entry["expect"] = outcome["outcome"].clone();
        if outcome["outcome"] != "frame" {
            entry["error"] = outcome["error"].clone();
        } else {
            let mut decoder = Decoder::new();
            decoder.feed(&bytes);
            let back = decoder.next_frame().unwrap().unwrap();
            if back != frame || encode(&back) != bytes {
                entry["reencoded_json"] = outcome["json"].clone();
            }
        }
        index.push(entry);
        files.insert(file, bytes);
    }
    for name in CONTROL_ALL {
        assert!(seen_control.contains(name), "no fixture for ControlMsg::{name}");
    }
    for name in PI_COMMAND_ALL {
        assert!(seen_pi.contains(name), "no fixture for PiCommand::{name}");
    }
    // The nested enum value lists must stay complete.
    assert_eq!(PAUSES.map(|v| pause_name(&v)), PAUSE_ALL);
    assert_eq!(GUARDS.map(|v| guard_name(&v)), GUARD_ALL);
    assert_eq!(LEVELS.map(|v| level_name(&v)), LEVEL_ALL);
    assert_eq!(CAUSES.map(|v| cause_name(&v)), CAUSE_ALL);
    assert_eq!(DELIVERIES.map(|v| delivery_name(&v)), DELIVERY_ALL);
    assert_eq!(ACTIONS.map(|v| action_name(&v)), ACTION_ALL);
    assert_eq!(SIGNALS.map(|v| signal_name(&v)), SIGNAL_ALL);
    files.insert("index.json".into(), pretty(&Value::Array(index)));

    let mut decode = Vec::new();
    let mut names = BTreeSet::new();
    for (name, bytes) in decode_inputs() {
        assert!(names.insert(name.to_lowercase()), "duplicate decode case {name}");
        let file = format!("decode/{name}.bin");
        decode.push(json!({"name": name, "file": file, "feed": "whole", "outcomes": decode_all(&bytes)}));
        files.insert(file, bytes);
    }

    // One frame split at every byte boundary.
    let split = encode(&Frame::Data { session: s("s\u{e9}"), bytes: vec![0, 255, 10] });
    let expected = decode_all(&split);
    for at in 0..=split.len() {
        let mut decoder = Decoder::new();
        decoder.feed(&split[..at]);
        let first = drain(&mut decoder);
        if at < split.len() {
            assert_eq!(first, [json!({"outcome": "needs-more"})], "split at {at}");
            decoder.feed(&split[at..]);
            assert_eq!(drain(&mut decoder), expected, "split at {at}");
        } else {
            assert_eq!(first, expected);
        }
    }
    decode.push(json!({"name": "split_every_boundary", "file": "decode/split_every_boundary.bin", "feed": "split-every-boundary", "outcomes": expected}));
    files.insert("decode/split_every_boundary.bin".into(), split);

    // A body of exactly the cap is accepted. Described, not stored.
    let name = b"cap";
    let mut big = (MAX_FRAME_LEN as u32).to_be_bytes().to_vec();
    big.push(1);
    big.extend_from_slice(&(name.len() as u16).to_be_bytes());
    big.extend_from_slice(name);
    let prefix = hex(&big);
    let fill = MAX_FRAME_LEN - 1 - 2 - name.len();
    big.resize(4 + MAX_FRAME_LEN, 0);
    let mut decoder = Decoder::new();
    decoder.feed(&big);
    drop(big);
    match decoder.next_frame().unwrap().unwrap() {
        Frame::Data { session, bytes } => {
            assert_eq!((session.as_str(), bytes.len()), ("cap", fill));
            assert!(bytes.iter().all(|&b| b == 0));
        }
        other => panic!("unexpected {other:?}"),
    }
    decode.push(json!({
        "name": "length_exactly_cap", "file": null, "feed": "synthesized",
        "input": {"prefix_hex": prefix, "fill_byte": 0, "fill_count": fill},
        "outcomes": [
            {"outcome": "frame", "kind": "data", "session": "cap", "payload_fill_byte": 0, "payload_len": fill},
            {"outcome": "needs-more"},
        ],
    }));

    files.insert("decode.json".into(), pretty(&json!({
        "format": "Feed the input to a fresh decoder and pull until needs-more or hard-error; outcomes lists every result in order. feed=split-every-boundary: for each k from 0 to the length, feed the first k bytes, then the rest; a proper prefix gives only needs-more. The strict client decoder (next_frame) turns undecodable-control into an error with the same text.",
        "max_frame_len": MAX_FRAME_LEN,
        "cases": decode,
    })));
    files.insert("pi_validation.json".into(), pretty(&pi_validation()));
    files.insert("README.md".into(), README.as_bytes().to_vec());
    // Keep checkouts byte-exact on Windows.
    files.insert(".gitattributes".into(), b"* -text\n".to_vec());
    files
}

fn on_disk(root: &Path, dir: &str, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(root.join(dir)) else { return };
    for entry in entries {
        let entry = entry.unwrap();
        let name = format!("{dir}{}", entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            on_disk(root, &format!("{name}/"), out);
        } else {
            out.insert(name);
        }
    }
}

#[test]
fn golden_proto_fixtures() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../blood/fixtures/proto");
    let files = build();
    let total: usize = files.values().map(Vec::len).sum();
    assert!(total < 1_000_000, "fixtures are {total} bytes");

    let mut present = BTreeSet::new();
    on_disk(&root, "", &mut present);
    let stale: Vec<&String> = present.iter().filter(|p| !files.contains_key(*p)).collect();

    if std::env::var_os("AMBER_BLESS").is_some_and(|v| v == "1") {
        for path in stale {
            fs::remove_file(root.join(path)).unwrap();
        }
        for (path, bytes) in &files {
            let target = root.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, bytes).unwrap();
        }
        eprintln!("wrote {} files, {total} bytes", files.len());
        return;
    }

    let mut wrong: Vec<String> = stale.iter().map(|p| format!("{p}: not generated")).collect();
    for (path, bytes) in &files {
        match fs::read(root.join(path)) {
            Err(e) => wrong.push(format!("{path}: {e}")),
            Ok(found) if found != *bytes => {
                let at = found.iter().zip(bytes).position(|(a, b)| a != b).unwrap_or(found.len().min(bytes.len()));
                wrong.push(format!("{path}: differs at byte {at} (disk {} bytes, code {} bytes)", found.len(), bytes.len()));
            }
            Ok(_) => {}
        }
    }
    assert!(wrong.is_empty(), "{} fixtures differ; run with AMBER_BLESS=1 if intended:\n{}", wrong.len(), wrong.join("\n"));
}
