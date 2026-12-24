//! `amber top`: panes and their processes in a terminal.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use amber_core::tasks::{PaneTasks, TaskProcess, TaskSignal, TasksReport};

use crate::pane_limit::format_memory;
use crate::proc_facts::printable;
use crate::task_actions::Request;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Cpu,
    Memory,
    Name,
    Processes,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Sort::Cpu => Sort::Memory,
            Sort::Memory => Sort::Name,
            Sort::Name => Sort::Processes,
            Sort::Processes => Sort::Cpu,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Sort::Cpu => "CPU",
            Sort::Memory => "memory",
            Sort::Name => "name",
            Sort::Processes => "processes",
        }
    }
}

/// A line of the list: a pane, or one of its processes with its start time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub pane: String,
    pub process: Option<(u32, u64)>,
}

#[derive(Default)]
pub struct View {
    pub sort: Sort,
    pub open: HashSet<String>,
    /// Names people gave their panes.
    pub titles: HashMap<String, String>,
    pub message: Option<String>,
    selected: Option<Row>,
    /// Where the selected line was, for when it goes away.
    position: usize,
    question: Option<Question>,
}

struct Question {
    text: String,
    request: Request,
    /// Processes it would reach with everything it started.
    count: usize,
}

pub enum Step {
    Stay,
    /// Ask the daemon for the list again: another pane was opened.
    Refresh,
    Ask(Request),
    Quit,
}

pub fn cpu_label(cpu: Option<u32>) -> String {
    cpu.map_or("-".into(), |cpu| format!("{}%", cpu.saturating_add(5) / 10))
}

/// The program with its script. Nothing in it can control a terminal.
fn program(process: &TaskProcess) -> String {
    match &process.script {
        Some(script) => printable(&format!("{} {script}", process.name)),
        None => printable(&process.name),
    }
}

fn pane_title(pane: &str, view: &View) -> String {
    printable(view.titles.get(pane).map_or(pane, String::as_str))
}

/// The same words as in the app and on the simple page.
fn question_text(action: TaskSignal, it: &str, pane: &str, agent: bool, shell: bool) -> String {
    let (title, text) = match action {
        TaskSignal::Interrupt if agent => (
            format!("Interrupt {it}?"),
            format!("The agent quits and leaves a shell in {pane}. Its conversation stays saved."),
        ),
        TaskSignal::Interrupt => {
            (format!("Interrupt {it}?"), format!("This is like pressing Ctrl-C in {pane}."))
        }
        TaskSignal::ForceEnd => (
            format!("Force end {it}?"),
            format!("{it} in {pane} stops at once. Unsaved work is lost."),
        ),
        _ => (format!("End {it}?"), format!("{it} in {pane} is asked to finish.")),
    };
    let ends = matches!(action, TaskSignal::End | TaskSignal::ForceEnd);
    let more = if ends && agent {
        " Amber then starts it again with the same conversation. To stop it and free its memory, \
         freeze the pane instead."
    } else if ends && shell {
        " This is the pane's shell. Ending it closes the pane."
    } else {
        ""
    };
    format!("{title} {text}{more}")
}

fn sorted_panes(report: &TasksReport, sort: Sort) -> Vec<&PaneTasks> {
    let mut panes: Vec<&PaneTasks> = report.panes.iter().collect();
    // What wasn't measured comes last.
    panes.sort_by(|a, b| {
        let order = match sort {
            Sort::Cpu => Reverse(a.cpu).cmp(&Reverse(b.cpu)),
            Sort::Memory => Reverse(a.memory_kb).cmp(&Reverse(b.memory_kb)),
            Sort::Name => std::cmp::Ordering::Equal,
            Sort::Processes => b.process_count.cmp(&a.process_count),
        };
        order.then_with(|| (a.slot, &a.name).cmp(&(b.slot, &b.name)))
    });
    panes
}

