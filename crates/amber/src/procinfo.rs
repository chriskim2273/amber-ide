//! Platform-abstracted process introspection: live cwd + ad-hoc-claude
//! detection. OS primitives are cfg-split (Linux `/proc`, macOS `libc`);
//! the ancestor-walk logic is shared and pure. Every primitive degrades to
//! None/empty on failure — it never panics (matches the daemon's contract).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

/// One process as seen by the OS process table.
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    /// argv0 / exec basename, e.g. "claude".
    pub comm: String,
    /// Resident set size in KiB (0 if unreadable). Summed per session subtree
    /// by [`subtree_rss_kb`] for the memory monitor.
    pub rss_kb: u64,
}

/// A read-only index over one process-table snapshot: PID lookup plus
/// parent-to-child edges, built ONCE and reused for every traversal of
/// that snapshot.
///
/// The free functions ([`subtree_rss_kb`], [`descendants_of`], …) rebuild
/// these maps on every call, so a pass asking several questions about
/// the same table paid O(table) map construction per question. One
/// index per pass keeps that at a single build while every traversal
/// keeps its historical semantics exactly:
///
/// - a self-parented entry (`pid == ppid`) is never its own child;
/// - duplicate PIDs resolve last-entry-wins for point lookups, while
///   walks dedupe by PID, so a recycled PID in a racy snapshot can
///   neither loop nor double-count;
/// - a missing root still yields its recorded children for descendant
///   walks, but has no RSS, no parent, and no ancestors.
pub struct ProcessIndex<'a> {
    by_pid: HashMap<u32, &'a ProcEntry>,
    children: HashMap<u32, Vec<&'a ProcEntry>>,
}

impl<'a> ProcessIndex<'a> {
    /// Index `table` without modifying it. O(table).
    pub fn new(table: &'a [ProcEntry]) -> Self {
        let mut by_pid = HashMap::with_capacity(table.len());
        let mut children: HashMap<u32, Vec<&'a ProcEntry>> = HashMap::new();
        for entry in table {
            by_pid.insert(entry.pid, entry);
            if entry.pid != entry.ppid {
                children.entry(entry.ppid).or_default().push(entry);
            }
        }
        Self { by_pid, children }
    }

    /// The entry for `pid` (last duplicate wins), or `None` when absent.
    pub fn get(&self, pid: u32) -> Option<&'a ProcEntry> {
        self.by_pid.get(&pid).copied()
    }

    /// Whether `pid` is present in the snapshot.
    pub fn contains(&self, pid: u32) -> bool {
        self.by_pid.contains_key(&pid)
    }

    /// Number of distinct PIDs in the snapshot.
    pub fn len(&self) -> usize {
        self.by_pid.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_pid.is_empty()
    }

    /// Direct-child PIDs of `pid`, in table order, duplicates removed (a
    /// recycled PID recorded twice keeps its first position).
    pub fn children_of(&self, pid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for child in self.children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
            if seen.insert(child.pid) {
                out.push(child.pid);
            }
        }
        out
    }

    /// Recorded parent of `pid`, or `None` when `pid` is absent.
    pub fn parent_of(&self, pid: u32) -> Option<u32> {
        self.get(pid).map(|entry| entry.ppid)
    }

    /// Ancestors of `pid`, nearest first, following recorded `ppid` links
    /// while they stay in the snapshot. The last recorded parent is
    /// included once even when it has already vanished from the table;
    /// the walk stops there, at a self-parent, or when a PID repeats
    /// (malformed cycle). An absent `pid` has no ancestors.
    pub fn ancestors_of(&self, pid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([pid]);
        let mut current = pid;
        while let Some(entry) = self.get(current) {
            let parent = entry.ppid;
            if parent == current || !seen.insert(parent) {
                break;
            }
            out.push(parent);
            current = parent;
        }
        out
    }

    /// Every descendant of `root`, deepest-last, EXCLUDING `root`.
    /// Same walk (and missing-root behaviour) as [`descendants_of`].
    pub fn descendants_of(&self, root: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut seen: HashSet<u32> = HashSet::from([root]);
        let mut queue = VecDeque::from([root]);
        while let Some(pid) = queue.pop_front() {
            for child in self.children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
                if seen.insert(child.pid) {
                    out.push(child.pid);
                    queue.push_back(child.pid);
                }
            }
        }
        out
    }

    /// Total RSS (KiB) of `root` plus every descendant. Same semantics
    /// as [`subtree_rss_kb`]; 0 when `root` is absent.
    pub fn subtree_rss_kb(&self, root: u32) -> u64 {
        if !self.contains(root) {
            return 0;
        }
        let mut total = 0u64;
        for pid in std::iter::once(root).chain(self.descendants_of(root)) {
            total = total.saturating_add(self.get(pid).map_or(0, |entry| entry.rss_kb));
        }
        total
    }

    /// Nearest named descendant of `root`. Same semantics as
    /// [`nearest_named_descendant`].
    pub fn nearest_named_descendant(
        &self,
        root: u32,
        names: &[&str],
    ) -> Option<(u32, String)> {
        self.nearest_matching_descendant(root, |comm| names.contains(&comm))
    }

    /// Nearest descendant matching a predicate. Same semantics as
    /// [`nearest_matching_descendant`]: the historical 64-depth cap and
    /// equal-depth ambiguity rule are preserved.
    pub fn nearest_matching_descendant(
        &self,
        root: u32,
        matches: impl Fn(&str) -> bool,
    ) -> Option<(u32, String)> {
        let mut seen = HashSet::from([root]);
        let mut queue = VecDeque::from([(root, 0usize)]);
        let mut nearest_depth = None;
        let mut nearest: Option<(u32, String)> = None;
        let mut conflict = false;

        while let Some((pid, depth)) = queue.pop_front() {
            if nearest_depth.is_some_and(|found| depth >= found) {
                continue;
            }
            for child in self.children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
                if !seen.insert(child.pid) {
                    continue;
                }
                let child_depth = depth + 1;
                if child_depth > 64 {
                    continue;
                }
                if matches(&child.comm) {
                    match nearest_depth {
                        None => {
                            nearest_depth = Some(child_depth);
                            nearest = Some((child.pid, child.comm.clone()));
                            conflict = false;
                        }
                        Some(found) if child_depth < found => {
                            nearest_depth = Some(child_depth);
                            nearest = Some((child.pid, child.comm.clone()));
                            conflict = false;
                        }
                        Some(found) if child_depth == found => {
                            conflict = true;
                        }
                        Some(_) => {}
                    }
                }
                if nearest_depth.is_none_or(|found| child_depth < found) {
                    queue.push_back((child.pid, child_depth));
                }
            }
        }

        (!conflict).then_some(nearest).flatten()
    }
}

