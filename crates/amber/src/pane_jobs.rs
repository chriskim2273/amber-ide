//! What runs inside a pane: which process is the agent (or the shell), and
//! which job uses the most memory. Pure except for [`sample`].
//!
//! Only program names are ever read, never arguments or environments: those
//! can hold passwords and end up in notifications and logs.

use std::collections::{HashMap, HashSet};

use amber_core::proto::JobInfo;

use crate::procinfo::{ProcEntry, ProcessIndex};

/// Trees smaller than this are ordinary helpers, not worth stopping.
const MIN_JOB_KB: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobProcess {
    pub pid: u32,
    pub ppid: u32,
    /// Together with `pid` this names one process for good: ids are reused.
    pub start_time: u64,
    pub comm: String,
    pub rss_kb: u64,
}

/// A job as the user sees it: one command and everything it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobTree {
    pub label: String,
    pub rss_kb: u64,
    pub pids: Vec<(u32, u64)>,
}

/// Kill every process of a job at once. An id that belongs to another process
/// by now is left alone.
pub fn stop(job: &JobTree) {
    for &(pid, start_time) in &job.pids {
        if crate::procinfo::process_start_time(pid) != Some(start_time) {
            continue;
        }
        #[cfg(unix)]
        // Safety: kill(2) with the id of a process that exists.
        unsafe {
            nix::libc::kill(pid as nix::libc::pid_t, nix::libc::SIGKILL);
        }
    }
}

/// The job with everything its processes have started by now.
pub fn with_new_children(mut job: JobTree, members: &[JobProcess]) -> JobTree {
    let id = |m: &JobProcess| (m.pid, m.start_time);
    let mut parents: Vec<u32> =
        members.iter().filter(|m| job.pids.contains(&id(m))).map(|m| m.pid).collect();
    while let Some(parent) = parents.pop() {
        for child in members.iter().filter(|m| m.ppid == parent) {
            if !job.pids.contains(&id(child)) {
                job.pids.push(id(child));
                parents.push(child.pid);
            }
        }
    }
    job
}

/// Look up processes by id. Ones that ended, or are ending, are left out.
#[cfg(target_os = "linux")]
pub fn sample(pids: &[u32]) -> Vec<JobProcess> {
    pids.iter().filter_map(|&pid| sample_one(pid)).collect()
}

#[cfg(not(target_os = "linux"))]
pub fn sample(_pids: &[u32]) -> Vec<JobProcess> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn sample_one(pid: u32) -> Option<JobProcess> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name is in brackets and may itself contain brackets and spaces.
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let mut comm = stat.get(open + 1..close)?.to_string();
    let mut fields = stat[close + 1..].split_whitespace().skip(1);
    let ppid = fields.next()?.parse().ok()?;
    let start_time = fields.nth(17)?.parse().ok()?;
    // Resident pages. `smaps_rollup` is exact but far too slow every second.
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    if pages == 0 {
        return None; // Already dying, or dead and not collected yet.
    }
    // Safety: sysconf only reads a constant.
    let page_kb = match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        bytes if bytes > 0 => bytes as u64 / 1024,
        _ => 4,
    };
    // Node names its main thread, so the process looks like "MainThread".
    if comm == "MainThread" {
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            if let Some(name) = exe.file_name() {
                comm = name.to_string_lossy().trim_end_matches(" (deleted)").to_string();
            }
        }
    }
    Some(JobProcess { pid, ppid, start_time, comm, rss_kb: pages * page_kb })
}

/// Which job was killed, judging by who is gone since the last look. Linux
/// doesn't tell ordinary users, so this is only certain when exactly one
/// process of real size disappeared.
pub fn killed_job(before: &[JobProcess], after: &[JobProcess], kills: u64) -> JobInfo {
    let missing: Vec<&JobProcess> = before
        .iter()
        .filter(|b| !after.iter().any(|a| (a.pid, a.start_time) == (b.pid, b.start_time)))
        .collect();
    match missing.iter().max_by_key(|m| m.rss_kb) {
        Some(job) => JobInfo {
            label: job.comm.clone(),
            rss_kb: job.rss_kb,
            certain: kills == 1 && missing.len() == 1 && job.rss_kb >= MIN_JOB_KB,
        },
        None => JobInfo { label: "a job".into(), rss_kb: 0, certain: false },
    }
}

fn is_agent(comm: &str) -> bool {
    crate::manager::AGENT_PROCESS_NAMES.contains(&comm) || crate::muse::is_muse_process(comm)
}

/// The process a pane exists for, which must outlive its jobs.
///
/// In an agent pane that is the agent `amber run` started. In a shell pane it
/// is the shell, or the agent the user started in it.
pub fn principal_pid(session_pid: u32, members: &[JobProcess]) -> Option<u32> {
    if members.iter().any(|m| m.pid == session_pid) {
        return Some(agent_below(session_pid, members).unwrap_or(session_pid));
    }
    supervised_agent(session_pid, members).map(|agent| agent.pid)
}

