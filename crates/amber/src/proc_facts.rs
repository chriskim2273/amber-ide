//! What the task manager shows about one process.
//!
//! Arguments and environments can hold passwords. The only thing ever taken
//! from a command line is the file name of a script that exists.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAX_SCRIPT_CHARS: usize = 64;
/// Enough to find the script. A command line can be megabytes long.
#[cfg(target_os = "linux")]
const MAX_ARGV_BYTES: u64 = 16 * 1024;
#[cfg(target_os = "linux")]
const MAX_OPEN_FILES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcSample {
    pub pid: u32,
    pub ppid: u32,
    /// Together with `pid` this names one process for good: ids are reused.
    pub start_time: u64,
    pub name: String,
    pub rss_kb: u64,
    /// CPU time used so far, in units of [`ticks_per_second`].
    pub cpu_ticks: u64,
    /// Stopped by a signal until someone continues it.
    pub paused: bool,
    /// Processes of one command have the same one.
    pub group: u32,
    /// Another group has the terminal, so keys don't get here.
    pub in_background: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub script: Option<String>,
    pub folder: Option<PathBuf>,
}

/// Without characters that could control a terminal.
pub fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Look up processes by id. Ones that ended, or are ending, are left out.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn sample(pids: &[u32]) -> Vec<ProcSample> {
    pids.iter().filter_map(|&pid| sample_one(pid)).collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn sample(_pids: &[u32]) -> Vec<ProcSample> {
    Vec::new()
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct Stat {
    pub name: String,
    pub ppid: u32,
    pub cpu_ticks: u64,
    pub start_time: u64,
    pub paused: bool,
    pub group: u32,
    /// The group that has the terminal, if there is a terminal.
    pub in_front: Option<u32>,
}

/// `/proc/<pid>/stat`. The name is in brackets, may itself contain brackets and
/// spaces, and can be cut in the middle of a character.
#[cfg(target_os = "linux")]
pub(crate) fn parse_stat(line: &[u8]) -> Option<Stat> {
    let line = String::from_utf8_lossy(line);
    let (open, close) = (line.find('(')?, line.rfind(')')?);
    let name = line.get(open + 1..close)?.to_string();
    let fields: Vec<&str> = line[close + 1..].split_whitespace().collect();
    let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
    Some(Stat {
        name,
        paused: *fields.first()? == "T",
        ppid: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.parse().ok()?,
        in_front: fields.get(5)?.parse().ok().filter(|group| *group > 0),
        cpu_ticks: number(11)? + number(12)?,
        start_time: number(19)?,
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn read_stat(pid: u32) -> Option<Stat> {
    parse_stat(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(target_os = "linux")]
fn sample_one(pid: u32) -> Option<ProcSample> {
    let stat = read_stat(pid)?;
    // Resident pages. `smaps_rollup` is exact but far too slow every second.
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    if pages == 0 {
        return None; // Already dying, or dead and not collected yet.
    }
    // Node names its main thread, so the process looks like "MainThread".
    let mut name = stat.name;
    if name == "MainThread" {
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            if let Some(file) = exe.file_name() {
                name = file.to_string_lossy().trim_end_matches(" (deleted)").to_string();
            }
        }
    }
    Some(ProcSample {
        pid,
        ppid: stat.ppid,
        start_time: stat.start_time,
        name: printable(&name),
        rss_kb: pages * page_kb(),
        cpu_ticks: stat.cpu_ticks,
        paused: stat.paused,
        group: stat.group,
        in_background: stat.in_front.is_some_and(|front| front != stat.group),
    })
}

#[cfg(target_os = "linux")]
fn page_kb() -> u64 {
    // Safety: sysconf only reads a constant.
    match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        bytes if bytes > 0 => bytes as u64 / 1024,
        _ => 4,
    }
}

#[cfg(target_os = "macos")]
fn sample_one(pid: u32) -> Option<ProcSample> {
    let info = crate::procinfo::bsdinfo(pid)?;
    let task = crate::procinfo::taskinfo(pid)?;
    Some(ProcSample {
        pid,
        ppid: info.pbi_ppid,
        start_time: crate::procinfo::process_start_time(pid)?,
        name: printable(&crate::procinfo::cstr_field(&info.pbi_comm)),
        rss_kb: task.pti_resident_size / 1024,
        cpu_ticks: mach_to_micros(task.pti_total_user.saturating_add(task.pti_total_system)),
        paused: info.pbi_status == libc::SSTOP,
        group: info.pbi_pgid,
        in_background: info.e_tpgid != 0 && info.e_tpgid != info.pbi_pgid,
    })
}

/// The kernel counts CPU time in Mach units, whose length depends on the chip.
#[cfg(target_os = "macos")]
fn mach_to_micros(units: u64) -> u64 {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }
    let mut base = Timebase { numer: 0, denom: 0 };
    // Safety: fills in the two numbers of `base`.
    if unsafe { mach_timebase_info(&mut base) } != 0 || base.denom == 0 {
        return units / 1000;
    }
    (u128::from(units) * u128::from(base.numer) / u128::from(base.denom) / 1000) as u64
}

#[cfg(target_os = "linux")]
pub fn ticks_per_second() -> u64 {
    // Safety: sysconf only reads a constant.
    match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        ticks if ticks > 0 => ticks as u64,
        _ => 100,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn ticks_per_second() -> u64 {
    1_000_000
}

/// How long a process has been running, from its `start_time`.
#[cfg(target_os = "linux")]
pub fn age_seconds(start_time: u64) -> Option<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    Some((seconds as u64).saturating_sub(start_time / ticks_per_second()))
}

/// How long a process has been running, from its `start_time`.
#[cfg(not(target_os = "linux"))]
pub fn age_seconds(start_time: u64) -> Option<u64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((now.as_micros() as u64).saturating_sub(start_time) / 1_000_000)
}

#[derive(Clone, Copy, PartialEq)]
enum Interpreter {
    Shell,
    Php,
    Other,
}

fn interpreter(program: &str) -> Option<Interpreter> {
    let python = program
        .strip_prefix("python")
        .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'));
    match program {
        "sh" | "bash" | "zsh" | "dash" | "fish" => Some(Interpreter::Shell),
        "php" => Some(Interpreter::Php),
        "node" | "bun" | "deno" | "ruby" | "perl" => Some(Interpreter::Other),
        _ if python => Some(Interpreter::Other),
        _ => None,
    }
}

/// The value of these options is the next argument, not the script.
fn takes_a_value(kind: Interpreter, option: &str) -> bool {
    match kind {
        Interpreter::Shell => {
            matches!(option, "-o" | "+o" | "-O" | "+O" | "-C" | "--rcfile" | "--init-file" | "--init-command")
        }
        Interpreter::Php => matches!(option, "-c" | "-d" | "-z"),
        Interpreter::Other => matches!(
            option,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" | "-W" | "-X"
        ),
    }
}

/// These run code or a module from the command line, so there is no script.
fn runs_no_file(kind: Interpreter, option: &str) -> bool {
    if option == "-" {
        return true;
    }
    if let Some(long) = option.strip_prefix("--") {
        return matches!(long.split('=').next(), Some("eval" | "print" | "command" | "run"));
    }
    let Some(letters) = option.strip_prefix('-') else { return false };
    match kind {
        Interpreter::Shell => letters.contains(['c', 's']),
        Interpreter::Php => letters.starts_with(['r', 'B', 'R', 'E']),
        // Python's -W and -X carry their value in the same word.
        Interpreter::Other => {
            !letters.starts_with(['W', 'X']) && letters.contains(['c', 'e', 'E', 'p', 'm'])
        }
    }
}

/// The file name of the script an interpreter runs. "node" alone says nothing.
/// Returned only if the file exists, so no other argument can slip through.
pub fn script_name(argv: &[String], cwd: &Path) -> Option<String> {
    let (program, arguments) = argv.split_first()?;
    let program = program.rsplit('/').next()?;
    let kind = interpreter(program.strip_prefix('-').unwrap_or(program))?;
    let mut arguments = arguments.iter();
    let script = loop {
        let argument = arguments.next()?;
        if runs_no_file(kind, argument) {
            return None;
        }
        if takes_a_value(kind, argument) {
            arguments.next()?;
        } else if !argument.starts_with(['-', '+']) {
            break cwd.join(argument);
        }
    };
    if !std::fs::metadata(&script).is_ok_and(|file| file.is_file()) {
        return None;
    }
    let name = printable(&script.file_name()?.to_string_lossy());
    let name: String = name.chars().take(MAX_SCRIPT_CHARS).collect();
    (!name.is_empty()).then_some(name)
}

/// Slower to find out than [`sample`], so only for panes someone looks at.
pub fn details(pid: u32) -> Details {
    let folder = crate::procinfo::cwd_of(pid);
    let script = folder.as_deref().and_then(|cwd| script_name(&command_line(pid), cwd));
    Details { script, folder }
}

#[cfg(target_os = "linux")]
fn command_line(pid: u32) -> Vec<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    if let Ok(file) = std::fs::File::open(format!("/proc/{pid}/cmdline")) {
        let _ = file.take(MAX_ARGV_BYTES).read_to_end(&mut bytes);
    }
    bytes.split(|&b| b == 0).map(|word| String::from_utf8_lossy(word).into_owned()).collect()
}

#[cfg(not(target_os = "linux"))]
fn command_line(_pid: u32) -> Vec<String> {
    Vec::new()
}

/// The TCP ports each process listens on. Processes without one are left out.
#[cfg(target_os = "linux")]
pub fn listening_ports(pids: &[u32]) -> HashMap<u32, Vec<u16>> {
    // Containers have their own network, and their own table.
    let mut networks: HashMap<PathBuf, HashMap<u64, u16>> = HashMap::new();
    let mut found = HashMap::new();
    for &pid in pids {
        let Ok(network) = std::fs::read_link(format!("/proc/{pid}/ns/net")) else { continue };
        let listeners = networks.entry(network).or_insert_with(|| {
            ["tcp", "tcp6"]
                .iter()
                .filter_map(|table| std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).ok())
                .flat_map(|table| parse_listeners(&table))
                .collect()
        });
        if listeners.is_empty() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        let mut ports: Vec<u16> = files
            .take(MAX_OPEN_FILES)
            .filter_map(|file| std::fs::read_link(file.ok()?.path()).ok())
            .filter_map(|target| {
                let socket = target.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
                listeners.get(&socket.parse::<u64>().ok()?).copied()
            })
            .collect();
        ports.sort_unstable();
        ports.dedup();
        if !ports.is_empty() {
            found.insert(pid, ports);
        }
    }
    found
}