/// Total RSS (KiB) of `root` plus every descendant in `table`. Pure over the
/// table — no syscalls. A `seen` set bounds it so a malformed ppid cycle can't
/// loop, and self-parented / unknown roots are handled. Returns 0 if `root` is
/// absent. This is the per-session figure the monitor broadcasts: a pane's
/// child pty runs one process which may fork a whole tree (shell → claude → …).
pub fn subtree_rss_kb(table: &[ProcEntry], root: u32) -> u64 {
    ProcessIndex::new(table).subtree_rss_kb(root)
}

/// Return the nearest named descendant of `root`, together with its pid.
///
/// The nearest process is the pane's primary agent. A Pi process may launch a
/// nested Pi/Claude worker, but that worker must not be allowed to replace the
/// pane's recording. If two different named agents occur at the same nearest
/// depth, the result is ambiguous and returns `None` rather than guessing.
/// Pure over `table`; the bounded breadth-first walk also terminates on malformed
/// parent cycles.
pub fn nearest_named_descendant(
    table: &[ProcEntry],
    root: u32,
    names: &[&str],
) -> Option<(u32, String)> {
    ProcessIndex::new(table).nearest_named_descendant(root, names)
}

/// Same walk as [`nearest_named_descendant`] but matching on a predicate
/// instead of an exact name set. Exists for Muse: the launcher execs a
/// versioned `muse-bin-<version>` ELF, so no fixed name list can match it —
/// see `amber::muse::is_muse_process`.
pub fn nearest_matching_descendant(
    table: &[ProcEntry],
    root: u32,
    matches: impl Fn(&str) -> bool,
) -> Option<(u32, String)> {
    ProcessIndex::new(table).nearest_matching_descendant(root, matches)
}

/// Is any process named `claude` a descendant of `root` within `table`?
/// Kept as the historical broad query for callers that only need presence.
pub fn claude_descends_from_table(table: &[ProcEntry], root: u32) -> bool {
    nearest_named_descendant(table, root, &["claude"]).is_some()
}

/// Every descendant of `root` in `table`, deepest-last, EXCLUDING `root`.
///
/// This is what "kill the session" has to reach. Signalling the process group
/// is not enough: an INTERACTIVE shell has job control on, so `cmd &` puts the
/// job in a NEW process group that `killpg` on the pty child never touches
/// (measured live — a `nohup sleep &` started in a pane outlived the pane).
/// Parentage still links it, so the descendant walk finds it.
///
/// Pure over `table` — no syscalls, so the caller snapshots once and kills from
/// that snapshot. A `seen` set bounds the walk against a malformed ppid cycle,
/// and a self-parented entry is skipped so `root`'s own subtree can't loop.
pub fn descendants_of(table: &[ProcEntry], root: u32) -> Vec<u32> {
    ProcessIndex::new(table).descendants_of(root)
}

