//! Decisions of the task manager that need nothing but a list of processes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use amber_core::tasks::{MainProcess, PaneHistory, TaskProcess};

use crate::pane_jobs::{self, JobProcess};
use crate::proc_facts::ProcSample;

/// Five minutes at one point every five seconds.
const HISTORY_POINTS: usize = 60;

/// The shell or the agent a pane exists for. `amber run` isn't one of the
/// `members`, so an agent it started is recognised by its parent.
pub fn main_process(session_pid: u32, members: &[ProcSample]) -> Option<MainProcess> {
    if members.iter().any(|m| m.pid == session_pid) {
        return Some(MainProcess { pid: session_pid, is_agent: false });
    }
    let jobs: Vec<JobProcess> = members.iter().map(JobProcess::from).collect();
    pane_jobs::supervised_agent(session_pid, &jobs)
        .map(|agent| MainProcess { pid: agent.pid, is_agent: true })
}

/// Processes that lost the shell or agent above them. Only the top of each
/// tree: what it started is shown below it.
pub fn left_behind(session_pid: u32, members: &[ProcSample]) -> HashSet<u32> {
    let pids: HashSet<u32> = members.iter().map(|m| m.pid).collect();
    members
        .iter()
        .filter(|m| m.pid != session_pid && m.ppid != session_pid && !pids.contains(&m.ppid))
        .map(|m| m.pid)
        .collect()
}

/// Thousandths of one core. `None` when the counter started over.
pub fn cpu_share(before: u64, now: u64, units_per_second: u64, elapsed: Duration) -> Option<u32> {
    let used = u128::from(now.checked_sub(before)?);
    let available = u128::from(units_per_second) * elapsed.as_micros();
    let share = (used * 1_000_000_000).checked_div(available)?;
    Some(u32::try_from(share).unwrap_or(u32::MAX))
}

/// A process with everything it started, itself first and parents before their
/// children, as `(pid, start_time)`.
pub fn tree(root: (u32, u64), members: &[ProcSample]) -> Vec<(u32, u64)> {
    let mut children: HashMap<u32, Vec<&ProcSample>> = HashMap::new();
    for member in members {
        children.entry(member.ppid).or_default().push(member);
    }
    let mut seen = HashSet::from([root.0]);
    let mut found = vec![root];
    let mut next = 0;
    while let Some(&(parent, _)) = found.get(next) {
        next += 1;
        for child in children.get(&parent).into_iter().flatten() {
            if seen.insert(child.pid) {
                found.push((child.pid, child.start_time));
            }
        }
    }
    found
}

/// At most `limit` processes, largest first, and how many are missing. The
/// main process is always among them.
pub fn largest(
    mut processes: Vec<TaskProcess>,
    main: Option<u32>,
    limit: usize,
) -> (Vec<TaskProcess>, u32) {
    processes.sort_by_key(|p| (Some(p.pid) != main, std::cmp::Reverse(p.memory_kb), p.pid));
    let missing = processes.len().saturating_sub(limit);
    processes.truncate(limit);
    (processes, missing as u32)
}

/// The last five minutes of one pane.
#[derive(Default)]
pub struct History {
    epoch: u64,
    cpu: VecDeque<u32>,
    memory_mb: VecDeque<u32>,
}