/// The processes of a pane, each below the one that started it.
fn process_lines(pane: &PaneTasks, sort: Sort) -> Vec<(usize, &TaskProcess)> {
    let mut processes: Vec<&TaskProcess> = pane.processes.iter().flatten().collect();
    match sort {
        Sort::Cpu => processes.sort_by_key(|p| (Reverse(p.cpu), p.pid)),
        Sort::Name => processes.sort_by(|a, b| (&a.name, a.pid).cmp(&(&b.name, b.pid))),
        Sort::Memory | Sort::Processes => {
            processes.sort_by_key(|p| (Reverse(p.memory_kb), p.pid));
        }
    }
    let listed: HashSet<u32> = processes.iter().map(|p| p.pid).collect();
    let is_top = |p: &&&TaskProcess| p.parent == p.pid || !listed.contains(&p.parent);
    let mut waiting: Vec<(usize, &TaskProcess)> =
        processes.iter().rev().filter(is_top).map(|p| (0, *p)).collect();
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    while let Some((depth, process)) = waiting.pop() {
        if !seen.insert(process.pid) {
            continue;
        }
        lines.push((depth, process));
        let children = processes.iter().rev().filter(|p| p.parent == process.pid);
        waiting.extend(children.map(|child| (depth + 1, *child)));
    }
    lines
}

/// How many processes a tree has, the first one included.
fn tree_size(pane: &PaneTasks, pid: u32) -> usize {
    let mut found = vec![pid];
    let mut next = 0;
    while let Some(&parent) = found.get(next) {
        next += 1;
        for process in pane.processes.iter().flatten() {
            if process.parent == parent && !found.contains(&process.pid) {
                found.push(process.pid);
            }
        }
    }
    found.len()
}

/// Every line of the list with what it stands for.
fn lines(report: &TasksReport, view: &View) -> Vec<(Option<Row>, String)> {
    let line = |cpu, memory: Option<u64>, count: String, text: String| {
        let memory = memory.map_or("-".into(), format_memory);
        format!("{:>6} {memory:>10} {count:>8}  {text}", cpu_label(cpu))
    };
    let mut lines = Vec::new();
    for pane in sorted_panes(report, view.sort) {
        let open = view.open.contains(&pane.name);
        let mut text = format!("{} ", if open { '-' } else { '+' });
        if pane.slot > 0 {
            text += &format!("#{} ", pane.slot);
        }
        text += &pane_title(&pane.name, view);
        for (count, label) in
            [(pane.paused_count, "paused"), (pane.left_behind_count, "left behind")]
        {
            if count > 0 {
                text += &format!("  [{count} {label}]");
            }
        }
        let row = Row { pane: pane.name.clone(), process: None };
        lines.push((
            Some(row),
            line(pane.cpu, pane.memory_kb, pane.process_count.to_string(), text),
        ));
        if !open {
            continue;
        }
        for (depth, process) in process_lines(pane, view.sort) {
            // Deep trees stay readable.
            let mut text = format!("  {}{}", "  ".repeat(depth.min(12)), program(process));
            for port in &process.ports {
                text += &format!(" :{port}");
            }
            if process.paused {
                text += "  [paused]";
            }
            if process.left_behind {
                text += "  [left behind]";
            }
            let row = Row {
                pane: pane.name.clone(),
                process: Some((process.pid, process.start_time)),
            };
            let id = process.pid.to_string();
            lines.push((Some(row), line(process.cpu, Some(process.memory_kb), id, text)));
        }
        if pane.not_listed > 0 {
            let more = format!("  and {} smaller ones", pane.not_listed);
            lines.push((None, line(None, None, String::new(), more)));
        }
    }
    lines
}

fn header(report: &TasksReport) -> [String; 2] {
    let machine = &report.machine;
    let used = |total: Option<u64>, free: Option<u64>| match (total, free) {
        (Some(total), Some(free)) => {
            let used = total.saturating_sub(free);
            format!("{} of {}", format_memory(used), format_memory(total))
        }
        _ => "-".into(),
    };
    [
        format!(
            "CPU {} of {} cores   memory {}   swap {}",
            cpu_label(machine.cpu),
            machine.cores,
            used(machine.total_kb, machine.available_kb),
            used(machine.swap_total_kb, machine.swap_free_kb),
        ),
        format!("{:>6} {:>10} {:>8}  PANE", "CPU", "MEMORY", "COUNT/ID"),
    ]
}

/// The whole table, for a file or another program.
pub fn table(report: &TasksReport, view: &View) -> Vec<String> {
    let rows = lines(report, view).into_iter().map(|(_, line)| line);
    header(report).into_iter().chain(rows).collect()
}