/// Sustained-growth (leak) detector over `samples` (oldest→newest RSS KiB).
/// True when: enough samples, the newest exceeds the oldest by more than
/// `min_growth_kb`, AND it never dipped by more than `noise_kb` along the way
/// (a leak climbs monotonically; a stable-but-big process stays flat and is NOT
/// flagged — that's the "don't punish a legit claude" rule from the design).
/// Pure — drives only the UI warning badge in Slice 1.
pub fn is_growing(samples: &[u64], min_growth_kb: u64, noise_kb: u64) -> bool {
    if samples.len() < 3 {
        return false;
    }
    let first = samples[0];
    let last = samples[samples.len() - 1];
    if last <= first.saturating_add(min_growth_kb) {
        return false;
    }
    for w in samples.windows(2) {
        if w[0] > w[1].saturating_add(noise_kb) {
            return false; // a material dip breaks the "sustained rise"
        }
    }
    true
}

#[cfg(any(target_os = "linux", test))]
fn parse_memtotal_kb(meminfo: &str) -> Option<u64> {
    parse_meminfo_kb(meminfo, "MemTotal")
}

/// One line of `/proc/meminfo`, such as `MemAvailable`.
pub(crate) fn parse_meminfo_kb(meminfo: &str, key: &str) -> Option<u64> {
    let fields = meminfo
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?;
    let mut fields = fields.split_whitespace();
    let kb = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB")).then_some(kb)
}

// ---- Linux: /proc ----

#[cfg(target_os = "linux")]
pub fn total_memory_kb() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|meminfo| parse_memtotal_kb(&meminfo))
}

#[cfg(target_os = "linux")]
pub fn process_table() -> Vec<ProcEntry> {
    process_table_inner(true)
}

/// The process table WITHOUT resident-set sizes (`rss_kb` is left 0).
///
/// Only the memory monitor needs RSS, and reading it is what the scan actually
/// costs: `/proc/<pid>/smaps_rollup` makes the kernel walk a process's whole
/// address space, which is brutal for the multi-GB ones (Electron, node). On a
/// 781-process desktop, measured: 45 ms for pid/ppid/argv0, **446 ms** more for
/// the RSS reads. Parentage-only callers (the ad-hoc-claude check, the kill
/// sweep) pay 10× less by skipping them.
#[cfg(target_os = "linux")]
pub fn process_table_lite() -> Vec<ProcEntry> {
    process_table_inner(false)
}

#[cfg(target_os = "linux")]
fn process_table_inner(with_rss: bool) -> Vec<ProcEntry> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = read_ppid_linux(pid) else { continue };
        let comm = argv0_basename(pid).unwrap_or_default();
        let rss_kb = if with_rss { read_rss_kb_linux(pid) } else { 0 };
        out.push(ProcEntry { pid, ppid, comm, rss_kb });
    }
    out
}

/// Resident set size (KiB) of `pid`. `/proc/<pid>/smaps_rollup` aggregates the
/// whole address space and reports `Rss:` already in KiB — no page-size math.
/// Falls back to `statm` (resident pages × 4 KiB) if rollup is unavailable
/// (very old kernel / permissions). 0 when nothing is readable (dead/denied).
#[cfg(target_os = "linux")]
fn read_rss_kb_linux(pid: u32) -> u64 {
    read_rss_kb_linux_opt(pid).unwrap_or(0)
}

/// Resident set size (KiB) of one `pid`, distinguishing a measured value
/// from an unreadable/dead/denied process: `None` means unknown, never a
/// fabricated 0. Lets bounded callers pay the `/proc/<pid>/smaps_rollup`
/// walk only for pids they actually inspect.
#[cfg(target_os = "linux")]
pub fn process_rss_kb(pid: u32) -> Option<u64> {
    read_rss_kb_linux_opt(pid)
}

#[cfg(target_os = "linux")]
fn read_rss_kb_linux_opt(pid: u32) -> Option<u64> {
    if let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()) {
                    return Some(kb);
                }
            }
        }
    }
    // Fallback: statm field 2 (resident pages) × 4 KiB (assumes 4 KiB pages).
    std::fs::read_to_string(format!("/proc/{pid}/statm"))
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|f| f.parse::<u64>().ok()))
        .map(|pages| pages.saturating_mul(4))
}

