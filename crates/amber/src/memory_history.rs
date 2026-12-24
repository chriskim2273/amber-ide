//! A record of who used the machine's memory, kept so that the next slow
//! afternoon or crash can be explained.
//!
//! One JSON object per line, one file per day. Only names of programs, panes
//! and system groups are stored, never command lines.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

use serde::{Deserialize, Serialize};

const KEEP_DAYS: u64 = 14;
const MAX_TOTAL_BYTES: u64 = 64 << 20;
/// A day that fills this continues in a new file, so that its oldest part can
/// be dropped instead of its newest.
const MAX_FILE_BYTES: u64 = 16 << 20;
/// During an incident the machine may need a hard reset at any moment.
const SYNC_EVERY_SECS: u64 = 5;

/// Memory of a group of processes outside Amber, such as one app.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupSample {
    pub label: String,
    pub kb: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaneRecord {
    pub slot: u32,
    pub name: String,
    /// Everything the kernel charges to the pane, cached files included.
    pub kb: u64,
    pub swap_kb: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryRecord {
    /// Unix seconds.
    pub at: u64,
    pub total_kb: u64,
    pub available_kb: u64,
    pub swap_free_kb: u64,
    /// Share of the last 10 s in which nothing could run for lack of memory.
    pub memory_full_avg10: Option<f64>,
    pub panes: Vec<PaneRecord>,
    pub outside: Vec<GroupSample>,
}

/// What a group of processes outside Amber uses now.
#[derive(Clone, Debug, PartialEq)]
pub struct OutsideUsage {
    pub path: PathBuf,
    pub label: String,
    pub kb: u64,
    /// CPU time used so far. `None` when the system doesn't count it.
    pub cpu_usec: Option<u64>,
}

/// The largest groups of [`outside_usage`].
pub fn outside_groups(
    cgroup_mount: &Path,
    own_root: &Path,
    uid: u32,
    limit: usize,
) -> Vec<GroupSample> {
    let mut samples: Vec<GroupSample> = outside_memory(cgroup_mount, own_root, uid)
        .map(|(_, label, kb)| GroupSample { label, kb })
        .collect();
    samples.sort_by(|a, b| b.kb.cmp(&a.kb).then_with(|| a.label.cmp(&b.label)));
    samples.truncate(limit);
    samples
}

/// Every group on this machine that isn't Amber's: the user's apps and login
/// sessions, and system services including containers.
pub fn outside_usage(cgroup_mount: &Path, own_root: &Path, uid: u32) -> Vec<OutsideUsage> {
    outside_memory(cgroup_mount, own_root, uid)
        .map(|(path, label, kb)| {
            let cpu_usec = crate::cgroup::cpu_usec(&path);
            OutsideUsage { path, label, kb, cpu_usec }
        })
        .collect()
}

/// Cached files are left out: a service that read a large file isn't what
/// fills the machine.
fn outside_memory<'a>(
    cgroup_mount: &Path,
    own_root: &'a Path,
    uid: u32,
) -> impl Iterator<Item = (PathBuf, String, u64)> + 'a {
    let children = |dir: PathBuf| -> Vec<PathBuf> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).filter(|path| path.is_dir()).collect()
    };
    let has_extension = |path: &PathBuf, wanted: &str| path.extension().is_some_and(|e| e == wanted);
    let user = cgroup_mount.join(format!("user.slice/user-{uid}.slice"));

    let mut groups = children(cgroup_mount.join("system.slice"));
    groups.extend(children(user.clone()).into_iter().filter(|path| has_extension(path, "scope")));
    for slice in children(user.join(format!("user@{uid}.service"))) {
        if has_extension(&slice, "slice") {
            groups.extend(children(slice));
        }
    }
    groups
        .into_iter()
        .filter(move |path| !own_root.starts_with(path))
        .filter_map(|path| {
            let bytes = fs::read_to_string(path.join("memory.current")).ok()?;
            let bytes = bytes.trim().parse::<u64>().ok()?;
            let cached = crate::cgroup::cached_bytes(&path);
            let label = group_label(path.file_name()?.to_str()?);
            Some((path, label, bytes.saturating_sub(cached) / 1024))
        })
}