/// At most `height` lines, none wider than `width` columns.
pub fn render(report: &TasksReport, view: &View, width: usize, height: usize) -> Vec<String> {
    let mut footer = match (&view.question, &view.message) {
        (Some(question), _) => {
            let all = match question.count {
                0 | 1 => String::new(),
                count => format!("   a: yes, with the {} it started", count - 1),
            };
            let mut footer = wrap(&question.text, width);
            footer.extend(wrap(&format!("y: yes{all}   any other key: no"), width));
            footer
        }
        (None, Some(message)) => wrap(message, width),
        (None, None) => vec![format!(
            "arrows move  enter open/close  s sort (by {})  e end  E force end  q quit",
            view.sort.label()
        )],
    };
    let mut lines = lines(report, view);
    if lines.is_empty() {
        lines.push((None, "No panes.".into()));
    }
    let head = header(report);
    // The answer to a question matters more than the list above it.
    footer.truncate(height);
    let space = height.saturating_sub(head.len() + footer.len());
    let selected = selected_index(&lines, view);
    let first = selected.saturating_sub(space / 2).min(lines.len().saturating_sub(space));
    let body = lines.iter().enumerate().skip(first).take(space).map(|(index, (_, line))| {
        format!("{} {line}", if index == selected { '>' } else { ' ' })
    });
    let head = head.into_iter().map(|line| format!("  {line}"));
    let mut screen: Vec<String> = head.chain(body).collect();
    screen.truncate(height - footer.len());
    screen.resize(height - footer.len(), String::new());
    screen.extend(footer);
    screen.iter().map(|line| cut(line, width)).collect()
}

fn selected_index(lines: &[(Option<Row>, String)], view: &View) -> usize {
    let line_of = |wanted: &Row| lines.iter().position(|(row, _)| row.as_ref() == Some(wanted));
    let found = view.selected.as_ref().and_then(|selected| {
        // The pane of a process that ended is the next best.
        let pane = || Row { process: None, ..selected.clone() };
        line_of(selected).or_else(|| line_of(&pane()))
    });
    found.unwrap_or(view.position.min(lines.len().saturating_sub(1)))
}