/// Parse ppid from `/proc/<pid>/stat`: after the last ')', ppid is the second
/// whitespace field (process state is first).
#[cfg(target_os = "linux")]
fn read_ppid_linux(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat[close + 1..].split_whitespace().nth(1)?.parse::<u32>().ok()
}

/// Kernel process-start identity used to reject a stale hook after PID reuse.
/// Linux reports clock ticks since boot in `/proc/<pid>/stat` field 22.
#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    crate::proc_facts::read_stat(pid).map(|stat| stat.start_time)
}

#[cfg(target_os = "linux")]
pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "linux")]
pub fn argv0_basename(pid: u32) -> Option<String> {
    // Pi sets process.title; support its comm without changing the historical
    // argv0-based detection of other agents (comm can be truncated to 15 bytes).
    if std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|s| s.trim() == "pi") {
        return Some("pi".to_string());
    }
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let s = String::from_utf8_lossy(&bytes);
    let argv0 = s.split('\0').next().unwrap_or("");
    if argv0.is_empty() {
        return None;
    }
    Some(argv0.rsplit('/').next().unwrap_or(argv0).to_string())
}

// ---- macOS: libc proc_* ----

#[cfg(target_os = "macos")]
pub fn total_memory_kb() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = std::mem::size_of_val(&bytes);
    let result = unsafe {
        nix::libc::sysctlbyname(
            b"hw.memsize\0".as_ptr() as *const nix::libc::c_char,
            &mut bytes as *mut u64 as *mut nix::libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0).then_some(bytes / 1024)
}

/// Read a NUL-terminated C char array into a String (lossy).
#[cfg(target_os = "macos")]
pub(crate) fn cstr_field(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `PROC_ALL_PIDS` from Darwin's `<sys/proc_info.h>` — not exposed by `libc`.
#[cfg(target_os = "macos")]
const PROC_ALL_PIDS: u32 = 1;

/// Fetch a process's BSD info (ppid + comm) in one `proc_pidinfo` call.
#[cfg(target_os = "macos")]
pub(crate) fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let r = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            sz,
        )
    };
    if r == sz {
        Some(info)
    } else {
        None
    }
}

/// macOS has no `smaps_rollup` equivalent to skip — its table is already one
/// `proc_pidinfo` per process — so "lite" is the same table.
#[cfg(target_os = "macos")]
pub fn process_table_lite() -> Vec<ProcEntry> {
    process_table()
}

#[cfg(target_os = "macos")]
pub fn process_table() -> Vec<ProcEntry> {
    // First call sizes the pid buffer; second fills it.
    let n_bytes = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
    if n_bytes <= 0 {
        return Vec::new();
    }
    let cap = n_bytes as usize / std::mem::size_of::<libc::c_int>();
    let mut pids = vec![0 as libc::c_int; cap];
    let got = unsafe {
        libc::proc_listpids(
            PROC_ALL_PIDS,
            0,
            pids.as_mut_ptr() as *mut libc::c_void,
            n_bytes,
        )
    };
    if got <= 0 {
        return Vec::new();
    }
    let n = got as usize / std::mem::size_of::<libc::c_int>();
    pids.truncate(n);
    let mut out = Vec::new();
    for &pid in &pids {
        if pid <= 0 {
            continue;
        }
        if let Some(info) = bsdinfo(pid as u32) {
            out.push(ProcEntry {
                pid: pid as u32,
                ppid: info.pbi_ppid,
                comm: cstr_field(&info.pbi_comm),
                rss_kb: read_rss_kb_macos(pid as u32),
            });
        }
    }
    out
}

/// Resident set size (KiB) of `pid` via `proc_pidinfo(PROC_PIDTASKINFO)`'s
/// `pti_resident_size` (bytes). 0 on failure (dead/denied).
#[cfg(target_os = "macos")]
fn read_rss_kb_macos(pid: u32) -> u64 {
    read_rss_kb_macos_opt(pid).unwrap_or(0)
}

/// Resident set size (KiB) of one `pid`: `None` when unreadable/dead/denied
/// (unknown, never a fabricated 0). See the Linux `process_rss_kb`.
#[cfg(target_os = "macos")]
pub fn process_rss_kb(pid: u32) -> Option<u64> {
    read_rss_kb_macos_opt(pid)
}

#[cfg(target_os = "macos")]
fn read_rss_kb_macos_opt(pid: u32) -> Option<u64> {
    taskinfo(pid).map(|info| info.pti_resident_size / 1024)
}