/// A readable name for a systemd unit's group.
pub fn group_label(dir_name: &str) -> String {
    let (name, is_scope) = match dir_name.rsplit_once('.') {
        Some((name, "scope")) => (name, true),
        Some((name, "service" | "slice")) => (name, false),
        _ => (dir_name, false),
    };
    if let Some(id) = name.strip_prefix("docker-") {
        if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("docker {}", &id[..12]);
        }
    }
    let name = match name.split_once('@') {
        Some((name, _)) if !name.is_empty() => name,
        _ => name,
    };
    // Desktop apps: app-<launcher>-<app>-<number>.scope or app-<launcher>-<app>.
    let app = name.strip_prefix("app-").and_then(|rest| {
        let mut parts = rest.rsplit('-');
        if is_scope && rest.contains('-') {
            parts.next();
        }
        parts.next()
    });
    unescape(app.unwrap_or(name))
}

/// systemd writes special characters as `\xNN`. Anything that isn't a plain
/// visible character stays escaped.
fn unescape(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some(at) = rest.find("\\x") {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 2..at + 4).and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match code.filter(u8::is_ascii_graphic) {
            Some(byte) => {
                out.push(byte.into());
                rest = &rest[at + 4..];
            }
            None => {
                out.push_str("\\x");
                rest = &rest[at + 2..];
            }
        }
    }
    out + rest
}

/// `YYYY-MM-DD` in UTC. (Howard Hinnant's days-to-civil algorithm.)
fn day_name(days_since_1970: u64) -> String {
    let z = days_since_1970 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The day and part number of a history file. The part still being written has
/// no number, and names sort oldest first.
fn parse_file_name(name: &str) -> Option<(&str, Option<u32>)> {
    let stem = name.strip_suffix(".jsonl")?;
    let (day, part) = match stem.split_once('.') {
        Some((day, part)) => (day, Some(part.parse().ok()?)),
        None => (stem, None),
    };
    let is_day = day.len() == 10
        && day.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        });
    is_day.then_some((day, part))
}

/// Records that may wait for the disk. More than that are dropped.
const MAX_WAITING: usize = 32;

/// Writes the history on a thread of its own. When the machine is swapping, a
/// write can take seconds, and the caller has panes to look after.
pub struct HistoryThread {
    tell: SyncSender<Request>,
}

enum Request {
    Append(Box<HistoryRecord>, bool),
    /// Answered, once everything before it is written, with whether that failed.
    #[cfg(test)]
    Flush(mpsc::Sender<bool>),
}

impl HistoryThread {
    pub fn start(dir: PathBuf) -> Self {
        let (tell, requests) = mpsc::sync_channel(MAX_WAITING);
        let writer = HistoryWriter::new(dir);
        let started = thread::Builder::new()
            .name("memory-history".into())
            .spawn(move || write_all(writer, requests));
        if let Err(error) = started {
            eprintln!("amber daemon: could not start recording memory history: {error}");
        }
        Self { tell }
    }

    /// See [`HistoryWriter::append`]. Never waits for the disk.
    pub fn append(&self, record: HistoryRecord, incident: bool) {
        let _ = self.tell.try_send(Request::Append(Box::new(record), incident));
    }

    #[cfg(test)]
    pub fn flush(&self) -> bool {
        let (reply, answer) = mpsc::channel();
        self.tell.send(Request::Flush(reply)).unwrap();
        answer.recv().unwrap()
    }
}

fn write_all(mut writer: HistoryWriter, requests: Receiver<Request>) {
    // So that a full disk is logged once.
    let mut failed = false;
    for request in requests {
        match request {
            Request::Append(record, incident) => match writer.append(&record, incident) {
                Ok(()) => failed = false,
                Err(error) => {
                    if !std::mem::replace(&mut failed, true) {
                        eprintln!("amber daemon: could not record memory history: {error}");
                    }
                }
            },
            #[cfg(test)]
            Request::Flush(reply) => drop(reply.send(failed)),
        }
    }
}

pub struct HistoryWriter {
    dir: PathBuf,
    /// The day being written and its file.
    open: Option<(u64, File)>,
    synced_at: Option<u64>,
}

