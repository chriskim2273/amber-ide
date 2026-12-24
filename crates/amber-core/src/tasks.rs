//! What the task manager reports about panes and their processes, and what a
//! client can ask to be done to one of them.
//!
//! Program names, script file names and folders only. Arguments, environment
//! values and command lines can hold passwords and are never part of a report.
//! A value that could not be measured is absent, never 0.

use serde::{Deserialize, Serialize};

/// Numbers come from each pane's control group.
pub const TASKS_SOURCE_CGROUP2: &str = "cgroup2";
/// Numbers are sums over the processes below each pane's own process.
pub const TASKS_SOURCE_PROCESS_TREE: &str = "process-tree";
/// This system can't list processes.
pub const TASKS_SOURCE_UNAVAILABLE: &str = "unavailable";

/// CPU values are thousandths. 1000 is one core fully busy for a pane or a
/// process, and all cores busy for the machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TasksReport {
    #[serde(default)]
    pub sampled_at_ms: u64,
    pub source: String,
    #[serde(default)]
    pub machine: MachineLoad,
    #[serde(default)]
    pub panes: Vec<PaneTasks>,
    /// Other apps on this machine. They are shown, never touched.
    #[serde(default)]
    pub outside: Vec<OutsideLoad>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineLoad {
    #[serde(default)]
    pub cores: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_kb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_kb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_total_kb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_free_kb: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTasks {
    pub name: String,
    #[serde(default)]
    pub slot: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
    /// What the pane can't give back: without cached files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_kb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_kb: Option<u64>,
    #[serde(default)]
    pub process_count: u32,
    #[serde(default)]
    pub paused_count: u32,
    #[serde(default)]
    pub left_behind_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<MainProcess>,
    /// Only when the client asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<PaneHistory>,
    /// Only for panes the client has opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processes: Option<Vec<TaskProcess>>,
    /// How many of the smallest processes are missing from `processes`.
    #[serde(default)]
    pub not_listed: u32,
}

/// The agent or the shell of a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainProcess {
    pub pid: u32,
    /// Amber starts it again when it ends.
    #[serde(default)]
    pub is_agent: bool,
}

/// Oldest first, one point every five seconds. Both have the same length.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneHistory {
    #[serde(default)]
    pub cpu: Vec<u32>,
    #[serde(default)]
    pub memory_mb: Vec<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProcess {
    pub pid: u32,
    pub parent: u32,
    /// Tells this process apart from a later one with the same number.
    pub start_time: u64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// TCP ports it listens on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
    pub memory_kb: u64,
    #[serde(default)]
    pub paused: bool,
    /// Neither the pane's shell nor its agent is above it any more.
    #[serde(default)]
    pub left_behind: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideLoad {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
    pub memory_kb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskSignal {
    /// Like Ctrl-C.
    Interrupt,
    Pause,
    Continue,
    /// Asks the process to finish.
    End,
    /// Ends it at once. Unsaved work is lost.
    ForceEnd,
}