/// The agent `amber run` started, which it will start again if it dies.
/// `None` in a shell pane.
///
/// `amber run` itself lives outside the workload. A process whose parent is
/// elsewhere for any other reason lost its parent: it's a job, not the agent.
pub fn supervised_agent(session_pid: u32, members: &[JobProcess]) -> Option<&JobProcess> {
    if members.iter().any(|m| m.pid == session_pid) {
        return None;
    }
    let child = members.iter().find(|m| m.ppid == session_pid)?;
    if is_agent(&child.comm) {
        return Some(child);
    }
    // Some agents are installed as a small script that starts the real one.
    let agent = agent_below(child.pid, members);
    members.iter().find(|m| Some(m.pid) == agent).or(Some(child))
}

fn agent_below(pid: u32, members: &[JobProcess]) -> Option<u32> {
    let table: Vec<ProcEntry> = members
        .iter()
        .map(|m| ProcEntry { pid: m.pid, ppid: m.ppid, comm: m.comm.clone(), rss_kb: m.rss_kb })
        .collect();
    ProcessIndex::new(&table).nearest_matching_descendant(pid, is_agent).map(|(pid, _)| pid)
}

/// The principal and whatever it runs under inside the pane, such as the shell
/// an agent was started from. Ending any of these ends the principal.
fn core_pids(principal: u32, members: &[JobProcess]) -> HashSet<u32> {
    let parents: HashMap<u32, u32> = members.iter().map(|m| (m.pid, m.ppid)).collect();
    let mut core = HashSet::from([principal]);
    let mut current = principal;
    while let Some(&parent) = parents.get(&current) {
        if !parents.contains_key(&parent) || !core.insert(parent) {
            break;
        }
        current = parent;
    }
    core
}

/// Every process in the pane that isn't the principal or above it.
pub fn jobs(principal: u32, members: &[JobProcess]) -> impl Iterator<Item = &JobProcess> {
    let core = core_pids(principal, members);
    members.iter().filter(move |m| !core.contains(&m.pid))
}