impl History {
    /// `epoch` tells apart two panes that had the same slot one after another.
    pub fn push(&mut self, epoch: u64, cpu: u32, memory_mb: u32) {
        if self.epoch != epoch {
            *self = Self { epoch, ..Self::default() };
        }
        if self.cpu.len() == HISTORY_POINTS {
            self.cpu.pop_front();
            self.memory_mb.pop_front();
        }
        self.cpu.push_back(cpu);
        self.memory_mb.push_back(memory_mb);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn points(&self) -> PaneHistory {
        PaneHistory {
            cpu: self.cpu.iter().copied().collect(),
            memory_mb: self.memory_mb.iter().copied().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, ppid: u32, name: &str) -> ProcSample {
        ProcSample {
            pid,
            ppid,
            start_time: u64::from(pid) * 10,
            name: name.into(),
            rss_kb: 1,
            cpu_ticks: 0,
            paused: false,
            group: pid,
            in_background: false,
        }
    }

    fn task(pid: u32, memory_kb: u64) -> TaskProcess {
        TaskProcess { pid, memory_kb, ..TaskProcess::default() }
    }

    #[test]
    fn a_shell_pane_is_about_its_shell_even_with_an_agent_in_it() {
        let members = [p(20, 100, "bash"), p(21, 20, "claude")];
        assert_eq!(main_process(20, &members), Some(MainProcess { pid: 20, is_agent: false }));
    }

    #[test]
    fn an_agent_pane_is_about_the_agent_amber_started() {
        // 100 is `amber run`, which isn't a member.
        let members = [p(10, 100, "claude"), p(11, 10, "bash"), p(12, 1, "node")];
        assert_eq!(main_process(100, &members), Some(MainProcess { pid: 10, is_agent: true }));
        assert_eq!(main_process(999, &members), None);
        assert_eq!(main_process(100, &[]), None);
    }

    #[test]
    fn an_agent_behind_a_wrapper_script_is_the_main_process() {
        let members = [p(10, 100, "node"), p(11, 10, "codex"), p(12, 11, "bash")];
        assert_eq!(main_process(100, &members), Some(MainProcess { pid: 11, is_agent: true }));
    }

    #[test]
    fn only_the_top_of_a_tree_without_a_parent_is_left_behind() {
        let members = [
            p(20, 100, "bash"),
            p(21, 20, "npm"),
            p(30, 1, "chromium"),
            p(31, 30, "chromium"),
            p(32, 31, "chromium"),
        ];
        assert_eq!(left_behind(20, &members), HashSet::from([30]));
        // In an agent pane the agent's parent is `amber run`, outside the pane.
        let members = [p(10, 100, "claude"), p(11, 10, "bash"), p(12, 1, "node")];
        assert_eq!(left_behind(100, &members), HashSet::from([12]));
        assert_eq!(left_behind(100, &[]), HashSet::new());
    }

    #[test]
    fn cpu_is_a_share_of_one_core() {
        let second = Duration::from_secs(1);
        assert_eq!(cpu_share(100, 150, 100, second), Some(500));
        assert_eq!(cpu_share(0, 8_000_000, 1_000_000, Duration::from_secs(4)), Some(2000));
        assert_eq!(cpu_share(100, 100, 100, second), Some(0));
        assert_eq!(cpu_share(150, 100, 100, second), None, "the counter started over");
        assert_eq!(cpu_share(100, 150, 100, Duration::ZERO), None);
        assert_eq!(cpu_share(0, u64::MAX, 1, second), Some(u32::MAX));
    }

    #[test]
    fn a_tree_lists_parents_before_children_and_ends() {
        let members = [p(3, 2, "c"), p(2, 1, "b"), p(1, 0, "a"), p(4, 1, "d"), p(9, 0, "other")];
        let tree = |pid| -> Vec<u32> {
            super::tree((pid, u64::from(pid) * 10), &members).into_iter().map(|(pid, _)| pid).collect()
        };
        let all = tree(1);
        assert_eq!(all[0], 1);
        assert_eq!(all.iter().copied().collect::<HashSet<_>>(), HashSet::from([1, 2, 3, 4]));
        assert!(all.iter().position(|&p| p == 2) < all.iter().position(|&p| p == 3));
        assert_eq!(tree(3), [3]);
        // The root counts even if it isn't listed any more: its handle decides.
        assert_eq!(super::tree((77, 5), &members), [(77, 5)]);

        let circle = [p(1, 2, "a"), p(2, 1, "b")];
        assert_eq!(super::tree((1, 10), &circle), [(1, 10), (2, 20)]);
    }

    #[test]
    fn the_smallest_processes_are_dropped_but_never_the_main_one() {
        let processes: Vec<TaskProcess> = (1..=700).map(|pid| task(pid, u64::from(pid))).collect();
        let (kept, missing) = largest(processes.clone(), Some(1), 500);
        assert_eq!((kept.len(), missing), (500, 200));
        assert!(kept.iter().any(|p| p.pid == 1), "the main process stays");
        assert!(kept.iter().any(|p| p.pid == 700));
        assert!(!kept.iter().any(|p| p.pid == 200), "one of the smallest");

        let (kept, missing) = largest(processes[..3].to_vec(), None, 500);
        assert_eq!((kept.len(), missing), (3, 0));
    }

    #[test]
    fn history_keeps_five_minutes_and_starts_over_for_a_new_pane() {
        let mut history = History::default();
        for point in 0..61 {
            history.push(7, point, 100 + point);
        }
        let points = history.points();
        assert_eq!((points.cpu.len(), points.memory_mb.len()), (60, 60));
        assert_eq!((points.cpu[0], points.cpu[59]), (1, 60));
        assert_eq!(points.memory_mb[59], 160);

        history.push(8, 5, 6);
        assert_eq!(history.points(), PaneHistory { cpu: vec![5], memory_mb: vec![6] });
    }
}
