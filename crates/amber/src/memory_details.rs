//! Explicit, on-demand detailed memory collection (M1).
//!
//! This is the slow, opt-in path behind `amber ctl memory --details`,
//! capability-gated by B1. It never runs on the periodic sampler, the input
//! path, or any watcher broadcast: the daemon collects at most one snapshot
//! per 10 s (single-flight, owner-scoped cache below), caps deep inspection
//! at [`MAX_INSPECTED_PROCS`] processes / [`COLLECT_BUDGET`] per pass, and
//! re-validates each row's observation identity after reading counters so a
//! reused slot/pid can never inherit a dead session's numbers. A cache hit
//! is re-validated the same way against the caller's live sessions: rows for
//! killed/renamed/recreated incarnations are dropped, totals and `partial`
//! are recomputed, and the sample age is preserved — all without re-scanning
//! any counters. Sessions with no surviving cached row are reported as
//! unavailable (unknown), never with another incarnation's numbers.
//!
//! Sources, in preference order:
//! - `cgroup2`: parent-leaf `memory.current` + `memory.stat` (anon/file/
//!   kernel/swap by key). The parent charge already includes supervisor +
//!   workload, so children are never summed separately.
//! - `process-tree-rss` fallback (macOS, or Linux without delegated
//!   containment): subtree RSS estimate; breakdown counters absent.
//!
//! Missing/unreadable fields stay absent (`None`) — never zero-filled — and
//! flag the row/report `partial`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use amber_core::proto::{
    MemoryDetail, MemoryDetailsReport, MEMORY_SOURCE_CGROUP2, MEMORY_SOURCE_PROCESS_TREE_RSS,
    MEMORY_SOURCE_UNAVAILABLE,
};

use crate::cgroup::{CgroupManager, SessionMemorySample};
use crate::pty::PtySession;

/// Hard cap on processes deep-inspected by one fallback pass.
pub const MAX_INSPECTED_PROCS: usize = 256;
/// Soft wall-clock budget per collection pass (checked between sessions).
pub const COLLECT_BUDGET: Duration = Duration::from_millis(200);
/// One in-flight collection per daemon; results are cached this long.
pub const CACHE_TTL: Duration = Duration::from_secs(10);

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Identity of one live session incarnation at snapshot time. A measurement
/// is only accepted while every field still matches the live session: the
/// slot can be reused by a new session and a pid by a new process, so name
/// or slot alone never authorizes attributing counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationKey {
    pub name: String,
    pub slot: u32,
    /// Ring epoch of the live session (0 = unknown).
    pub incarnation: u64,
    /// Pty child pid at snapshot time.
    pub pid: Option<u32>,
    /// Kernel start-time identity for `pid` (rejects pid reuse).
    pub pid_start_time: Option<u64>,
}

pub fn same_observation(a: &ObservationKey, b: &ObservationKey) -> bool {
    a.name == b.name
        && a.slot == b.slot
        && a.incarnation == b.incarnation
        && a.pid == b.pid
        && a.pid_start_time == b.pid_start_time
}

/// A live session handed to the collector. The session handle is only used
/// for the fallback root pid; cgroup reads key off `key.slot`.
pub struct LiveSession {
    pub key: ObservationKey,
    pub session: Arc<PtySession>,
}

fn stat_kib(sample: &SessionMemorySample, key: &str) -> Option<u64> {
    sample.stat.get(key).map(|bytes| bytes / 1024)
}

/// Build one cgroup2 row. `partial` when any expected counter (current,
/// anon, file, kernel, swap) is absent — absent fields stay `None`.
pub fn detail_from_cgroup_sample(
    key: &ObservationKey,
    sample: &SessionMemorySample,
) -> MemoryDetail {
    let charged_kib = sample.current_kib;
    let anon_kib = stat_kib(sample, "anon");
    let file_kib = stat_kib(sample, "file");
    let kernel_kib = stat_kib(sample, "kernel");
    let swap_kib = stat_kib(sample, "swap");
    let partial = charged_kib.is_none()
        || anon_kib.is_none()
        || file_kib.is_none()
        || kernel_kib.is_none()
        || swap_kib.is_none();
    MemoryDetail {
        name: key.name.clone(),
        slot: key.slot,
        incarnation: key.incarnation,
        source: MEMORY_SOURCE_CGROUP2.to_string(),
        partial,
        charged_kib,
        anon_kib,
        file_kib,
        kernel_kib,
        swap_kib,
        rss_kib: None,
    }
}