/// The job using the most memory, as a whole tree, named after its largest
/// process. `None` when nothing is big enough to be worth stopping.
pub fn biggest_job(principal: u32, members: &[JobProcess]) -> Option<JobTree> {
    let parents: HashMap<u32, u32> = jobs(principal, members).map(|m| (m.pid, m.ppid)).collect();
    // A tree starts where the parent is not itself a job.
    let root_of = |pid: u32| {
        let mut seen = HashSet::from([pid]);
        let mut current = pid;
        while let Some(&parent) = parents.get(&current) {
            if !parents.contains_key(&parent) {
                return Some(current);
            }
            if !seen.insert(parent) {
                return None;
            }
            current = parent;
        }
        None
    };
    let mut trees: HashMap<u32, Vec<&JobProcess>> = HashMap::new();
    for job in jobs(principal, members) {
        if let Some(root) = root_of(job.pid) {
            trees.entry(root).or_default().push(job);
        }
    }
    trees
        .into_values()
        .filter_map(|tree| {
            Some(JobTree {
                label: tree.iter().max_by_key(|m| m.rss_kb)?.comm.clone(),
                rss_kb: tree.iter().map(|m| m.rss_kb).sum(),
                pids: tree.iter().map(|m| (m.pid, m.start_time)).collect(),
            })
        })
        .filter(|tree| tree.rss_kb >= MIN_JOB_KB)
        .max_by_key(|tree| tree.rss_kb)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024;

    fn p(pid: u32, ppid: u32, comm: &str, rss_kb: u64) -> JobProcess {
        JobProcess { pid, ppid, start_time: u64::from(pid) * 10, comm: comm.into(), rss_kb }
    }

    #[test]
    fn the_agent_is_the_supervisors_child() {
        // 100 is `amber run`, which lives outside the workload.
        let members = [p(11, 1, "node", 9), p(10, 100, "claude", 5), p(12, 10, "bash", 1)];
        assert_eq!(principal_pid(100, &members), Some(10));
        assert_eq!(principal_pid(999, &members), None);
        assert_eq!(principal_pid(100, &[]), None);
    }

    #[test]
    fn a_shell_pane_is_its_own_principal() {
        let members = [p(20, 100, "bash", 5), p(21, 20, "cargo", 900)];
        assert_eq!(principal_pid(20, &members), Some(20));
    }

    #[test]
    fn an_agent_started_by_hand_is_protected_like_a_supervised_one() {
        let members = [
            p(20, 100, "bash", 5),
            p(21, 20, "claude", 700 * MIB),
            p(22, 21, "node (vitest)", 5000 * MIB),
            p(23, 20, "make", 300 * MIB),
        ];
        assert_eq!(principal_pid(20, &members), Some(21));
        let job = biggest_job(21, &members).unwrap();
        assert_eq!(job.pids, [(22, 220)], "neither the agent nor its shell is a job");
    }

    #[test]
    fn an_orphan_is_a_job_not_the_agent() {
        let members = [p(10, 100, "claude", 500 * MIB), p(30, 1, "node", 3000 * MIB)];
        assert_eq!(principal_pid(100, &members), Some(10));
        let job = biggest_job(10, &members).unwrap();
        assert_eq!((job.label.as_str(), job.pids), ("node", vec![(30, 300)]));
    }

    /// Between showing a job and stopping it, it may have started something.
    #[test]
    fn a_job_includes_what_it_started_since() {
        let job = JobTree { label: "make".into(), rss_kb: 9, pids: vec![(11, 110), (12, 119)] };
        let members = [
            p(10, 100, "claude", 9),
            p(11, 10, "make", 9),
            p(15, 14, "cc1", 9),
            p(14, 11, "cc", 9),
            // Another process than the one shown, so its child isn't the job's.
            p(12, 10, "node", 9),
            p(13, 12, "node", 9),
        ];
        let mut pids = with_new_children(job, &members).pids;
        pids.sort();
        assert_eq!(pids, [(11, 110), (12, 119), (14, 140), (15, 150)]);
    }

    #[test]
    fn the_biggest_job_is_a_whole_tree_named_after_its_largest_process() {
        let members = [
            p(10, 100, "claude", 900 * MIB),
            p(11, 10, "bash", 4 * MIB),
            p(12, 11, "node", 5 * 1024 * MIB),
            p(13, 10, "rg", 600 * MIB),
        ];
        let job = biggest_job(10, &members).unwrap();
        assert_eq!(job.label, "node");
        assert_eq!(job.rss_kb, 5 * 1024 * MIB + 4 * MIB);
        let mut pids = job.pids;
        pids.sort_unstable();
        assert_eq!(pids, [(11, 110), (12, 120)]);
    }

    #[test]
    fn small_helpers_are_never_offered() {
        let members = [p(10, 100, "claude", 900 * MIB), p(11, 10, "rg", 255 * MIB)];
        assert_eq!(biggest_job(10, &members).map(|job| job.label), None);
    }

    #[test]
    fn a_parent_cycle_ends() {
        let members = [p(10, 100, "claude", 1), p(11, 12, "a", 300 * MIB), p(12, 11, "b", 300 * MIB)];
        assert_eq!(biggest_job(10, &members).map(|job| job.label), None);
    }

    #[test]
    fn an_agent_behind_a_wrapper_is_the_one_to_protect() {
        let members = [
            p(10, 100, "node", 40 * MIB),
            p(11, 10, "codex", 300 * MIB),
            p(12, 11, "cargo", 900 * MIB),
        ];
        assert_eq!(principal_pid(100, &members), Some(11));
        assert_eq!(supervised_agent(100, &members).map(|agent| agent.pid), Some(11));
        assert_eq!(biggest_job(11, &members).unwrap().label, "cargo");
    }

    #[test]
    fn an_agent_started_by_hand_is_not_a_supervised_one() {
        let members = [p(100, 1, "bash", MIB), p(10, 100, "claude", 300 * MIB)];
        assert!(supervised_agent(100, &members).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_process_nobody_collected_yet_is_gone() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        assert_eq!(sample(&[child.id()]).len(), 1);
        child.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sample(&[child.id()]).is_empty() {
            assert!(std::time::Instant::now() < deadline, "a dead process still counts");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().unwrap();
    }

    #[test]
    fn one_missing_process_is_named_with_certainty() {
        let agent = p(10, 100, "claude", 300 * MIB);
        let k = killed_job(
            &[agent.clone(), p(11, 10, "node (vitest)", 5_000_000)],
            std::slice::from_ref(&agent),
            1,
        );
        assert_eq!((k.label.as_str(), k.rss_kb, k.certain), ("node (vitest)", 5_000_000, true));
    }

    #[test]
    fn several_missing_processes_name_the_largest_as_likely() {
        let k = killed_job(&[p(11, 10, "node", 900), p(12, 10, "cc1plus", 400_000)], &[], 1);
        assert_eq!((k.label.as_str(), k.certain), ("cc1plus", false));
        let k = killed_job(&[p(12, 10, "cc1plus", 400_000)], &[], 2);
        assert!(!k.certain, "two kills but one known process");
    }

    #[test]
    fn growth_too_fast_to_sample_still_produces_a_report() {
        let k = killed_job(&[], &[], 1);
        assert_eq!((k.label.as_str(), k.rss_kb, k.certain), ("a job", 0, false));
        // A small command that merely ended in that second is not the culprit.
        let k = killed_job(&[p(11, 10, "rg", 5 * MIB)], &[], 1);
        assert!(!k.certain);
    }

    #[test]
    fn a_reused_process_id_counts_as_missing() {
        let mut reused = p(11, 10, "bash", 1);
        reused.start_time += 1;
        let k = killed_job(&[p(11, 10, "node", 900 * MIB)], &[reused], 1);
        assert_eq!((k.label.as_str(), k.certain), ("node", true));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sampling_reads_live_processes_and_skips_the_rest() {
        let me = std::process::id();
        let sampled = sample(&[me, u32::MAX - 1]);
        assert_eq!(sampled.len(), 1);
        assert_eq!(sampled[0].pid, me);
        assert_eq!(Some(sampled[0].start_time), crate::procinfo::process_start_time(me));
        assert!(sampled[0].rss_kb > 1024, "{}", sampled[0].rss_kb);
        assert!(!sampled[0].comm.is_empty());
    }
}