/// Memory and CPU counters of one process. `None` when dead or denied.
#[cfg(target_os = "macos")]
pub(crate) fn taskinfo(pid: u32) -> Option<libc::proc_taskinfo> {
    let mut ti: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let r = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            &mut ti as *mut _ as *mut libc::c_void,
            sz,
        )
    };
    if r == sz {
        Some(ti)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub fn process_start_time(pid: u32) -> Option<u64> {
    let info = bsdinfo(pid)?;
    let seconds = u64::try_from(info.pbi_start_tvsec).ok()?;
    let micros = u64::try_from(info.pbi_start_tvusec).ok()?;
    seconds.checked_mul(1_000_000)?.checked_add(micros)
}

#[cfg(target_os = "macos")]
pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    let mut vpi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let sz = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let r = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut vpi as *mut _ as *mut libc::c_void,
            sz,
        )
    };
    if r != sz {
        return None;
    }
    // `vip_path` is `[[c_char; 32]; 32]` in this libc (a 1024-byte stand-in for
    // `[c_char; MAXPATHLEN]`, worked around for old-rustc array-impl limits) —
    // flatten it to the flat slice `cstr_field` expects.
    let vip = &vpi.pvi_cdir.vip_path;
    let flat = unsafe { std::slice::from_raw_parts(vip.as_ptr() as *const libc::c_char, 32 * 32) };
    let path = cstr_field(flat);
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

#[cfg(target_os = "macos")]
pub fn argv0_basename(pid: u32) -> Option<String> {
    // pbi_comm is the accounting exec name (~16 chars, NUL-terminated). For our
    // sole use — equality with "claude" — it coincides with argv0's basename.
    let comm = cstr_field(&bsdinfo(pid)?.pbi_comm);
    if comm.is_empty() {
        None
    } else {
        Some(comm)
    }
}