/// Build one fallback row from a process-tree RSS estimate (`None` when the
/// tree was unreadable). Breakdown counters are unsupported here and stay
/// absent; the row is always `partial` because the breakdown is incomplete.
pub fn detail_from_rss(key: &ObservationKey, rss_kib: Option<u64>) -> MemoryDetail {
    MemoryDetail {
        name: key.name.clone(),
        slot: key.slot,
        incarnation: key.incarnation,
        source: MEMORY_SOURCE_PROCESS_TREE_RSS.to_string(),
        partial: true,
        charged_kib: None,
        anon_kib: None,
        file_kib: None,
        kernel_kib: None,
        swap_kib: None,
        rss_kib,
    }
}

/// Build one unavailable row for a live session with no surviving measured
/// row (created after the cache sample, budget-capped, or its cached row
/// was dropped as a different incarnation). Every counter stays absent —
/// unknown, never zero-filled from a dead session's sample.
pub fn detail_unavailable(key: &ObservationKey) -> MemoryDetail {
    MemoryDetail {
        name: key.name.clone(),
        slot: key.slot,
        incarnation: key.incarnation,
        source: MEMORY_SOURCE_UNAVAILABLE.to_string(),
        partial: true,
        charged_kib: None,
        anon_kib: None,
        file_kib: None,
        kernel_kib: None,
        swap_kib: None,
        rss_kib: None,
    }
}

/// Assemble rows into a report: dedupe rows by (name, slot, incarnation)
/// keeping the first, then total each counter over the rows that carry it.
/// The charged total takes each row's cgroup charge, falling back to its
/// RSS estimate — exactly one charge per session, never both — so parent/
/// child or supervisor/workload pairs cannot double-count. A total with no
/// contributing row stays `None`.
pub fn assemble_report(
    rows: Vec<MemoryDetail>,
    sessions_total: u32,
    sampled_at_ms: u64,
    forced_partial: bool,
) -> MemoryDetailsReport {
    let mut seen: HashSet<(String, u32, u64)> = HashSet::new();
    let mut deduped: Vec<MemoryDetail> = Vec::with_capacity(rows.len());
    for row in rows {
        if seen.insert((row.name.clone(), row.slot, row.incarnation)) {
            deduped.push(row);
        }
    }
    let sum = |pick: &dyn Fn(&MemoryDetail) -> Option<u64>| -> Option<u64> {
        let mut total: Option<u64> = None;
        for row in &deduped {
            if let Some(value) = pick(row) {
                total = Some(total.unwrap_or(0).saturating_add(value));
            }
        }
        total
    };
    let has_cgroup = deduped.iter().any(|r| r.source == MEMORY_SOURCE_CGROUP2);
    let has_rss = deduped
        .iter()
        .any(|r| r.source == MEMORY_SOURCE_PROCESS_TREE_RSS);
    let source = if has_cgroup {
        MEMORY_SOURCE_CGROUP2
    } else if has_rss {
        MEMORY_SOURCE_PROCESS_TREE_RSS
    } else {
        MEMORY_SOURCE_UNAVAILABLE
    }
    .to_string();
    MemoryDetailsReport {
        source,
        sampled_at_ms,
        partial: forced_partial
            || (has_cgroup && has_rss)
            || deduped.iter().any(|r| r.partial)
            || (sessions_total as usize) != deduped.len(),
        sessions_total,
        charged_kib: sum(&|r: &MemoryDetail| r.charged_kib.or(r.rss_kib)),
        anon_kib: sum(&|r: &MemoryDetail| r.anon_kib),
        file_kib: sum(&|r: &MemoryDetail| r.file_kib),
        kernel_kib: sum(&|r: &MemoryDetail| r.kernel_kib),
        swap_kib: sum(&|r: &MemoryDetail| r.swap_kib),
        rss_kib: sum(&|r: &MemoryDetail| r.rss_kib),
        sessions: deduped,
    }
}

/// One owner's cached collection: when it was stored, the sample time it
/// carries, and each accepted row with the full observation key it was
/// measured against (the wire row alone lacks pid/start identity, so hit
/// re-validation needs the keys kept alongside).
#[derive(Clone)]
struct CachedReport {
    at: Instant,
    sampled_at_ms: u64,
    rows: Vec<(ObservationKey, MemoryDetail)>,
}

/// Owner-scoped cache, keyed by the owning manager's state root. Two
/// managers in one process (tests, a restarted daemon) never share an
/// entry, so one instance's sample can never be served as another's.
static CACHE: LazyLock<Mutex<HashMap<std::path::PathBuf, CachedReport>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Single-flight lock, separate from [`CACHE`]: held across a collection
/// (and across hit re-validation) so concurrent explicit requests coalesce
/// into one pass, but the cache-data lock itself is only ever held for a
/// clone/insert — never across counter reads or `is_current` callbacks,
/// which take the session-table/store locks. Lock order is therefore
/// flight → sessions/store, with the cache lock a leaf: no inversion.
static COLLECT: Mutex<()> = Mutex::new(());