/// Terminal columns of a character. Marks that combine with the one before are
/// counted too, so a line can end early but never late.
fn columns(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115F
        | 0x231A..=0x231B
        | 0x23E9..=0x23F3
        | 0x25FD..=0x25FE
        | 0x2614..=0x27BF
        | 0x2B1B..=0x2B55
        | 0x2E80..=0xA4CF
        | 0xA960..=0xA97F
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x16FE0..=0x1B2FF
        | 0x1F000..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

fn cut(line: &str, width: usize) -> String {
    let mut used = 0;
    let fits = |c: &char| {
        used += columns(*c);
        used <= width
    };
    line.chars().take_while(fits).collect()
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let size = |text: &str| text.chars().map(columns).sum::<usize>();
    let mut lines = vec![String::new()];
    for word in text.split(' ') {
        let last = lines.last_mut().expect("never empty");
        if !last.is_empty() && size(last) + 1 + size(word) > width {
            lines.push(word.into());
        } else {
            if !last.is_empty() {
                last.push(' ');
            }
            last.push_str(word);
        }
    }
    lines
}

/// Act on what was typed.
pub fn key(view: &mut View, report: &TasksReport, bytes: &[u8]) -> Step {
    let mut rest = bytes;
    let mut result = Step::Stay;
    while let Some((&first, after)) = rest.split_first() {
        let (key, after) = match (first, after) {
            (0x1b, [b'[' | b'O', b'A', after @ ..]) => (b'k', after),
            (0x1b, [b'[' | b'O', b'B', after @ ..]) => (b'j', after),
            // Any other sequence: none of its letters is meant as a key.
            (0x1b, [b'[' | b'O', after @ ..]) => {
                let end = after.iter().position(|b| (0x40..=0x7e).contains(b));
                (0x1b, end.map_or(&[][..], |end| &after[end + 1..]))
            }
            (first, after) => (first, after),
        };
        rest = after;
        match press(view, report, key) {
            Step::Stay => {}
            Step::Refresh => result = Step::Refresh,
            done => return done,
        }
    }
    result
}

fn press(view: &mut View, report: &TasksReport, key: u8) -> Step {
    const CTRL_C: u8 = 3;
    if key == CTRL_C {
        return Step::Quit;
    }
    view.message = None;
    if let Some(question) = view.question.take() {
        let mut request = question.request;
        request.whole_tree = key == b'a' && question.count > 1;
        return if key == b'y' || request.whole_tree { Step::Ask(request) } else { Step::Stay };
    }
    let lines = lines(report, view);
    let selected = selected_index(&lines, view);
    let mut select = |index: usize| {
        view.position = index;
        view.selected = lines.get(index).and_then(|(row, _)| row.clone());
    };
    match key {
        b'q' => return Step::Quit,
        b'k' => select(selected.saturating_sub(1)),
        b'j' => select((selected + 1).min(lines.len().saturating_sub(1))),
        b's' => {
            // The same line stays selected.
            select(selected);
            view.sort = view.sort.next();
        }
        b'\r' | b'\n' => {
            select(selected);
            let Some(row) = view.selected.clone() else { return Step::Stay };
            if !view.open.remove(&row.pane) {
                view.open.insert(row.pane);
                return Step::Refresh;
            }
            view.selected = Some(Row { process: None, ..row });
        }
        b'e' | b'E' => {
            select(selected);
            let action = if key == b'e' { TaskSignal::End } else { TaskSignal::ForceEnd };
            match ask(view, report, action) {
                Some(question) => view.question = Some(question),
                None => view.message = Some("Open a pane with Enter and choose a process.".into()),
            }
        }
        _ => {}
    }
    Step::Stay
}

fn ask(view: &View, report: &TasksReport, action: TaskSignal) -> Option<Question> {
    let row = view.selected.as_ref()?;
    let (pid, start_time) = row.process?;
    let pane = report.panes.iter().find(|pane| pane.name == row.pane)?;
    let process = pane.processes.iter().flatten().find(|p| (p.pid, p.start_time) == (pid, start_time))?;
    let is_main = pane.main.filter(|main| main.pid == pid);
    let agent = is_main.is_some_and(|main| main.is_agent);
    let shell = is_main.is_some_and(|main| !main.is_agent);
    let title = pane_title(&pane.name, view);
    Some(Question {
        text: question_text(action, &program(process), &title, agent, shell),
        request: Request { pane: row.pane.clone(), pid, start_time, whole_tree: false, action },
        count: tree_size(pane, pid),
    })
}

/// The window itself. The terminal is put back on every way out.
#[cfg(unix)]
mod window {
    use std::io::{self, Read, Write};
    use std::os::fd::AsFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use amber_core::proto::{self, ControlMsg, Decoder, Frame};
    use amber_core::tasks::TasksReport;
    use nix::errno::Errno;
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

    use super::{key, render, Step, View};
    use crate::attach::RawModeGuard;
    use crate::transport::LocalStream;

    const ASK_EVERY: Duration = Duration::from_secs(2);
    /// Ask again when the daemon hasn't answered.
    const ANSWER_WITHIN: Duration = Duration::from_secs(6);
    const ACTION_WITHIN: Duration = Duration::from_secs(10);

    /// A screen of its own, so that what was there before comes back.
    struct Screen;

    impl Screen {
        fn enter() -> io::Result<Self> {
            let screen = Self;
            io::stdout().write_all(b"\x1b[?1049h\x1b[?25l")?;
            io::stdout().flush()?;
            Ok(screen)
        }

        fn draw(&self, lines: &[String]) -> io::Result<()> {
            let mut out = String::new();
            for (index, line) in lines.iter().enumerate() {
                out += &format!("\x1b[{};1H\x1b[2K{line}", index + 1);
            }
            io::stdout().write_all(out.as_bytes())?;
            io::stdout().flush()
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            let _ = io::stdout().write_all(b"\x1b[?25h\x1b[?1049l");
            let _ = io::stdout().flush();
        }
    }

    struct Daemon {
        stream: LocalStream,
        decoder: Decoder,
        last_id: u64,
    }

    impl Daemon {
        fn send(&mut self, msg: ControlMsg) -> io::Result<()> {
            self.stream.write_all(&proto::encode(&Frame::Control(msg)))
        }

        fn ask(&mut self, view: &View) -> io::Result<u64> {
            self.last_id += 1;
            let mut open: Vec<String> = view.open.iter().cloned().collect();
            open.sort_unstable();
            self.send(ControlMsg::ListSessionsDetailed)?;
            self.send(ControlMsg::GetTasks { request_id: self.last_id, open, history: false })?;
            Ok(self.last_id)
        }
    }

    pub fn run(stream: LocalStream) -> anyhow::Result<()> {
        let quit = Arc::new(AtomicBool::new(false));
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGHUP] {
            signal_hook::flag::register(signal, Arc::clone(&quit))?;
        }
        // Wakes the loop, which then asks for the size.
        signal_hook::flag::register(signal_hook::consts::SIGWINCH, Arc::default())?;
        let _raw = RawModeGuard::enable()?;
        let screen = Screen::enter()?;

        let mut daemon = Daemon { stream, decoder: Decoder::new(), last_id: 0 };
        let mut view = View { message: Some("Asking the daemon.".into()), ..View::default() };
        let mut report = TasksReport::default();
        let mut asked = daemon.ask(&view)?;
        let mut ask_at = Instant::now() + ANSWER_WITHIN;
        let mut action: Option<(u64, Instant)> = None;
        let mut buf = [0u8; 65536];

        while !quit.load(Ordering::Relaxed) {
            if action.is_some_and(|(_, sent)| sent.elapsed() > ACTION_WITHIN) {
                action = None;
                view.message = Some("Amber didn't answer. Check whether it worked.".into());
            }
            if Instant::now() >= ask_at {
                asked = daemon.ask(&view)?;
                ask_at = Instant::now() + ANSWER_WITHIN;
            }
            let (width, height) = crate::attach::current_size();
            screen.draw(&render(&report, &view, width.into(), height.into()))?;

            let wait = ask_at.saturating_duration_since(Instant::now()).min(ASK_EVERY);
            let (typed, answered) = {
                let stdin = io::stdin();
                let mut fds = [
                    PollFd::new(stdin.as_fd(), PollFlags::POLLIN),
                    PollFd::new(daemon.stream.0.as_fd(), PollFlags::POLLIN),
                ];
                match poll(&mut fds, PollTimeout::from(wait.as_millis() as u16 + 1)) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
                let ready = |fd: &PollFd| fd.revents().is_some_and(|events| !events.is_empty());
                (ready(&fds[0]), ready(&fds[1]))
            };

            if typed {
                let count = io::stdin().read(&mut buf)?;
                let step = if count == 0 { Step::Quit } else { key(&mut view, &report, &buf[..count]) };
                match step {
                    Step::Quit => return Ok(()),
                    Step::Stay => {}
                    Step::Refresh => ask_at = Instant::now(),
                    Step::Ask(request) => {
                        daemon.last_id += 1;
                        daemon.send(ControlMsg::TaskAction {
                            request_id: daemon.last_id,
                            pane: request.pane,
                            pid: request.pid,
                            start_time: request.start_time,
                            whole_tree: request.whole_tree,
                            action: request.action,
                        })?;
                        action = Some((daemon.last_id, Instant::now()));
                    }
                }
            }
            if !answered {
                continue;
            }
            let count = daemon.stream.read(&mut buf)?;
            if count == 0 {
                anyhow::bail!("the daemon closed the connection");
            }
            daemon.decoder.feed(&buf[..count]);
            while let Some(frame) = daemon.decoder.next_frame()? {
                match frame {
                    Frame::Control(ControlMsg::Tasks { request_id, report: new })
                        if request_id == asked =>
                    {
                        if report.sampled_at_ms == 0 {
                            view.message = None;
                        }
                        report = new;
                        ask_at = Instant::now() + ASK_EVERY;
                    }
                    Frame::Control(ControlMsg::Sessions { sessions }) => {
                        let titles = sessions.into_iter().filter_map(|s| Some((s.name, s.title?)));
                        view.titles = titles.collect();
                    }
                    Frame::Control(ControlMsg::TaskActionDone { request_id, error, .. })
                        if action.is_some_and(|(id, _)| id == request_id) =>
                    {
                        action = None;
                        view.message = Some(error.unwrap_or_else(|| "Done.".into()));
                        ask_at = Instant::now();
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
pub use window::run;

#[cfg(test)]
mod tests {
    use super::*;
    use amber_core::tasks::MainProcess;

    fn process(pid: u32, parent: u32, name: &str, cpu: Option<u32>) -> TaskProcess {
        let start_time = u64::from(pid) * 10;
        TaskProcess { pid, parent, start_time, name: name.into(), cpu, ..TaskProcess::default() }
    }

    fn pane(name: &str, slot: u32, cpu: Option<u32>, processes: &[TaskProcess]) -> PaneTasks {
        PaneTasks {
            name: name.into(),
            slot,
            cpu,
            memory_kb: Some(2048 * 1024),
            process_count: processes.len() as u32,
            main: processes.first().map(|p| MainProcess { pid: p.pid, is_agent: false }),
            processes: Some(processes.to_vec()),
            ..PaneTasks::default()
        }
    }

    fn report(panes: Vec<PaneTasks>) -> TasksReport {
        TasksReport { panes, ..TasksReport::default() }
    }

    fn busy() -> TasksReport {
        report(vec![
            pane("quiet", 1, Some(4), &[process(10, 1, "bash", Some(0))]),
            pane("unknown", 2, None, &[]),
            pane(
                "busy",
                3,
                Some(2120),
                &[
                    process(30, 1, "zsh", Some(0)),
                    process(31, 30, "node", Some(20)),
                    process(32, 31, "esbuild", Some(2100)),
                ],
            ),
        ])
    }

    fn opened(pane: &str) -> View {
        View { open: [pane.to_string()].into(), ..View::default() }
    }

    fn screen(report: &TasksReport, view: &View) -> String {
        render(report, view, 200, 20).join("\n")
    }

    fn asked(step: Step) -> Option<(u32, u64, bool, TaskSignal)> {
        match step {
            Step::Ask(r) => Some((r.pid, r.start_time, r.whole_tree, r.action)),
            _ => None,
        }
    }

    #[test]
    fn panes_are_sorted_by_cpu_and_unmeasured_ones_come_last() {
        let table = table(&busy(), &View::default());
        let panes: Vec<_> = table[2..].iter().map(|l| l.split_whitespace().collect::<Vec<_>>()).collect();
        assert_eq!(panes[0], ["212%", "2.0", "GiB", "3", "+", "#3", "busy"]);
        assert_eq!(panes[1], ["0%", "2.0", "GiB", "1", "+", "#1", "quiet"]);
        assert_eq!(panes[2][0], "-");
        assert!(table[0].contains("memory -   swap -"), "{}", table[0]);
    }

    #[test]
    fn an_opened_pane_shows_who_started_what() {
        let table = table(&busy(), &opened("busy"));
        let program = |line: usize| table[line].trim_end().rsplit("  ").next().unwrap().trim();
        assert_eq!([program(3), program(4), program(5)], ["zsh", "node", "esbuild"]);
        let indent = |line: usize| table[line].find(program(line)).unwrap();
        assert!(indent(3) < indent(4) && indent(4) < indent(5));
    }

    #[test]
    fn processes_that_name_each_other_as_parent_are_no_endless_loop() {
        let loops = [process(1, 2, "a", None), process(2, 1, "b", None), process(3, 3, "c", None)];
        let report = report(vec![pane("p", 1, None, &loops)]);
        assert_eq!(process_lines(&report.panes[0], Sort::Cpu).len(), 1);
        assert_eq!(tree_size(&report.panes[0], 1), 2);
    }

    #[test]
    fn anything_but_yes_ends_nothing() {
        let report = busy();
        for answer in [&b"n"[..], b"\r", b"\x1b", b"q", b"\x1b[A"] {
            let mut view = opened("busy");
            assert!(asked(key(&mut view, &report, b"jje")).is_none());
            assert!(screen(&report, &view).contains("End node? node in busy is asked to finish."));
            assert!(asked(key(&mut view, &report, answer)).is_none());
            assert!(!screen(&report, &view).contains("End node?"));
            assert!(asked(key(&mut view, &report, b"y")).is_none(), "the question is gone");
        }
    }

    #[test]
    fn yes_ends_the_process_that_was_shown_even_if_the_order_changed() {
        let mut view = opened("busy");
        key(&mut view, &busy(), b"jje");
        let mut changed = busy();
        changed.panes[2].cpu = None;
        changed.panes[2].processes.as_mut().unwrap().insert(0, process(33, 30, "new", Some(9999)));
        let done = asked(key(&mut view, &changed, b"y"));
        assert_eq!(done, Some((31, 310, false, TaskSignal::End)));

        key(&mut view, &changed, b"E");
        assert!(screen(&changed, &view).contains("a: yes, with the 1 it started"));
        let done = asked(key(&mut view, &changed, b"a"));
        assert_eq!(done, Some((31, 310, true, TaskSignal::ForceEnd)));
    }

    #[test]
    fn the_selection_stays_on_its_line_or_close_to_it() {
        let mut view = opened("busy");
        let selected = |report: &TasksReport, view: &View| {
            let lines = render(report, view, 200, 20);
            lines.iter().find(|line| line.starts_with("> ")).unwrap().trim_end().to_string()
        };
        key(&mut view, &busy(), b"jj");
        assert!(selected(&busy(), &view).ends_with("node"));
        key(&mut view, &busy(), b"s");
        assert!(screen(&busy(), &view).contains("s sort (by memory)"));
        assert!(selected(&busy(), &view).ends_with("node"));
        let mut ended = busy();
        ended.panes[2].processes.as_mut().unwrap().truncate(1);
        assert!(selected(&ended, &view).ends_with("#3 busy"), "its pane");
        ended.panes.truncate(2);
        assert!(selected(&ended, &view).ends_with("#2 unknown"), "where it was");
        key(&mut view, &report(vec![]), b"kjjee\r");
        assert!(screen(&report(vec![]), &view).contains("No panes."));
    }

    #[test]
    fn ending_a_pane_needs_a_process() {
        let mut view = View::default();
        key(&mut view, &busy(), b"e");
        assert!(screen(&busy(), &view).contains("Open a pane with Enter and choose a process."));
        assert!(asked(key(&mut view, &busy(), b"y")).is_none());
    }

    #[test]
    fn the_shell_and_the_agent_have_their_own_words() {
        let mut report = busy();
        let mut view = opened("busy");
        view.titles.insert("busy".into(), "My work".into());
        key(&mut view, &report, b"je");
        assert!(screen(&report, &view).contains(
            "End zsh? zsh in My work is asked to finish. This is the pane's shell. Ending it closes the pane."
        ));
        report.panes[2].main = Some(MainProcess { pid: 30, is_agent: true });
        key(&mut view, &report, b"n");
        key(&mut view, &report, b"E");
        let shown = render(&report, &view, 400, 20).join("\n");
        assert!(shown.contains(
            "Force end zsh? zsh in My work stops at once. Unsaved work is lost. Amber then starts \
             it again with the same conversation. To stop it and free its memory, freeze the pane instead."
        ));
    }

    #[test]
    fn names_cannot_control_the_terminal() {
        let mut evil = busy();
        evil.panes[2].name = "a\x1b[2Jb".into();
        let processes = evil.panes[2].processes.as_mut().unwrap();
        processes[1].name = "c\x1b[2J\r\n\u{9b}2J".into();
        processes[1].script = Some("\x07d".into());
        let mut view = opened("a\x1b[2Jb");
        view.titles.insert("quiet".into(), "e\x1b]0;f".into());
        key(&mut view, &evil, b"jje");
        for line in render(&evil, &view, 200, 20).iter().chain(&table(&evil, &view)) {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
    }

    #[test]
    fn nothing_is_wider_or_higher_than_the_terminal() {
        let mut wide = busy();
        wide.panes[2].processes.as_mut().unwrap()[1].name = "日本語🚀".repeat(40);
        let mut view = opened("busy");
        for keys in [&b"jj"[..], b"e", b"n", b"\r"] {
            key(&mut view, &wide, keys);
            for width in [0, 1, 7, 33, 80] {
                for height in [0, 1, 3, 8, 24] {
                    let screen = render(&wide, &view, width, height);
                    assert_eq!(screen.len(), height);
                    for line in screen {
                        assert!(line.chars().map(columns).sum::<usize>() <= width, "{line:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_long_list_follows_the_selection() {
        let panes = (1..=100).map(|i| pane(&format!("pane{i}"), i, None, &[])).collect();
        let report = report(panes);
        let mut view = View::default();
        for index in 1..=100 {
            let shown = render(&report, &view, 80, 12).join("\n");
            assert!(shown.contains(&format!("#{index} pane{index}\n")), "{shown}");
            key(&mut view, &report, b"\x1b[B");
        }
    }

    #[test]
    fn ctrl_c_always_quits_and_other_sequences_do_nothing() {
        let mut view = opened("busy");
        assert!(matches!(key(&mut view, &busy(), b"\x03"), Step::Quit));
        assert!(matches!(key(&mut view, &busy(), b"q"), Step::Quit));
        // A mouse report and a function key that contain letters used as keys.
        for bytes in [&b"\x1b[<0;10;5M"[..], b"\x1b[15~", b"\x1bOP", b"\x1b[1;5C"] {
            assert!(matches!(key(&mut view, &busy(), bytes), Step::Stay), "{bytes:?}");
        }
        key(&mut view, &busy(), b"jje");
        assert!(matches!(key(&mut view, &busy(), b"\x03"), Step::Quit));
    }
}