impl HistoryWriter {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, open: None, synced_at: None }
    }

    /// Add a record. During an `incident` it is also forced to disk now and
    /// then. After an error the next call starts over.
    pub fn append(&mut self, record: &HistoryRecord, incident: bool) -> io::Result<()> {
        let result = self.try_append(record, incident);
        if result.is_err() {
            self.open = None;
        }
        result
    }

    fn try_append(&mut self, record: &HistoryRecord, incident: bool) -> io::Result<()> {
        let day = record.at / 86_400;
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');

        let mut file = match self.open.take() {
            Some((open_day, file)) if open_day == day => file,
            _ => self.open_day(day)?,
        };
        if file.metadata()?.len() >= MAX_FILE_BYTES {
            drop(file);
            self.set_aside(day)?;
            file = self.open_day(day)?;
        }
        file.write_all(&line)?;
        if !incident {
            self.synced_at = None;
        } else if self.synced_at.is_none_or(|at| record.at.abs_diff(at) >= SYNC_EVERY_SECS) {
            file.sync_data()?;
            self.synced_at = Some(record.at);
        }
        self.open = Some((day, file));
        Ok(())
    }

    fn open_day(&self, day: u64) -> io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        restrict(&self.dir, 0o700)?;
        self.prune(day)?;
        let path = self.dir.join(format!("{}.jsonl", day_name(day)));
        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        restrict(&path, 0o600)?;
        // A crash can cut the last line short. Don't continue on that line.
        if file.metadata()?.len() > 0 {
            let mut last = [0];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                file.write_all(b"\n")?;
            }
        }
        Ok(file)
    }

    /// Give today's full file a number, so that a new one can start.
    fn set_aside(&self, day: u64) -> io::Result<()> {
        let day = day_name(day);
        let files = self.files()?;
        let parts = files.iter().filter_map(|name| parse_file_name(name));
        let last = parts.filter(|(d, _)| *d == day).filter_map(|(_, part)| part).max().unwrap_or(0);
        let from = self.dir.join(format!("{day}.jsonl"));
        fs::rename(from, self.dir.join(format!("{day}.{:03}.jsonl", last + 1)))
    }

    /// Drop what is too old, then the oldest files until a full new one fits.
    fn prune(&self, today: u64) -> io::Result<()> {
        let oldest_kept = day_name(today.saturating_sub(KEEP_DAYS - 1));
        let current = format!("{}.jsonl", day_name(today));
        let mut kept = Vec::new();
        for name in self.files()? {
            let path = self.dir.join(&name);
            if name[..10] < oldest_kept[..] {
                fs::remove_file(path)?;
            } else if name != current {
                kept.push((fs::metadata(&path)?.len(), path));
            }
        }
        let mut total: u64 = kept.iter().map(|(size, _)| size).sum();
        for (size, path) in kept {
            if total <= MAX_TOTAL_BYTES - MAX_FILE_BYTES {
                break;
            }
            fs::remove_file(path)?;
            total -= size;
        }
        Ok(())
    }

    /// History files, oldest first. Anything else in the folder is not ours.
    fn files(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            names.extend(name.to_str().filter(|n| parse_file_name(n).is_some()).map(String::from));
        }
        names.sort();
        Ok(names)
    }
}