/// Single-flight cached collection: at most one pass runs at a time for
/// this daemon; concurrent callers block, then reuse the fresh entry.
/// Within [`CACHE_TTL`] a hit re-validates every cached key against the
/// caller's live sessions (see [`revalidated_report`]) instead of blindly
/// returning the stored clone, so kill/rename/recreation within the TTL
/// can never resurrect a dead incarnation's numbers. `is_current`
/// re-validates an observation key against live state.
pub fn collect_cached(
    owner: &Path,
    cgroups: &CgroupManager,
    sessions: Vec<LiveSession>,
    is_current: &dyn Fn(&ObservationKey) -> bool,
) -> MemoryDetailsReport {
    let _flight = COLLECT.lock().unwrap();
    let cached = CACHE
        .lock()
        .unwrap()
        .get(owner)
        .filter(|entry| entry.at.elapsed() < CACHE_TTL)
        .cloned();
    if let Some(cached) = cached {
        let live_keys: Vec<ObservationKey> = sessions.iter().map(|live| live.key.clone()).collect();
        return revalidated_report(&cached, &live_keys, is_current);
    }
    let collected = collect_rows(cgroups, &sessions, is_current);
    let report = assemble_report(
        collected
            .rows
            .iter()
            .map(|(_, row)| row.clone())
            .collect::<Vec<_>>(),
        collected.sessions_total,
        now_ms(),
        collected.forced_partial,
    );
    CACHE.lock().unwrap().insert(
        owner.to_path_buf(),
        CachedReport {
            at: Instant::now(),
            sampled_at_ms: report.sampled_at_ms,
            rows: collected.rows,
        },
    );
    report
}

/// Re-validate a fresh cache entry against the caller's live sessions and
/// rebuild the report without re-scanning any counter: a cached row
/// survives only when a live session carries the exact same observation
/// key (name, slot, incarnation, pid + start identity) AND `is_current`
/// still accepts it. Dropped rows (killed, renamed, recreated, recycled
/// pid) and live sessions with no surviving row (new, or dropped above)
/// are reported honestly — the latter as unavailable rows — with totals,
/// `partial`, and coverage recomputed from what remains. The sample time
/// is preserved, so the report's age is the cached collection's age.
fn revalidated_report(
    cached: &CachedReport,
    live_keys: &[ObservationKey],
    is_current: &dyn Fn(&ObservationKey) -> bool,
) -> MemoryDetailsReport {
    let live_by_name: HashMap<&str, &ObservationKey> = live_keys
        .iter()
        .map(|key| (key.name.as_str(), key))
        .collect();
    let mut rows: Vec<MemoryDetail> = Vec::with_capacity(live_keys.len());
    let mut forced_partial = false;
    let mut surviving: HashSet<&str> = HashSet::new();
    for (key, row) in &cached.rows {
        let still_live = live_by_name
            .get(key.name.as_str())
            .is_some_and(|live| same_observation(live, key));
        if still_live && is_current(key) {
            surviving.insert(key.name.as_str());
            rows.push(row.clone());
        } else {
            forced_partial = true;
        }
    }
    for key in live_keys {
        if !surviving.contains(key.name.as_str()) {
            rows.push(detail_unavailable(key));
            forced_partial = true;
        }
    }
    assemble_report(
        rows,
        live_keys.len() as u32,
        cached.sampled_at_ms,
        forced_partial,
    )
}

/// Rows accepted by one fresh collection pass, with their observation keys.
struct CollectedRows {
    rows: Vec<(ObservationKey, MemoryDetail)>,
    sessions_total: u32,
    forced_partial: bool,
}