// ---- Other OS: degrade (preserves today's silent no-op) ----

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn total_memory_kb() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_table() -> Vec<ProcEntry> {
    Vec::new()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_table_lite() -> Vec<ProcEntry> {
    Vec::new()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_rss_kb(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn cwd_of(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn argv0_basename(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(pid: u32, ppid: u32, comm: &str) -> ProcEntry {
        ProcEntry { pid, ppid, comm: comm.to_string(), rss_kb: 0 }
    }

    /// Like `e` but with an RSS (KiB) — for subtree_rss_kb tests.
    fn er(pid: u32, ppid: u32, rss_kb: u64) -> ProcEntry {
        ProcEntry { pid, ppid, comm: String::new(), rss_kb }
    }

    /// `process_rss_kb` distinguishes a measured RSS from an unreadable
    /// process: the test process itself measures, pid 0 never exists.
    #[test]
    #[cfg(target_os = "linux")]
    fn process_rss_kb_measures_self_and_marks_missing_pid_unknown() {
        assert!(process_rss_kb(std::process::id()).is_some());
        assert_eq!(process_rss_kb(0), None);
    }

    #[test]
    fn parses_linux_memtotal_in_kibibytes() {
        assert_eq!(
            parse_memtotal_kb("MemTotal:       32620768 kB\nMemFree: 1 kB\n"),
            Some(32_620_768)
        );
    }

    #[test]
    fn rejects_missing_or_malformed_memtotal() {
        assert_eq!(parse_memtotal_kb("MemFree: 42 kB\n"), None);
        assert_eq!(parse_memtotal_kb("MemTotal: nope kB\n"), None);
    }

    #[test]
    fn descendants_finds_the_whole_tree_but_not_the_root() {
        // root 100 -> 200 -> 300, plus sibling 201; 999 is unrelated.
        let t = vec![er(100, 1, 0), er(200, 100, 0), er(300, 200, 0), er(201, 100, 0), er(999, 1, 0)];
        let mut d = descendants_of(&t, 100);
        d.sort_unstable();
        assert_eq!(d, vec![200, 201, 300]);
    }

    #[test]
    fn descendants_of_a_leaf_is_empty() {
        assert!(descendants_of(&[er(100, 1, 0), er(200, 100, 0)], 200).is_empty());
    }

    #[test]
    fn descendants_terminates_on_a_ppid_cycle() {
        // 200 and 300 parent each other — a walk without `seen` would spin.
        let t = vec![er(100, 1, 0), er(200, 100, 0), er(300, 200, 0), er(200, 300, 0)];
        let mut d = descendants_of(&t, 100);
        d.sort_unstable();
        assert_eq!(d, vec![200, 300]);
    }

    #[test]
    fn subtree_rss_sums_root_and_all_descendants() {
        // root 100 (10) -> 200 (20) -> 300 (30); plus sibling 201 (5) under 100.
        let t = vec![er(100, 1, 10), er(200, 100, 20), er(300, 200, 30), er(201, 100, 5)];
        assert_eq!(subtree_rss_kb(&t, 100), 65); // 10+20+30+5
        assert_eq!(subtree_rss_kb(&t, 200), 50); // 20+30 (subtree from 200)
        assert_eq!(subtree_rss_kb(&t, 300), 30); // leaf
    }

    #[test]
    fn subtree_rss_absent_root_is_zero() {
        let t = vec![er(100, 1, 10)];
        assert_eq!(subtree_rss_kb(&t, 999), 0);
    }

    #[test]
    fn subtree_rss_ignores_unrelated_trees() {
        let t = vec![er(100, 1, 10), er(500, 1, 999)]; // 500 not under 100
        assert_eq!(subtree_rss_kb(&t, 100), 10);
    }

    #[test]
    fn subtree_rss_cycle_terminates() {
        // Malformed 2-cycle 10<->11 not reaching root; must not loop.
        let t = vec![er(10, 11, 1), er(11, 10, 2)];
        assert_eq!(subtree_rss_kb(&t, 10), 3); // both counted once, no infinite loop
    }

    #[test]
    fn subtree_rss_self_parented_root_counts_once() {
        // A self-parented pid (pid == ppid) must not be treated as its own child.
        let t = vec![er(7, 7, 42)];
        assert_eq!(subtree_rss_kb(&t, 7), 42);
    }

    #[test]
    fn is_growing_flags_sustained_rise() {
        // Climbs 100 -> 400 (KiB), delta 300 > min 100, no dips.
        assert!(is_growing(&[100, 200, 300, 400], 100, 50));
    }

    #[test]
    fn is_growing_ignores_stable_high() {
        // Big but FLAT (jitters ~6 MiB) — a healthy claude, not a leak. With a
        // realistic 50 MiB min-growth threshold the net rise (2 MiB) is ignored.
        assert!(!is_growing(&[900_000, 905_000, 899_000, 902_000], 50_000, 50_000));
    }

    #[test]
    fn is_growing_needs_enough_samples() {
        assert!(!is_growing(&[10, 9999], 1, 0)); // < 3 samples
        assert!(!is_growing(&[], 1, 0));
    }

    #[test]
    fn is_growing_rejects_a_material_dip() {
        // Net rise 100->400 but dips 300->150 mid-window beyond noise → not sustained.
        assert!(!is_growing(&[100, 300, 150, 400], 100, 20));
    }

    #[test]
    fn is_growing_requires_min_delta() {
        // Rises monotonically but only by 30 < min 100 → not flagged.
        assert!(!is_growing(&[100, 110, 120, 130], 100, 10));
    }

    #[test]
    fn matching_descendant_finds_a_versioned_muse_binary() {
        // The Muse launcher execs `muse-bin-<version>`, so no fixed name list
        // can match it — the predicate walk is the whole mechanism.
        let t = vec![e(100, 1, "bash"), e(101, 100, "muse-bin-1.1.1-R2514.1")];
        assert_eq!(
            nearest_matching_descendant(&t, 100, crate::muse::is_muse_process),
            Some((101, "muse-bin-1.1.1-R2514.1".to_string()))
        );
        assert_eq!(nearest_named_descendant(&t, 100, &["muse"]), None);
    }

    #[test]
    fn nearest_agent_prefers_the_parent_over_a_nested_child() {
        let t = vec![
            e(100, 1, "bash"),
            e(101, 100, "pi"),
            e(102, 101, "pi"),
            e(103, 101, "claude"),
        ];
        assert_eq!(
            nearest_named_descendant(&t, 100, &["pi", "claude"]),
            Some((101, "pi".to_string()))
        );
    }

    #[test]
    fn nearest_agent_rejects_equal_depth_ambiguity() {
        let t = vec![
            e(100, 1, "bash"),
            e(101, 100, "pi"),
            e(102, 100, "claude"),
        ];
        assert_eq!(nearest_named_descendant(&t, 100, &["pi", "claude"]), None);
    }

    #[test]
    fn two_sibling_pi_processes_are_ambiguous() {
        let t = vec![e(100, 1, "bash"), e(101, 100, "pi"), e(102, 100, "pi")];
        assert_eq!(nearest_named_descendant(&t, 100, &["pi"]), None);
    }

    #[test]
    fn direct_child_claude_is_detected() {
        let t = vec![e(100, 1, "bash"), e(101, 100, "claude")];
        assert!(claude_descends_from_table(&t, 100));
    }

    #[test]
    fn deep_chain_within_limit_is_detected() {
        let t = vec![
            e(100, 1, "bash"),
            e(200, 100, "sh"),
            e(300, 200, "npx"),
            e(400, 300, "claude"),
        ];
        assert!(claude_descends_from_table(&t, 100));
    }

    #[test]
    fn claude_directly_under_pid_1_root_is_detected() {
        // Root is pid 1 (e.g. init/launchd adopted the pane's shell). The
        // `pp == root` guard must fire before the `pp > 1` stop condition.
        let t = vec![e(1, 0, "init"), e(50, 1, "claude")];
        assert!(claude_descends_from_table(&t, 1));
    }

    #[test]
    fn claude_not_under_root_is_ignored() {
        let t = vec![e(100, 1, "bash"), e(101, 1, "claude")];
        assert!(!claude_descends_from_table(&t, 100));
    }

    #[test]
    fn no_claude_returns_false() {
        let t = vec![e(100, 1, "bash"), e(101, 100, "vim")];
        assert!(!claude_descends_from_table(&t, 100));
    }

    #[test]
    fn ppid_cycle_does_not_loop_forever() {
        // Malformed table with a 2-cycle not reaching root: must terminate.
        let t = vec![e(10, 11, "claude"), e(11, 10, "x")];
        assert!(!claude_descends_from_table(&t, 999));
    }

    #[test]
    fn chain_longer_than_64_is_not_falsely_matched() {
        // claude at 5000, ancestor chain 5000 <- 5001 <- ... <- 5070 (70 steps).
        // Walk must traverse up but caps at 64 iterations before reaching root 5070.
        let mut t = vec![e(5000, 5001, "claude")];
        for i in 1..=69 {
            t.push(e(5000 + i, 5000 + i + 1, "link"));
        }
        let root = 5070;
        assert!(!claude_descends_from_table(&t, root));
    }

    #[test]
    fn chain_within_64_reaches_root() {
        // Positive control: when root is within 64 hops, it is found.
        // claude at 5000, parent chain: 5000 <- 5001 <- 5002 <- 5003 (root).
        let t = vec![
            e(5000, 5001, "claude"),
            e(5001, 5002, "link"),
            e(5002, 5003, "link"),
        ];
        let root = 5003;
        assert!(claude_descends_from_table(&t, root));
    }

    #[test]
    fn one_table_per_pass_matches_free_functions() {
        // One index, every question: each traversal must reproduce the
        // free-function result on the same table, including for roots
        // that are missing, leaves, and vanished parents.
        let t = vec![
            ProcEntry { pid: 100, ppid: 1, comm: "bash".into(), rss_kb: 10 },
            ProcEntry { pid: 101, ppid: 100, comm: "sh".into(), rss_kb: 20 },
            ProcEntry { pid: 102, ppid: 101, comm: "claude".into(), rss_kb: 30 },
            ProcEntry { pid: 103, ppid: 100, comm: "pi".into(), rss_kb: 40 },
            // Parent 999 has vanished from the table.
            ProcEntry { pid: 200, ppid: 999, comm: "claude".into(), rss_kb: 50 },
            ProcEntry { pid: 201, ppid: 200, comm: "node".into(), rss_kb: 60 },
            // Self-parented: never its own child.
            ProcEntry { pid: 300, ppid: 300, comm: "claude".into(), rss_kb: 70 },
        ];
        let index = ProcessIndex::new(&t);
        for root in [100, 101, 102, 200, 300, 999, 555] {
            assert_eq!(index.descendants_of(root), descendants_of(&t, root), "descendants of {root}");
            assert_eq!(index.subtree_rss_kb(root), subtree_rss_kb(&t, root), "rss of {root}");
            assert_eq!(
                index.nearest_named_descendant(root, &["claude", "pi"]),
                nearest_named_descendant(&t, root, &["claude", "pi"]),
                "nearest of {root}",
            );
            assert_eq!(
                index.nearest_matching_descendant(root, |c| c == "claude"),
                nearest_matching_descendant(&t, root, |c| c == "claude"),
                "nearest-matching of {root}",
            );
        }
        // The absolute values, so equivalence cannot pass on a shared bug
        // in a case the free functions already pin down elsewhere.
        assert_eq!(index.subtree_rss_kb(100), 100); // 10+20+30+40
        assert_eq!(
            index.nearest_named_descendant(100, &["claude", "pi"]),
            Some((103, "pi".to_string())),
            "pi at depth 1 beats the deeper foreground-grandchild claude",
        );
        assert_eq!(
            index.nearest_named_descendant(100, &["claude"]),
            Some((102, "claude".to_string())),
            "foreground grandchild claude under sh",
        );
        assert_eq!(index.subtree_rss_kb(300), 70, "self-parented root counts once");
        assert_eq!(index.subtree_rss_kb(999), 0, "absent root has no RSS");
        // ...but an absent root's recorded children are still its descendants.
        assert_eq!(index.descendants_of(999), vec![200, 201]);
    }

    #[test]
    fn index_lookups_report_missing_and_vanished_processes() {
        let t = vec![e(100, 1, "bash"), e(101, 100, "sh"), e(102, 101, "claude")];
        let index = ProcessIndex::new(&t);
        assert_eq!(index.len(), 3);
        assert!(!index.is_empty());
        assert!(index.contains(101));
        assert!(!index.contains(999));
        assert_eq!(index.get(102).map(|entry| entry.comm.as_str()), Some("claude"));
        assert!(index.get(999).is_none());
        assert_eq!(index.parent_of(102), Some(101));
        assert_eq!(index.parent_of(999), None);
        assert_eq!(index.children_of(100), vec![101]);
        assert_eq!(index.children_of(102), Vec::<u32>::new());
        assert_eq!(index.children_of(999), Vec::<u32>::new());
        // init (1) is absent from the table: recorded once as the terminal
        // parent, then the walk stops.
        assert_eq!(index.ancestors_of(102), vec![101, 100, 1]);
        assert_eq!(index.ancestors_of(999), Vec::<u32>::new());
        assert!(ProcessIndex::new(&[]).is_empty());
    }

    #[test]
    fn index_duplicate_and_recycled_pids_terminate_and_count_once() {
        // A recycled PID recorded twice (racy snapshot) plus a ppid cycle:
        // point lookups take the last entry, walks visit each PID once.
        let t = vec![
            ProcEntry { pid: 100, ppid: 1, comm: "bash".into(), rss_kb: 10 },
            ProcEntry { pid: 200, ppid: 100, comm: "old".into(), rss_kb: 20 },
            ProcEntry { pid: 200, ppid: 300, comm: "new".into(), rss_kb: 30 },
            ProcEntry { pid: 300, ppid: 200, comm: "link".into(), rss_kb: 40 },
        ];
        let index = ProcessIndex::new(&t);
        assert_eq!(index.len(), 3, "distinct PIDs, not entries");
        assert_eq!(index.get(200).map(|entry| entry.comm.as_str()), Some("new"));
        assert_eq!(index.parent_of(200), Some(300));
        assert_eq!(index.children_of(100), vec![200]);
        let mut descendants = index.descendants_of(100);
        descendants.sort_unstable();
        assert_eq!(descendants, vec![200, 300]);
        // RSS uses the last record for the recycled PID: 10 + 30 + 40.
        assert_eq!(index.subtree_rss_kb(100), 80);
        assert_eq!(index.subtree_rss_kb(100), subtree_rss_kb(&t, 100));
        // Ancestry stops when a PID repeats instead of looping the cycle.
        assert_eq!(index.ancestors_of(300), vec![200]);
    }

    #[test]
    fn index_preserves_depth_cap_and_ambiguity() {
        // Foreground grandchild: bash -> sh -> claude is found at depth 2.
        let t = vec![e(100, 1, "bash"), e(101, 100, "sh"), e(102, 101, "claude")];
        let index = ProcessIndex::new(&t);
        assert_eq!(
            index.nearest_named_descendant(100, &["claude"]),
            Some((102, "claude".to_string())),
        );
        // Two different agents at the same nearest depth stay ambiguous.
        let t = vec![e(100, 1, "bash"), e(101, 100, "pi"), e(102, 100, "claude")];
        let index = ProcessIndex::new(&t);
        assert_eq!(index.nearest_named_descendant(100, &["pi", "claude"]), None);
        // The 64-depth cap survives indexing: claude 70 hops below the root
        // is not falsely matched.
        let mut t = vec![e(5000, 5001, "claude")];
        for i in 1..=69 {
            t.push(e(5000 + i, 5000 + i + 1, "link"));
        }
        let index = ProcessIndex::new(&t);
        assert_eq!(index.nearest_named_descendant(5070, &["claude"]), None);
        assert_eq!(
            index.nearest_named_descendant(5070, &["claude"]),
            nearest_named_descendant(&t, 5070, &["claude"]),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn self_argv0_basename_is_the_test_binary() {
        let pid = std::process::id();
        let name = argv0_basename(pid).expect("own argv0 readable");
        assert!(!name.is_empty());
        // The test harness binary is not literally "claude".
        assert_ne!(name, "claude");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn self_cwd_of_matches_current_dir() {
        let pid = std::process::id();
        let got = cwd_of(pid).expect("own cwd readable");
        let want = std::env::current_dir().unwrap();
        assert_eq!(got.canonicalize().unwrap(), want.canonicalize().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_table_contains_self_with_a_ppid_and_start_identity() {
        let me = std::process::id();
        let table = process_table();
        let mine = table.iter().find(|e| e.pid == me).expect("self in table");
        assert!(mine.ppid >= 1);
        assert!(process_start_time(me).is_some());
    }
}