/// Keep other users out. Which programs run is nobody else's business.
fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-24 00:00:00 UTC.
    const DAY: u64 = 1_798_070_400;

    fn record(at: u64) -> HistoryRecord {
        HistoryRecord {
            at,
            total_kb: 32_000_000,
            available_kb: 9_000_000,
            swap_free_kb: 1,
            memory_full_avg10: Some(1.5),
            panes: vec![PaneRecord { slot: 3, name: "amber-1-1-0-a".into(), kb: 7, swap_kb: 0 }],
            outside: vec![GroupSample { label: "google-chrome".into(), kb: 5 }],
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A pipe nobody reads from takes a few records and then blocks forever.
    #[test]
    #[cfg(unix)]
    fn a_disk_that_hangs_does_not_hold_up_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{}.jsonl", day_name(DAY / 86_400)));
        let made = std::process::Command::new("mkfifo").arg(&path).status().unwrap();
        assert!(made.success());
        let history = HistoryThread::start(dir.path().into());
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            (0..5_000).for_each(|_| history.append(record(DAY), false));
            done.send(()).unwrap();
        });
        finished.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
    }

    #[test]
    fn group_labels_are_program_names() {
        let id = "18cd5e5b6eed7b309f80ecfe38e381c3cbe06a4ab61228ccc28b81fda886fdb9";
        for (dir, label) in [
            ("app-gnome-google\\x2dchrome-1234.scope", "google-chrome"),
            ("org.gnome.Shell@wayland.service", "org.gnome.Shell"),
            (&format!("docker-{id}.scope"), "docker 18cd5e5b6eed"),
            ("run-rf77.scope", "run-rf77"),
            ("app-org.gnome.Nautilus-77.scope", "org.gnome.Nautilus"),
            ("snap.firefox.firefox-9f3c.scope", "snap.firefox.firefox-9f3c"),
            ("gdm.service", "gdm"),
            // Broken escapes stay as they are.
            ("a\\x2.service", "a\\x2"),
            ("a\\xff\\x0ab.service", "a\\xff\\x0ab"),
        ] {
            assert_eq!(group_label(dir), label, "{dir}");
        }
    }

    #[test]
    fn outside_groups_are_the_largest_ones_without_amber() {
        let mount = tempfile::tempdir().unwrap();
        let user = mount.path().join("user.slice/user-1000.slice");
        let add = |path: &Path, kb: u64| {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("memory.current"), format!("{}\n", kb * 1024)).unwrap();
        };
        let apps = user.join("user@1000.service/app.slice");
        let own = apps.join("amber.service");
        add(&own, 9_000);
        add(&apps.join("app-gnome-google\\x2dchrome-1.scope"), 500);
        add(&apps.join("app-gnome-code-2.scope"), 400);
        add(&user.join("user@1000.service/session.slice/org.gnome.Shell@wayland.service"), 300);
        add(&user.join("session-4.scope"), 200);
        add(&mount.path().join("system.slice/docker.service"), 600);
        add(&mount.path().join("system.slice/cron.service"), 1);
        // Large only because of files the kernel can drop.
        let reader = mount.path().join("system.slice/backup.service");
        add(&reader, 7_000);
        let stat = "anon 0\ninactive_file 5120000\nactive_file 2048000\n";
        std::fs::write(reader.join("memory.stat"), stat).unwrap();
        // Someone else's, and one without a readable figure.
        add(&mount.path().join("user.slice/user-1001.slice/session-9.scope"), 8_000);
        std::fs::create_dir_all(mount.path().join("system.slice/odd.service")).unwrap();

        let groups = outside_groups(mount.path(), &own, 1000, 5);
        let seen: Vec<(&str, u64)> = groups.iter().map(|g| (g.label.as_str(), g.kb)).collect();
        assert_eq!(
            seen,
            [
                ("docker", 600),
                ("google-chrome", 500),
                ("code", 400),
                ("org.gnome.Shell", 300),
                ("session-4", 200),
            ]
        );
    }

    #[test]
    fn outside_usage_adds_cpu_time_where_it_is_known() {
        let mount = tempfile::tempdir().unwrap();
        for (unit, cpu) in [("a.service", Some("usage_usec 5000\n")), ("b.service", None)] {
            let group = mount.path().join("system.slice").join(unit);
            std::fs::create_dir_all(&group).unwrap();
            std::fs::write(group.join("memory.current"), "1048576\n").unwrap();
            if let Some(cpu) = cpu {
                std::fs::write(group.join("cpu.stat"), cpu).unwrap();
            }
        }
        let mut usage = outside_usage(mount.path(), &mount.path().join("x"), 1000);
        usage.sort_by(|a, b| a.label.cmp(&b.label));
        let seen: Vec<_> = usage.iter().map(|u| (u.label.as_str(), u.kb, u.cpu_usec)).collect();
        assert_eq!(seen, [("a", 1024, Some(5000)), ("b", 1024, None)]);
        assert_eq!(usage[0].path, mount.path().join("system.slice/a.service"));
    }

    #[test]
    fn records_go_to_one_file_a_day_and_can_be_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = HistoryWriter::new(dir.path().join("memory-history"));
        writer.append(&record(DAY - 1), false).unwrap();
        writer.append(&record(DAY), false).unwrap();
        writer.append(&record(DAY + 86_399), true).unwrap();
        let dir = dir.path().join("memory-history");
        assert_eq!(files(&dir), ["2026-12-23.jsonl", "2026-12-24.jsonl"]);
        let body = std::fs::read_to_string(dir.join("2026-12-24.jsonl")).unwrap();
        let read: Vec<HistoryRecord> =
            body.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(read, [record(DAY), record(DAY + 86_399)]);
    }

    #[test]
    fn a_line_cut_off_by_a_crash_does_not_swallow_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("2026-12-24.jsonl");
        std::fs::write(&path, "{\"at\":17").unwrap();
        HistoryWriter::new(dir.path().into()).append(&record(DAY), false).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        let last: HistoryRecord = serde_json::from_str(body.lines().last().unwrap()).unwrap();
        assert_eq!(last, record(DAY));
    }

    #[test]
    fn history_keeps_two_weeks_and_64_mib() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = HistoryWriter::new(dir.path().into());
        for day in 0..20 {
            writer.append(&record(DAY + day * 86_400), false).unwrap();
        }
        let kept = files(dir.path());
        assert_eq!(kept.len(), 14);
        assert_eq!(kept.last().unwrap(), "2027-01-12.jsonl");

        // Sparse files: the size counts, not what is on disk.
        let grow = |name: &str, mib: u64| {
            let file = std::fs::OpenOptions::new().append(true).open(dir.path().join(name));
            file.unwrap().set_len(mib << 20).unwrap();
        };
        grow(&kept[0], 30);
        grow(&kept[1], 30);
        grow(&kept[2], 30);
        // Not ours, so not ours to delete.
        std::fs::write(dir.path().join("notes.txt"), "keep").unwrap();
        writer.append(&record(DAY + 20 * 86_400), false).unwrap();
        let left = files(dir.path());
        assert!(!left.contains(&kept[1]) && left.contains(&kept[2]), "{left:?}");
        assert!(left.contains(&"2027-01-13.jsonl".to_string()));
        assert!(left.contains(&"notes.txt".to_string()));
    }

    /// Below 20% free there is a record a second. A whole day of that is over
    /// 64 MiB, and the newest records matter most.
    #[test]
    fn one_very_long_day_stays_bounded_and_keeps_its_newest_records() {
        let dir = tempfile::tempdir().unwrap();
        let today = dir.path().join("2026-12-24.jsonl");
        let mut last = Vec::new();
        for part in 0..4 {
            let mut writer = HistoryWriter::new(dir.path().into());
            writer.append(&record(DAY + part * 10), true).unwrap();
            let file = std::fs::OpenOptions::new().append(true).open(&today).unwrap();
            file.set_len(33 << 20).unwrap();
            writer.append(&record(DAY + part * 10 + 1), true).unwrap();
            last = files(dir.path());
        }
        assert_eq!(last.last().unwrap(), "2026-12-24.jsonl");
        let total: u64 = last
            .iter()
            .map(|name| std::fs::metadata(dir.path().join(name)).unwrap().len())
            .sum();
        assert!(total <= 64 << 20, "{last:?} {total}");
        let body = std::fs::read_to_string(&today).unwrap();
        let newest: HistoryRecord = serde_json::from_str(body.lines().last().unwrap()).unwrap();
        assert_eq!(newest, record(DAY + 31));
    }

    #[cfg(unix)]
    #[test]
    fn history_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("memory-history");
        // Even when the folder was there before, with wider access.
        std::fs::create_dir(&history).unwrap();
        std::fs::set_permissions(&history, std::fs::Permissions::from_mode(0o755)).unwrap();
        HistoryWriter::new(history.clone()).append(&record(DAY), false).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&history), 0o700);
        assert_eq!(mode(&history.join("2026-12-24.jsonl")), 0o600);
    }
}