fn collect_rows(
    cgroups: &CgroupManager,
    sessions: &[LiveSession],
    is_current: &dyn Fn(&ObservationKey) -> bool,
) -> CollectedRows {
    let sessions_total = sessions.len() as u32;
    let deadline = Instant::now() + COLLECT_BUDGET;
    let cgroup_enabled = cgroups.is_enabled();
    let mut rows: Vec<(ObservationKey, MemoryDetail)> = Vec::with_capacity(sessions.len());
    let mut forced_partial = false;
    // One lite process-table snapshot (pid/ppid/comm only — no per-process
    // RSS walk) serves every fallback row; per-pid RSS is read lazily by
    // the bounded walk, only for pids actually inspected (explicit request
    // only; the periodic sampler never pays for this).
    let mut fallback_table: Vec<crate::procinfo::ProcEntry> = Vec::new();
    let mut fallback_ready = false;
    let mut remaining_inspections = MAX_INSPECTED_PROCS;

    for live in sessions {
        if Instant::now() >= deadline {
            forced_partial = true;
            break;
        }
        let key = &live.key;
        let mut row: Option<MemoryDetail> = None;
        if cgroup_enabled && key.slot > 0 {
            match cgroups.session_memory_sample(key.slot) {
                Ok(Some(sample)) if sample.current_kib.is_some() || !sample.stat.is_empty() => {
                    row = Some(detail_from_cgroup_sample(key, &sample));
                }
                Ok(_) => {}
                Err(_) => forced_partial = true,
            }
        }
        if row.is_none() {
            let rss_kib = match key.pid {
                Some(pid) if Instant::now() < deadline => {
                    if !fallback_ready {
                        fallback_table = crate::procinfo::process_table_lite();
                        fallback_ready = true;
                    }
                    let index = crate::procinfo::ProcessIndex::new(&fallback_table);
                    let outcome = bounded_subtree_rss(
                        &index,
                        pid,
                        &mut remaining_inspections,
                        deadline,
                        &crate::procinfo::process_rss_kb,
                    );
                    if !outcome.complete {
                        forced_partial = true;
                    }
                    outcome.rss_kib
                }
                _ => None,
            };
            row = Some(detail_from_rss(key, rss_kib));
        }
        let row = row.expect("fallback row is always built");
        // Identity gate: counters read for a snapshot whose slot/incarnation/
        // pid identity has since changed belong to a dead session — discard.
        if !is_current(key) {
            forced_partial = true;
            continue;
        }
        rows.push((key.clone(), row));
    }
    CollectedRows {
        rows,
        sessions_total,
        forced_partial,
    }
}

/// Outcome of a bounded subtree-RSS walk: `rss_kib` is `Some` only for a
/// complete walk; a truncated or unreadable walk is unknown (`None`),
/// never a partial sum dressed up as a total.
struct SubtreeRss {
    rss_kib: Option<u64>,
    complete: bool,
}