#[cfg(not(target_os = "linux"))]
pub fn listening_ports(_pids: &[u32]) -> HashMap<u32, Vec<u16>> {
    HashMap::new()
}

/// Socket number and port of every listening line in `/proc/<pid>/net/tcp`.
#[cfg(target_os = "linux")]
fn parse_listeners(table: &str) -> Vec<(u64, u16)> {
    const LISTENING: &str = "0A";
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if *fields.get(3)? != LISTENING {
                return None;
            }
            let port = u16::from_str_radix(fields[1].rsplit(':').next()?, 16).ok()?;
            Some((fields.get(9)?.parse().ok()?, port))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &[&str]) -> Vec<String> {
        line.iter().map(|word| word.to_string()).collect()
    }

    #[cfg(target_os = "linux")]
    fn stat_line(name: &str, state: char) -> Vec<u8> {
        // pid (name) state ppid pgrp session tty tpgid flags minflt cminflt
        // majflt cmajflt utime stime cutime cstime prio nice threads itreal start
        format!("42 ({name}) {state} 7 42 42 0 -1 4194304 1 2 3 4 150 50 6 7 20 0 1 0 98765 1 2").into_bytes()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_with_brackets_does_not_shift_the_fields() {
        let stat = parse_stat(&stat_line("a) S 1 (b", 'R')).unwrap();
        assert_eq!(stat.name, "a) S 1 (b");
        assert_eq!((stat.ppid, stat.cpu_ticks, stat.start_time), (7, 200, 98765));
        assert_eq!((stat.group, stat.in_front), (42, None), "it has no terminal");
        assert!(parse_stat(b"").is_none());
        assert!(parse_stat(b"42 (cut").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_stopped_process_is_paused() {
        assert!(parse_stat(&stat_line("x", 'T')).unwrap().paused);
        for state in ['t', 'S', 'R', 'D', 'Z'] {
            assert!(!parse_stat(&stat_line("x", state)).unwrap().paused, "{state}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_cut_inside_a_character_is_still_a_process() {
        let mut line = stat_line("NAME", 'S');
        let at = line.windows(4).position(|w| w == b"NAME").unwrap();
        line.splice(at..at + 4, [b'e', 0xCC, 0x1B, b'[', b'2', b'J']);
        let stat = parse_stat(&line).unwrap();
        assert_eq!(stat.start_time, 98765);
        assert_eq!(printable(&stat.name), "e\u{FFFD}[2J");
    }

    #[test]
    fn a_script_is_named_by_its_file() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["vite.js", "app.js", "hook.js", "x.sh", "hunter2.py"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        let named = |line: &[&str]| script_name(&argv(line), dir.path());
        let absolute = dir.path().join("vite.js");

        for (line, script) in [
            (&["node", "--max-old-space-size=4096", "./vite.js", "--token", "hunter2"][..], "vite.js"),
            (&["/usr/bin/node", absolute.to_str().unwrap()], "vite.js"),
            (&["node", "-r", "./hook.js", "app.js"], "app.js"),
            (&["node", "--import", "./hook.js", "--", "app.js"], "app.js"),
            (&["python3.12", "-u", "-X", "dev", "-Wignore", "hunter2.py"], "hunter2.py"),
            (&["bash", "-e", "-o", "pipefail", "x.sh"], "x.sh"),
            (&["-bash", "x.sh"], "x.sh"),
        ] {
            assert_eq!(named(line).as_deref(), Some(script), "{line:?}");
        }
    }

    #[test]
    fn nothing_but_an_existing_script_is_ever_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), "").unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        for line in [
            &["python3", "-m", "http.server"][..],
            &["bash", "-c", "echo hunter2"],
            &["bash", "-lc", "app.js"],
            &["node", "-e", "app.js"],
            &["node", "--eval=1", "app.js"],
            &["node", "-pe", "app.js"],
            &["perl", "-ne", "app.js"],
            &["python3", "missing.py", "hunter2"],
            &["python3", "folder"],
            &["python3", "-"],
            &["python3"],
            &["node", "-r"],
            // Not an interpreter: its arguments are none of our business.
            &["curl", "app.js"],
            &["npm run hunter2"],
            &[],
        ] {
            assert_eq!(script_name(&argv(line), dir.path()), None, "{line:?}");
        }
    }

    #[test]
    fn a_script_name_is_short_and_printable() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}\u{1b}[2J.js", "a".repeat(80));
        std::fs::write(dir.path().join(&long), "").unwrap();
        assert_eq!(script_name(&argv(&["node", &long]), dir.path()), Some("a".repeat(64)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listening_line_gives_its_port_and_socket() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 555 1 0 100 0 0 10 0\n\
            1: 0100007F:1436 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 556 1 0 100 0 0 10 0\n\
            2: 00000000000000000000000000000000:0050 0:0 0A 0:0 0:0 0 0 0 557 1\n\
            garbage\n";
        assert_eq!(parse_listeners(table), [(555, 5173), (557, 80)]);
    }

    #[cfg(target_os = "linux")]
    mod live {
        use super::*;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        struct Reaped(Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        fn eventually(what: &str, mut check: impl FnMut() -> bool) {
            let end = Instant::now() + Duration::from_secs(5);
            while !check() {
                assert!(Instant::now() < end, "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn a_process_reports_the_port_it_listens_on() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let me = std::process::id();
            assert!(listening_ports(&[me])[&me].contains(&port));
            drop(listener);
            assert!(!listening_ports(&[me]).get(&me).is_some_and(|ports| ports.contains(&port)));
        }

        #[test]
        fn a_stopped_child_is_paused_and_a_finished_one_is_gone() {
            let mut child = Reaped(Command::new("sleep").arg("60").spawn().unwrap());
            let pid = child.0.id();
            eventually("sleep starts", || sample(&[pid]).first().is_some_and(|p| p.name == "sleep"));
            let seen = &sample(&[pid])[0];
            assert_eq!(seen.ppid, std::process::id());
            assert!(!seen.paused && seen.rss_kb > 0);
            assert!(age_seconds(seen.start_time).unwrap() < 60);

            // Safety: a signal to our own child.
            unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
            eventually("it is paused", || sample(&[pid])[0].paused);
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            // It stays a zombie until it's waited for.
            eventually("it is gone", || sample(&[pid]).is_empty());
            let _ = child.0.wait();
        }

        #[test]
        fn arguments_stay_out_of_the_details() {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("job.sh");
            std::fs::write(&script, "read line\n").unwrap();
            let child = Reaped(
                Command::new("bash")
                    .args(["job.sh", "--password", "hunter2"])
                    .env("SECRET", "hunter2")
                    .current_dir(dir.path())
                    .stdin(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let pid = child.0.id();
            eventually("the script starts", || details(pid).script.is_some());
            let found = details(pid);
            assert_eq!(found.script.as_deref(), Some("job.sh"));
            assert_eq!(found.folder.as_deref(), Some(dir.path().canonicalize().unwrap().as_path()));
            assert!(!format!("{found:?} {:?}", sample(&[pid])).contains("hunter2"));
        }
    }
}