/// Sum RSS over `root`'s subtree in `index`, reading each pid's RSS through
/// `read_rss` only after charging it against `remaining_inspections` and
/// the `deadline` — both re-checked per pid, so the walk stops BEFORE the
/// expensive read that would exceed the budget, not after a full traversal.
/// A missing root, an exhausted budget/deadline, or any unreadable pid
/// yields an incomplete `None` (unknown). Pure over `index` + the reader.
fn bounded_subtree_rss(
    index: &crate::procinfo::ProcessIndex,
    root: u32,
    remaining_inspections: &mut usize,
    deadline: Instant,
    read_rss: &dyn Fn(u32) -> Option<u64>,
) -> SubtreeRss {
    if !index.contains(root) {
        return SubtreeRss {
            rss_kib: None,
            complete: false,
        };
    }
    let incomplete = SubtreeRss {
        rss_kib: None,
        complete: false,
    };
    let mut total = 0u64;
    let mut seen: HashSet<u32> = HashSet::from([root]);
    let mut queue: VecDeque<u32> = VecDeque::from([root]);
    while let Some(pid) = queue.pop_front() {
        if *remaining_inspections == 0 || Instant::now() >= deadline {
            return incomplete;
        }
        *remaining_inspections -= 1;
        let Some(kib) = read_rss(pid) else {
            return incomplete;
        };
        total = total.saturating_add(kib);
        for child in index.children_of(pid) {
            if seen.insert(child) {
                queue.push_back(child);
            }
        }
    }
    SubtreeRss {
        rss_kib: Some(total),
        complete: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroup::SessionMemorySample;
    use std::path::PathBuf;

    fn key(name: &str, slot: u32, incarnation: u64) -> ObservationKey {
        ObservationKey {
            name: name.to_string(),
            slot,
            incarnation,
            pid: Some(100),
            pid_start_time: Some(42),
        }
    }

    fn sample(pairs: &[(&str, u64)], current_kib: Option<u64>) -> SessionMemorySample {
        SessionMemorySample {
            current_kib,
            stat: pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn partial_sample_never_zeroes_missing_values() {
        // swap absent (inaccessible counter): stays None, row partial —
        // a missing counter must never read as a measured zero.
        let row = detail_from_cgroup_sample(
            &key("s", 1, 7),
            &sample(
                &[
                    ("anon", 1024 * 1024),
                    ("file", 2048 * 1024),
                    ("kernel", 512 * 1024),
                ],
                Some(4096),
            ),
        );
        assert_eq!(row.charged_kib, Some(4096));
        assert_eq!(row.anon_kib, Some(1024));
        assert_eq!(row.file_kib, Some(2048));
        assert_eq!(row.kernel_kib, Some(512));
        assert_eq!(row.swap_kib, None);
        assert!(row.partial);
        assert_eq!(row.source, MEMORY_SOURCE_CGROUP2);

        // A present zero is a measurement: Some(0), not partial for swap.
        let full = detail_from_cgroup_sample(
            &key("s", 1, 7),
            &sample(
                &[("anon", 0), ("file", 0), ("kernel", 0), ("swap", 0)],
                Some(0),
            ),
        );
        assert_eq!(full.swap_kib, Some(0));
        assert!(!full.partial);
    }

    #[test]
    fn reused_slot_discards_old_sample() {
        // Same name + slot, new incarnation (slot reused by a new session):
        // the old observation must not validate against the live one.
        let old = key("amber-1-1-0-a", 3, 100);
        let reused = key("amber-1-1-0-a", 3, 101);
        assert!(!same_observation(&old, &reused));
        assert!(same_observation(&old, &old));
        // Same incarnation but the pid was recycled (different start time).
        let mut recycled = old.clone();
        recycled.pid_start_time = Some(43);
        assert!(!same_observation(&old, &recycled));
        // And a different slot under the same name never matches either.
        let mut other_slot = old.clone();
        other_slot.slot = 4;
        assert!(!same_observation(&old, &other_slot));
    }

    #[test]
    fn aggregate_without_double_counting() {
        // Two cgroup rows (parent charges incl. supervisor+workload) plus a
        // duplicate of the first row, plus one RSS-fallback row. Charged
        // total = 3000 + 2000 + 500 (rss used once, charged preferred) —
        // the duplicate contributes nothing.
        let mut r1 = detail_from_cgroup_sample(
            &key("a", 1, 10),
            &sample(
                &[
                    ("anon", 1024 * 1024),
                    ("file", 1024 * 1024),
                    ("kernel", 1024 * 1024),
                    ("swap", 0),
                ],
                Some(3000),
            ),
        );
        let r2 = detail_from_cgroup_sample(
            &key("b", 2, 20),
            &sample(
                &[
                    ("anon", 1024 * 1024),
                    ("file", 1024 * 1024),
                    ("kernel", 1024 * 1024),
                    ("swap", 0),
                ],
                Some(2000),
            ),
        );
        let fallback = detail_from_rss(&key("c", 3, 30), Some(500));
        let dup = r1.clone();
        r1.rss_kib = Some(9999); // even a both-carrying row charges once
        let report = assemble_report(vec![r1, r2, fallback, dup], 3, 123, false);
        assert_eq!(report.sessions.len(), 3);
        assert_eq!(report.charged_kib, Some(3000 + 2000 + 500));
        assert_eq!(report.anon_kib, Some(2048));
        assert_eq!(report.swap_kib, Some(0));
        assert_eq!(report.rss_kib, Some(9999 + 500));
        assert_eq!(report.source, MEMORY_SOURCE_CGROUP2);
        assert!(report.partial, "mixed sources + fallback row are partial");
        assert_eq!(report.sampled_at_ms, 123);
    }

    #[test]
    fn aggregate_empty_and_rss_only_reports() {
        let empty = assemble_report(vec![], 0, 0, false);
        assert_eq!(empty.source, MEMORY_SOURCE_UNAVAILABLE);
        assert_eq!(empty.charged_kib, None);
        assert!(!empty.partial);

        let rss_only = assemble_report(
            vec![detail_from_rss(&key("a", 1, 1), Some(64))],
            1,
            0,
            false,
        );
        assert_eq!(rss_only.source, MEMORY_SOURCE_PROCESS_TREE_RSS);
        assert_eq!(rss_only.charged_kib, Some(64));
        assert_eq!(rss_only.anon_kib, None);
        assert!(rss_only.partial);
    }

    fn fake_entry(pid: u32, ppid: u32) -> crate::procinfo::ProcEntry {
        crate::procinfo::ProcEntry {
            pid,
            ppid,
            comm: String::new(),
            rss_kb: 0,
        }
    }

    /// 100 -> {101 -> 103, 102}: a four-process subtree.
    fn fake_tree() -> Vec<crate::procinfo::ProcEntry> {
        vec![
            fake_entry(100, 1),
            fake_entry(101, 100),
            fake_entry(102, 100),
            fake_entry(103, 101),
        ]
    }

    fn fake_rss(pid: u32) -> Option<u64> {
        match pid {
            100 => Some(10),
            101 => Some(20),
            102 => Some(30),
            103 => Some(40),
            _ => None,
        }
    }

    #[test]
    fn bounded_subtree_rss_sums_a_complete_walk_within_budget() {
        let table = fake_tree();
        let index = crate::procinfo::ProcessIndex::new(&table);
        let mut remaining = MAX_INSPECTED_PROCS;
        let outcome = bounded_subtree_rss(
            &index,
            100,
            &mut remaining,
            Instant::now() + Duration::from_secs(10),
            &fake_rss,
        );
        assert_eq!(outcome.rss_kib, Some(100));
        assert!(outcome.complete);
        assert_eq!(remaining, MAX_INSPECTED_PROCS - 4);
    }

    #[test]
    fn bounded_subtree_rss_truncation_is_unknown_not_a_partial_sum() {
        let table = fake_tree();
        let index = crate::procinfo::ProcessIndex::new(&table);
        // Budget exhausted before the first read: no RSS read may happen.
        let calls = std::cell::Cell::new(0usize);
        let counting = |pid: u32| {
            calls.set(calls.get() + 1);
            fake_rss(pid)
        };
        let mut remaining = 0;
        let outcome = bounded_subtree_rss(
            &index,
            100,
            &mut remaining,
            Instant::now() + Duration::from_secs(10),
            &counting,
        );
        assert_eq!(outcome.rss_kib, None);
        assert!(!outcome.complete);
        assert_eq!(calls.get(), 0);
        // Budget for two of four processes: still unknown, never a
        // truncated sum presented as the subtree total.
        let mut remaining = 2;
        let outcome = bounded_subtree_rss(
            &index,
            100,
            &mut remaining,
            Instant::now() + Duration::from_secs(10),
            &fake_rss,
        );
        assert_eq!(outcome.rss_kib, None);
        assert!(!outcome.complete);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn bounded_subtree_rss_missing_or_unreadable_is_unknown() {
        let table = fake_tree();
        let index = crate::procinfo::ProcessIndex::new(&table);
        // Missing root (process gone between snapshot and walk): unknown,
        // and no inspection budget is spent.
        let mut remaining = MAX_INSPECTED_PROCS;
        let outcome = bounded_subtree_rss(
            &index,
            999,
            &mut remaining,
            Instant::now() + Duration::from_secs(10),
            &fake_rss,
        );
        assert_eq!(outcome.rss_kib, None);
        assert!(!outcome.complete);
        assert_eq!(remaining, MAX_INSPECTED_PROCS);
        // One unreadable descendant poisons the total: unknown, not a sum
        // that silently omits the unreadable process.
        let unreadable = |pid: u32| (pid != 102).then(|| fake_rss(pid)).flatten();
        let mut remaining = MAX_INSPECTED_PROCS;
        let outcome = bounded_subtree_rss(
            &index,
            100,
            &mut remaining,
            Instant::now() + Duration::from_secs(10),
            &unreadable,
        );
        assert_eq!(outcome.rss_kib, None);
        assert!(!outcome.complete);
        // Deadline already passed: unknown before any read.
        let mut remaining = MAX_INSPECTED_PROCS;
        let outcome = bounded_subtree_rss(&index, 100, &mut remaining, Instant::now(), &fake_rss);
        assert_eq!(outcome.rss_kib, None);
        assert!(!outcome.complete);
        assert_eq!(remaining, MAX_INSPECTED_PROCS);
    }

    fn full_cgroup_row(key: &ObservationKey, charged_kib: u64) -> MemoryDetail {
        detail_from_cgroup_sample(
            key,
            &sample(
                &[
                    ("anon", 1024 * 1024),
                    ("file", 0),
                    ("kernel", 0),
                    ("swap", 0),
                ],
                Some(charged_kib),
            ),
        )
    }

    fn cached_fixture() -> (ObservationKey, ObservationKey, CachedReport) {
        let a = key("a", 1, 10);
        let b = key("b", 2, 20);
        let cached = CachedReport {
            at: Instant::now(),
            sampled_at_ms: 555,
            rows: vec![
                (a.clone(), full_cgroup_row(&a, 3000)),
                (b.clone(), full_cgroup_row(&b, 2000)),
            ],
        };
        (a, b, cached)
    }

    #[test]
    fn cache_hit_keeps_current_rows_and_preserves_age() {
        let (a, b, cached) = cached_fixture();
        let report = revalidated_report(&cached, &[a, b], &|_| true);
        assert_eq!(report.sampled_at_ms, 555);
        assert_eq!(report.sessions_total, 2);
        assert_eq!(report.sessions.len(), 2);
        assert_eq!(report.charged_kib, Some(5000));
        assert!(!report.partial);
    }

    #[test]
    fn cache_hit_drops_killed_session_and_recomputes_totals() {
        let (a, _b, cached) = cached_fixture();
        let report = revalidated_report(&cached, &[a], &|_| true);
        assert_eq!(report.sampled_at_ms, 555);
        assert_eq!(report.sessions_total, 1);
        assert_eq!(report.sessions.len(), 1);
        assert_eq!(report.sessions[0].name, "a");
        assert_eq!(report.charged_kib, Some(3000));
        assert!(report.partial, "a dropped row makes the sample partial");
    }

    #[test]
    fn cache_hit_changed_incarnation_same_name_is_unknown_not_stale() {
        let (_a, b, cached) = cached_fixture();
        // Same name/slot/pid, new incarnation: the slot was recreated.
        let recreated = key("a", 1, 11);
        let report = revalidated_report(&cached, &[recreated, b], &|_| true);
        let row_a = report.sessions.iter().find(|r| r.name == "a").unwrap();
        assert_eq!(row_a.incarnation, 11);
        assert_eq!(
            row_a.charged_kib, None,
            "never the dead incarnation's charge"
        );
        assert_eq!(row_a.source, MEMORY_SOURCE_UNAVAILABLE);
        assert!(row_a.partial);
        assert_eq!(
            report.charged_kib,
            Some(2000),
            "only the surviving row totals"
        );
        assert_eq!(report.sampled_at_ms, 555);
        assert!(report.partial);
    }

    #[test]
    fn cache_hit_renamed_and_recycled_pid_are_unknown() {
        let (a, b, cached) = cached_fixture();
        // Rename: identical incarnation/slot/pid, new name.
        let mut renamed = a.clone();
        renamed.name = "a-renamed".to_string();
        let report = revalidated_report(&cached, &[renamed, b.clone()], &|_| true);
        assert!(report.sessions.iter().all(|r| r.name != "a"));
        let row = report
            .sessions
            .iter()
            .find(|r| r.name == "a-renamed")
            .unwrap();
        assert_eq!(row.charged_kib, None);
        assert_eq!(row.source, MEMORY_SOURCE_UNAVAILABLE);
        // PID reuse: same name/incarnation, different start identity.
        let mut recycled = a.clone();
        recycled.pid_start_time = Some(43);
        let report = revalidated_report(&cached, &[recycled, b], &|_| true);
        let row_a = report.sessions.iter().find(|r| r.name == "a").unwrap();
        assert_eq!(row_a.charged_kib, None);
        assert_eq!(row_a.source, MEMORY_SOURCE_UNAVAILABLE);
        assert_eq!(report.charged_kib, Some(2000));
    }

    #[test]
    fn cache_hit_new_session_and_stale_identity_are_unavailable() {
        let (a, b, cached) = cached_fixture();
        // A session created after the sample: unknown, totals unchanged.
        let c = key("c", 3, 30);
        let report = revalidated_report(&cached, &[a.clone(), b.clone(), c], &|_| true);
        assert_eq!(report.sessions_total, 3);
        assert_eq!(report.charged_kib, Some(5000));
        assert!(report.partial);
        let row_c = report.sessions.iter().find(|r| r.name == "c").unwrap();
        assert_eq!(row_c.source, MEMORY_SOURCE_UNAVAILABLE);
        assert_eq!(row_c.charged_kib, None);
        // Live in the snapshot but no longer current (killed mid-request):
        // its cached numbers must not be served.
        let report = revalidated_report(&cached, &[a, b], &|k: &ObservationKey| k.name != "a");
        let row_a = report.sessions.iter().find(|r| r.name == "a").unwrap();
        assert_eq!(row_a.charged_kib, None);
        assert_eq!(report.charged_kib, Some(2000));
        assert!(report.partial);
    }

    fn spawn_sleep_session() -> Arc<PtySession> {
        let mut cmd = portable_pty::CommandBuilder::new("sh");
        cmd.arg("-c");
        cmd.arg("sleep 30");
        Arc::new(PtySession::spawn(cmd, 24, 80, 4096).expect("sleep session must spawn"))
    }

    #[test]
    fn collect_cached_revalidates_identity_within_ttl() {
        let session = spawn_sleep_session();
        let pid = session.pid().expect("sleep child pid");
        let owner = PathBuf::from(format!(
            "amber-memory-details-identity-test-{}",
            std::process::id()
        ));
        let current: Arc<Mutex<Vec<ObservationKey>>> = Arc::new(Mutex::new(Vec::new()));
        let is_current = {
            let current = Arc::clone(&current);
            move |key: &ObservationKey| current.lock().unwrap().contains(key)
        };
        let key1 = ObservationKey {
            name: "md-identity".to_string(),
            slot: 0,
            incarnation: session.scrollback_epoch(),
            pid: Some(pid),
            pid_start_time: crate::procinfo::process_start_time(pid),
        };
        let live = |key: ObservationKey| LiveSession {
            key,
            session: Arc::clone(&session),
        };
        let cgroups = CgroupManager::disabled();
        *current.lock().unwrap() = vec![key1.clone()];
        let first = collect_cached(&owner, &cgroups, vec![live(key1.clone())], &is_current);
        assert_eq!(first.sessions.len(), 1);
        assert!(
            first.sessions[0].rss_kib.is_some(),
            "fallback RSS measured for the live sleep: {:?}",
            first.sessions[0]
        );

        // Recreation within the TTL: same name/slot/pid, new incarnation.
        // The hit must preserve the sample age, yet report unknown — the
        // dead incarnation's counters are never re-attributed.
        let mut key2 = key1.clone();
        key2.incarnation += 1;
        *current.lock().unwrap() = vec![key2.clone()];
        let second = collect_cached(&owner, &cgroups, vec![live(key2.clone())], &is_current);
        assert_eq!(second.sampled_at_ms, first.sampled_at_ms);
        assert_eq!(second.sessions.len(), 1);
        assert_eq!(second.sessions[0].name, "md-identity");
        assert_eq!(second.sessions[0].incarnation, key2.incarnation);
        assert_eq!(second.sessions[0].rss_kib, None);
        assert_eq!(second.sessions[0].source, MEMORY_SOURCE_UNAVAILABLE);
        assert_eq!(second.charged_kib, None);
        assert!(second.partial);

        // Rename within the TTL: same incarnation, new name.
        let mut key3 = key1.clone();
        key3.name = "md-identity-renamed".to_string();
        *current.lock().unwrap() = vec![key3.clone()];
        let third = collect_cached(&owner, &cgroups, vec![live(key3)], &is_current);
        assert_eq!(third.sampled_at_ms, first.sampled_at_ms);
        assert_eq!(third.sessions[0].name, "md-identity-renamed");
        assert_eq!(third.sessions[0].rss_kib, None);
        assert_eq!(third.charged_kib, None);

        // Kill within the TTL: no sessions, nothing zero-filled.
        let fourth = collect_cached(&owner, &cgroups, Vec::new(), &is_current);
        assert!(fourth.sessions.is_empty());
        assert_eq!(fourth.sessions_total, 0);
        assert_eq!(fourth.charged_kib, None);
        assert_eq!(fourth.source, MEMORY_SOURCE_UNAVAILABLE);
        let _ = session.kill();
    }

    #[test]
    fn collect_cached_simultaneous_requests_coalesce_to_one_sample() {
        let session = spawn_sleep_session();
        let pid = session.pid().expect("sleep child pid");
        let owner = PathBuf::from(format!(
            "amber-memory-details-concurrent-test-{}",
            std::process::id()
        ));
        let incarnation = session.scrollback_epoch();
        let pid_start_time = crate::procinfo::process_start_time(pid);
        let request = |name: &'static str, session: Arc<PtySession>, owner: PathBuf| {
            std::thread::spawn(move || {
                let cgroups = CgroupManager::disabled();
                let slow_current = |_key: &ObservationKey| {
                    std::thread::sleep(Duration::from_millis(300));
                    true
                };
                collect_cached(
                    &owner,
                    &cgroups,
                    vec![LiveSession {
                        key: ObservationKey {
                            name: name.to_string(),
                            slot: 0,
                            incarnation,
                            pid: Some(pid),
                            pid_start_time,
                        },
                        session,
                    }],
                    &slow_current,
                )
            })
        };
        let a = request("md-concurrent-a", Arc::clone(&session), owner.clone());
        let b = request("md-concurrent-b", Arc::clone(&session), owner);
        let report_a = a.join().unwrap();
        let report_b = b.join().unwrap();
        assert_eq!(
            report_a.sampled_at_ms, report_b.sampled_at_ms,
            "simultaneous requests share the one collected sample"
        );
        // Exactly one caller collected (measured RSS); the other coalesced
        // onto the cache and revalidated its differing identity to unknown.
        let measured = [&report_a, &report_b]
            .iter()
            .filter(|r| r.sessions[0].rss_kib.is_some())
            .count();
        assert_eq!(measured, 1);
        assert!(report_a.partial && report_b.partial);
        let _ = session.kill();
    }
}
