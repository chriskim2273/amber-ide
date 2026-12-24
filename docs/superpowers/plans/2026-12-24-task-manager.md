# Task Manager Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** See and control every pane and every process in it, on the desktop, in the browser, on a phone and in a terminal.

**Architecture:** The daemon samples each pane every five seconds and builds a full process list only while someone is watching. Clients ask with `GetTasks` and act with `TaskAction`; the daemon alone decides whether an action is allowed. The Resource manager dialog becomes the Task manager, shared by desktop and browser.

**Tech Stack:** Rust (`amber-core`, `amber`; std, `libc`, `nix`, no new dependency), TypeScript strict, React, vitest, plain JavaScript for the simple page.

**Spec:** `docs/superpowers/specs/2026-12-24-task-manager-design.md`, including its section "Changes made while planning"

## Global Constraints

- Sampling: every 5 s, 60 points per pane. Full list: at most every 2 s, shared by all clients. Watching ends 10 s after the last request. At most 500 processes per pane, largest first.
- CPU is in thousandths: 1000 is one core fully busy for panes and processes, and all cores busy for the machine.
- Program names and script file names only. No argument, environment value, command line, prompt or terminal content in a message, log, file or test output.
- A value that can't be measured is left out, never sent or shown as 0.
- Collecting and acting never run on a connection's read thread, and never hold the manager's session lock while reading `/proc` or control groups.
- New messages go only to the connection that asked, are listed in `known_control_variant`, and are announced as `task-manager`.
- The browser gets exactly two new messages. Everything else it can't reach today stays unreachable.
- Touch targets are at least 44 px on `pointer: coarse`. Nothing under `app/src/renderer/` checks which host it runs in.
- No new runtime dependency for `amber`. macOS and Windows code paths compile. Windows already fails on main (`layout_cas.rs:271`); this work adds no error to that list.
- Private daemons use their own root, socket and `HOME`. Never touch the live daemon, its socket or `~/.local/state/amber-ide` before Task 13. Nested agents and daemons start with `env -u AMBER_SESSION -u AMBER_STATE_DIR`.
- Build and test with `-j 6`. Run suites in parallel only when `MemAvailable` is above 10 GB. The home disk has 12 GB left: check `df -h /home` before release builds.
- Work in `~/worktrees/amber-ide/task-manager` on `feat/task-manager`. Approving this plan authorizes local commits there. It does not authorize push, merge, install or restart.
- Conventional commit messages, with no `Co-Authored-By` line.
- Existing tests change only where a task names them.

## Review Focus

1. **A process ends and its number is reused between the list and the click:** nothing is signalled. → Task 5
2. **Two browsers and the desktop watch at once with different panes open:** each gets its own answer, never another's. → Task 7
3. **End on a process the user paused earlier:** it must be able to react instead of ignoring the request until someone continues it. → Task 5
4. **A pane is renamed, moved, closed or replaced in the same slot while the window is open:** history follows a rename and never leaks into a new pane; open rows and a pending question don't jump to another pane. → Tasks 4 and 9
5. **A program with a hostile name** (control characters, brackets, 15-byte cut in the middle of a character) or a script path outside its folder: the list still renders and the terminal of `amber top` isn't affected. → Tasks 2 and 6

## File Structure

| File | Responsibility |
|---|---|
| `crates/amber-core/src/tasks.rs` (new) | Report and action types, shared by daemon and clients |
| `crates/amber-core/src/proto.rs` | Four messages and the capability |
| `crates/amber/src/proc_facts.rs` (new) | Read one process: times, state, script name, folder, ports |
| `crates/amber/src/task_model.rs` (new) | Pure: main process, left-behind, CPU share, list cap, history |
| `crates/amber/src/tasks.rs` (new) | Sampler thread, shared list, answering `GetTasks` |
| `crates/amber/src/task_actions.rs` (new) | Checks and signals, whole trees, journal |
| `crates/amber/src/top.rs` (new) | `amber top` |
| `crates/amber/src/{cgroup,memory_history}.rs` | CPU counters of panes and other apps |
| `crates/amber/src/{supervisor,daemon,manager,web,main}.rs` | Wiring; ending an agent isn't a crash |
| `app/src/shared/tasks.ts` (new) | TypeScript types and decoding |
| `app/src/renderer/taskManager.ts` (new) | Pure: rows, tree, search, filter, sort, wording |
| `app/src/renderer/useTasks.ts` (new) | Asking every two seconds, matching answers |
| `app/src/renderer/{TaskManager,TaskProcesses,TaskQuestion,Sparkline}.tsx` (new) | The dialog. `ResourceManager.tsx` is deleted; `resourceManager.ts` stays |
| `app/src/{client/commands,preload/index,web/amber}.ts`, `main.tsx` | Wiring |
| `crates/amber/assets/{app.js,index.html,style.css}` | The simple page |
| `crates/amber/tests/task_manager.rs` (new) | Real processes in a delegated control group |

---

### Task 1: Messages

**Files:** Create `crates/amber-core/src/tasks.rs`, `app/src/shared/tasks.ts`. Modify `crates/amber-core/src/{lib,proto}.rs`, `app/src/shared/proto.ts`. Tests: same Rust files, `app/src/shared/proto.test.ts`.

**Interfaces — Produces:**

```rust
// amber-core::tasks. Every Option is #[serde(default, skip_serializing_if = "Option::is_none")].
pub struct TasksReport { pub sampled_at_ms: u64, pub source: String, pub machine: MachineLoad,
    pub panes: Vec<PaneTasks>, pub outside: Vec<OutsideLoad> }
pub struct MachineLoad { pub cores: u32, pub cpu: Option<u32>, pub total_kb: Option<u64>,
    pub available_kb: Option<u64>, pub swap_total_kb: Option<u64>, pub swap_free_kb: Option<u64> }
pub struct PaneTasks { pub name: String, pub slot: u32, pub cpu: Option<u32>, pub memory_kb: Option<u64>,
    pub swap_kb: Option<u64>, pub process_count: u32, pub paused_count: u32, pub left_behind_count: u32,
    pub main: Option<MainProcess>, pub history: Option<PaneHistory>,
    pub processes: Option<Vec<TaskProcess>>, pub not_listed: u32 }
pub struct MainProcess { pub pid: u32, pub is_agent: bool }
pub struct PaneHistory { pub cpu: Vec<u32>, pub memory_mb: Vec<u32> }  // oldest first, one per 5 s
pub struct TaskProcess { pub pid: u32, pub parent: u32, pub start_time: u64, pub name: String,
    pub script: Option<String>, pub folder: Option<String>, pub ports: Vec<u16>, pub age_s: Option<u64>,
    pub cpu: Option<u32>, pub memory_kb: u64, pub paused: bool, pub left_behind: bool }
pub struct OutsideLoad { pub label: String, pub cpu: Option<u32>, pub memory_kb: u64 }
pub enum TaskSignal { Interrupt, Pause, Continue, End, ForceEnd }  // kebab-case
// proto
pub const FEATURE_TASK_MANAGER: &str = "task-manager";
GetTasks { request_id: u64, open: Vec<String>, history: bool }
Tasks { request_id: u64, report: TasksReport }
TaskAction { request_id: u64, pane: String, pid: u32, start_time: u64, whole_tree: bool, action: TaskSignal }
TaskActionDone { request_id: u64, reached: u32, error: Option<String> }
```

`source` is `cgroup2`, `process-tree` or `unavailable`. TypeScript mirrors the names in snake_case and exports `decodeTasksReport(value: unknown): TasksReport | null`.

- [ ] **Step 1: Write failing Rust tests** in `proto.rs`: `task_messages_round_trip` (all four, every signal), `task_messages_are_known_variants`, `unmeasured_task_values_are_absent_on_the_wire` (a report with every Option `None` contains neither `null` nor `"cpu"`).
- [ ] **Step 2: Write failing TypeScript tests**: `GetTasks` and `TaskAction` encode to the exact JSON serde produces; a `Tasks` frame decodes; missing optional fields stay `undefined`; a process without `pid` or with `cpu: "1"` is dropped while the rest of the report survives; a report that isn't an object gives `null`.
- [ ] **Step 3: Run** `cargo test -j 6 -p amber-core tasks` and `cd app && npx vitest run src/shared/proto.test.ts`. Expected: FAIL, unknown variants and exports.
- [ ] **Step 4: Implement** the types, variants, `known_control_variant` entries and codec. The daemon's `match` gets an arm for each new message that does nothing until Tasks 4 and 5. `supported_features()` doesn't list `task-manager` yet: Task 5 adds it, once both messages do something.
- [ ] **Step 5: Run** Step 3 again plus `cargo test -j 6 -p amber-core` and `npm run typecheck`. Expected: PASS.
- [ ] **Step 6: Commit** `feat(tasks): add task manager messages`

### Task 2: Facts about one process

**Files:** Create `crates/amber/src/proc_facts.rs`. Modify `pane_jobs.rs` (its `sample_one` uses the new stat parser), `lib.rs`.

**Interfaces — Produces:**

```rust
pub struct ProcSample { pub pid: u32, pub ppid: u32, pub start_time: u64, pub name: String,
    pub rss_kb: u64, pub cpu_ticks: u64, pub paused: bool }
pub fn sample(pids: &[u32]) -> Vec<ProcSample>            // Linux and macOS; empty on Windows
pub fn ticks_per_second() -> u64
pub fn age_seconds(start_time: u64) -> Option<u64>
pub fn script_name(argv: &[String], cwd: &Path) -> Option<String>
pub fn details(pid: u32) -> Details                        // { script, folder: Option<PathBuf> }
pub fn listening_ports(pids: &[u32]) -> HashMap<u32, Vec<u16>>
```

- `name` is what `pane_jobs` shows today, with characters for which `char::is_control` is true removed.
- `script_name` applies when the program is `node`, `bun`, `deno`, `python`, `python3`, `python3.*`, `ruby`, `perl`, `php`, `sh`, `bash`, `zsh`, `dash` or `fish`. It takes the first argument that isn't an option, returns its file name if that is an existing regular file (relative to `cwd`), and otherwise nothing. `-c -e -p -m --eval --print -` end the search with nothing. `-r --require --import --loader -W -X` skip their value. At most 64 characters, control characters removed.
- `listening_ports` reads `/proc/<pid>/net/tcp` and `tcp6` once per network namespace (state `0A`), then matches `socket:[inode]` links in `/proc/<pid>/fd`, at most 4096 per process. Sorted, no duplicates.
- macOS: `cpu_ticks` from `proc_taskinfo` in microseconds. The kernel reports Mach time units, so convert with `mach_timebase_info`. Paused is `pbi_status == SSTOP`. No ports.

- [ ] **Step 1: Write failing tests** for the pure parts: a stat line whose name is `a) S 1 (b` parses; state `T` is paused and `t` isn't; `script_name` for `node --max-old-space-size=4096 ./vite.js --token hunter2` → `vite.js`, `python3 -m http.server` → nothing, `bash -c 'echo hunter2'` → nothing, `node -r ./hook.js app.js` → `app.js`, `python3 missing.py hunter2` → nothing; a tcp table line `0100007F:1435` with state `0A` → 5173.
- [ ] **Step 2: Write failing tests on real processes**: a child with a listener on a free port reports that port; a child stopped with `SIGSTOP` is paused; a finished child isn't listed; `details` of a child started with the argument `hunter2` contains it nowhere.
- [ ] **Step 3: Run** `cargo test -j 6 -p amber proc_facts`. Expected: FAIL.
- [ ] **Step 4: Implement.** Then **run** `cargo test -j 6 -p amber proc_facts pane_jobs memory_guard`. Expected: PASS.
- [ ] **Step 5: Check other systems.** `rustup target add aarch64-apple-darwin`, then `cargo check -j 6 -p amber --target aarch64-apple-darwin`. Expected: no error. `cargo check -p amber --target x86_64-pc-windows-gnu` shows the same errors as main.
- [ ] **Step 6: Commit** `feat(tasks): read process details without command lines`

### Task 3: The model

**Files:** Create `crates/amber/src/task_model.rs`.

**Interfaces — Consumes:** `ProcSample`. **Produces:**

```rust
pub fn main_process(session_pid: u32, members: &[ProcSample]) -> Option<MainProcess>
pub fn left_behind(session_pid: u32, members: &[ProcSample]) -> HashSet<u32>
pub fn cpu_share(before: u64, now: u64, units_per_second: u64, elapsed: Duration) -> Option<u32>
pub fn tree(root: (u32, u64), members: &[ProcSample]) -> Vec<(u32, u64)>   // root first, parents before children
pub fn largest(processes: Vec<TaskProcess>, limit: usize) -> (Vec<TaskProcess>, u32)
pub struct History; impl History { pub fn push(&mut self, epoch: u64, cpu: u32, memory_mb: u32); pub fn points(&self) -> PaneHistory }
```

- `main_process` follows `pane_jobs::principal_pid` and `supervised_agent`: the pane's own process when it is a member, otherwise the agent below `amber run`. `is_agent` is true only in the second case, because only there does Amber start it again.
- `left_behind` holds the top process of each tree that isn't below the pane's own process: its parent isn't a member, and it is neither the pane's own process nor a direct child of it.
- `cpu_share` gives nothing when the counter went backwards or no time passed. `push` with another epoch starts over.

- [ ] **Step 1: Write failing tests**, one per rule above, and: an agent started through a wrapper script is the main process; the children of a left-behind process aren't marked themselves; a cycle in the parent links ends; `largest` keeps 500 of 700, returns 200, and always keeps the main process; 61 pushes leave 60 points, oldest gone.
- [ ] **Step 2: Run** `cargo test -j 6 -p amber task_model`. Expected: FAIL. **Implement. Run again.** Expected: PASS.
- [ ] **Step 3: Commit** `feat(tasks): work out trees, left-behind processes and CPU share`

### Task 4: Collecting

**Files:** Create `crates/amber/src/tasks.rs`, `crates/amber/tests/task_manager.rs`. Modify `cgroup.rs`, `memory_history.rs`, `manager.rs`, `daemon.rs`.

**Interfaces — Consumes:** Tasks 1–3, `SessionManager::{guard_panes, pane_pids, pane_held_kb, pane_usage_kb, cgroup_location}`. **Produces:**

```rust
// cgroup.rs
pub fn workload_cpu_usec(&self, slot: u32) -> Option<u64>      // usage_usec in cpu.stat
// memory_history.rs; outside_groups() is built on it and returns what it does today
pub fn outside_usage(mount: &Path, own_root: &Path, uid: u32) -> Vec<OutsideUsage>  // { path, label, kb, cpu_usec: Option<u64> }
// tasks.rs
pub struct Tasks;
impl Tasks {
    pub fn start(manager: Arc<SessionManager>, meminfo: PathBuf) -> Arc<Self>       // spawns "pane-tasks"
    pub fn answer(self: &Arc<Self>, open: &[String], history: bool) -> TasksReport
    pub fn admit(self: &Arc<Self>) -> Option<Permit>                               // at most 16 at once
}
```

- The sampler wakes every 5 s and reads CPU and held memory of each live pane's workload. History is keyed by slot and scrollback epoch, so it follows a rename and starts over for a new pane.
- `answer` takes one lock. If the list is older than 2 s it reads all panes' processes again; the first list after a pause takes two samples 250 ms apart so that CPU is there at once. A second caller waits and gets the same list. Ten seconds after the last call the sampler drops the list.
- `processes` is filled only for panes in `open`; folder, script and ports are read only for those. Counts are filled for all panes.
- Machine: CPU from `/proc/stat` between two lists, memory and swap from the `meminfo` path the daemon was started with.
- `outside`: the 8 largest by memory and the 4 busiest of the rest.
- Without control groups the members of a pane are the descendants of its process, CPU is the sum of its processes, `left_behind`, `swap_kb` and `outside` are empty, and history covers only the time someone has been watching.
- `daemon.rs`: `GetTasks` spawns a thread that answers and writes. Without a permit the request is dropped; clients ask again.

- [ ] **Step 1: Write failing unit tests** with a fake control group tree (`CgroupManager::test_root`): the CPU counter is read; a pane without `cpu.stat` reports no CPU instead of 0; `outside_groups` results are unchanged.
- [ ] **Step 2: Write failing daemon tests** in `tests/task_manager.rs` that run everywhere: a shell pane that runs `sleep` lists both with the right parent; a closed pane in `open` is ignored; processes are absent for panes not in `open`; two connections that ask with different `open` lists and the same `request_id` each get their own panes; a rename keeps history and a new pane in the same slot has none; a connection that never reads its answer doesn't delay another one.
- [ ] **Step 3: Write failing delegated tests**, `#[ignore]` like those in `claude_supervise.rs`, with a daemon started through `systemd-run --user --property=Delegate=yes`: a process started with `setsid` whose parent ended is `left_behind`; a busy loop shows between 800 and 1200; the argument `hunter2` of a pane's process is in no report, no journal entry and no file below the state folder.
- [ ] **Step 4: Run** `cargo test -j 6 -p amber --test task_manager` and the same with `-- --ignored --test-threads=1`. Expected: FAIL.
- [ ] **Step 5: Implement. Run** Step 4 again plus `cargo test -j 6 -p amber memory_history cgroup`. Expected: PASS.
- [ ] **Step 6: Commit** `feat(tasks): collect panes and processes in the daemon`

### Task 5: Acting on a process

**Files:** Create `crates/amber/src/task_actions.rs`. Modify `daemon.rs`, `manager.rs`, `supervisor.rs`. Tests: `tests/task_manager.rs`, `tests/claude_supervise.rs`.

**Interfaces — Consumes:** `task_model::{tree, main_process}`, `proc_facts::sample`. **Produces:**

```rust
pub struct Request { pub pane: String, pub pid: u32, pub start_time: u64, pub whole_tree: bool, pub action: TaskSignal }
pub fn act(manager: &SessionManager, request: &Request) -> Result<u32, String>   // processes reached
```

Rules, in this order:

1. The pane must exist and live: `That pane is closed.`
2. A pane paused for lack of memory accepts only End and Force end: `This pane is paused because memory is low. Continue it first.`
3. Open the process (`SYS_pidfd_open`), then read its start time. Missing, a zombie, or another start time: `That process has already ended.`
4. Its control group must be the pane's workload or below it (`/proc/<pid>/cgroup`): `That process doesn't belong to this pane.` Without control groups it must be a descendant of the pane's process. On macOS, where there is no such handle, the start time is checked immediately before `kill`.
5. Send with `SYS_pidfd_send_signal`. Interrupt, End and Force end reach a paused process: Interrupt and End are followed by `SIGCONT`. For the pane's own shell, End is `SIGHUP`, as when a terminal closes, because an interactive shell ignores `SIGTERM`.
6. `whole_tree`: signal the tree, look again after 50 ms for processes started meanwhile, at most five rounds. Force end first pauses the tree the same way. Each process passes rules 3 and 4 itself; ones that ended meanwhile are skipped, not errors.
7. Journal: event `task.signal`, for example `Force end: node and 3 it started`. Refusals aren't journalled.

**Ending an agent.** Today a claude that ends by a signal counts as a crash, and the next start is a new conversation. When End or Force end reaches the agent `amber run` started, the daemon first sends `SIGURG` to `amber run`, which any other program ignores. `SupervisorControl` gets `ending: Arc<AtomicBool>`; when the agent then ends other than by quitting, `amber run` clears the flag, doesn't count a crash and resumes the recorded conversation. Interrupt makes the agent quit and leaves a shell, as Ctrl-C does.

- [ ] **Step 1: Write failing tests** `an_agent_ended_on_purpose_resumes_its_conversation`: the fake agent exits with 143, then in a second run dies from `SIGKILL`, with `ending` set each time. Both starts carry `--resume <id>`, five in a row don't exhaust the budget, and without the flag the ladder is as before.
- [ ] **Step 2: Write failing delegated tests**: each action reaches exactly the chosen process, seen from what its fake program records; with `whole_tree` also its children and not its siblings; refused with the exact text and nothing signalled: a process of another pane, the test's own process, `amber run`, a wrong start time, an unknown pane; End on a paused program that handles `SIGTERM` lets it finish; a program that keeps starting children is gone completely after Force end with `whole_tree`; End on an interactive `bash` closes the pane; a pane paused through `cgroup.freeze` refuses Pause and accepts Force end.
- [ ] **Step 3: Run** `cargo test -j 6 -p amber supervisor` and the delegated tests. Expected: FAIL.
- [ ] **Step 4: Implement**, and add `task-manager` to `supported_features()` with a test that it is announced. **Run** again, plus `cargo test -j 6 -p amber --test claude_supervise`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(tasks): end, pause and continue single processes`

### Task 6: `amber top`

**Files:** Create `crates/amber/src/top.rs`. Modify `main.rs`, `attach.rs` (`RawModeGuard` becomes `pub(crate)`).

**Interfaces — Consumes:** Tasks 1, 4, 5. **Produces:** `amber top [--once | --json] [--socket PATH]`.

Pure parts: `pub fn render(report: &TasksReport, view: &View, width: usize, height: usize) -> Vec<String>` and `pub fn key(view: &mut View, report: &TasksReport, bytes: &[u8]) -> Step`, where `Step` is `Stay`, `Ask(Request)` or `Quit`.

Keys: arrows or `j`/`k` move, Enter opens or closes a pane, `s` changes the sort (CPU, memory, name, processes), `e` ends, `E` force ends, `y` confirms and anything else cancels, `q` or Ctrl-C quits. The question names program, pane and number of processes and uses the wording of Task 8.

- [ ] **Step 1: Write failing tests**: `--once` prints panes sorted by CPU with `-` for what wasn't measured; `e` then `n` sends nothing; `e` then `y` sends the pid and start time that were shown even if the order changed in between; a name containing `\x1b[2J` prints without the escape; no line is wider than `width`, also with wide characters; an old daemon gives `this daemon has no task manager yet. Restart amber to use it` and exit code 1.
- [ ] **Step 2: Run** `cargo test -j 6 -p amber top`. Expected: FAIL. **Implement**: alternate screen, restored on every way out including a panic. **Run again.** Expected: PASS.
- [ ] **Step 3: Commit** `feat(tasks): add amber top`

### Task 7: The web server

**Files:** Modify `crates/amber/src/web.rs`. Test: same file, `crates/amber/tests/web.rs`.

**Interfaces — Consumes:** Task 1. **Produces**, for Tasks 10 and 11:

```
→ {"t":"tasks","id":1,"open":["amber-1-1-0-a"],"history":true}
← {"t":"tasks","id":1,"report":{…}}   or   {"t":"tasks","id":1,"unavailable":true}
→ {"t":"task-action","id":2,"name":"amber-1-1-0-a","pid":4101,"startTime":123,"wholeTree":false,"action":"end"}
← {"t":"task-action-done","id":2,"reached":1,"error":null}
```

- All browsers share one connection to the daemon. The hub gives each request its own number, remembers the browser and its `id`, and sends the answer to that browser only. A browser may have four requests open; a fifth is dropped.
- The hub asks for the daemon's features when it connects, before it asks for the sessions. Without `task-manager` it answers `unavailable` itself.
- When the daemon connection is lost, open actions are answered with `The connection to Amber was lost. Check whether it worked.`
- `open` keeps only live sessions. A `task-action` for a session that isn't live, or with a missing or wrong field, maps to nothing.

- [ ] **Step 1: Write failing tests**: two clients with the same `id` get their own answers; a client that left gets nothing and nobody else does; an old daemon is never sent `GetTasks`; the lost connection case; junk (`"pid":-1`, `"pid":"1"`, unknown action, no `startTime`) maps to nothing; both mapping tests list the two new messages and nothing else new; without a login neither message is reachable (`tests/web.rs`).
- [ ] **Step 2: Run** `cargo test -j 6 -p amber web`. Expected: FAIL. **Implement.** The two tests that compare the exact frames sent on connect gain `GetCapabilities`. **Run again.** Expected: PASS.
- [ ] **Step 3: Commit** `feat(tasks): serve the task manager to browsers`

### Task 8: Client logic

**Files:** Create `app/src/renderer/taskManager.ts`, `taskManager.test.ts`.

**Interfaces — Consumes:** `TasksReport`, `ResourceRow`. **Produces:**

```ts
export type TaskSort = 'cpu' | 'memory' | 'name' | 'processes'
export type TaskFilter = 'all' | 'agents' | 'shells' | 'paused' | 'left-behind'
export interface TaskRow { pane: ResourceRow; load: PaneTasks | null; memoryKb: number | null; limitKb: number | null }
export interface ProcessNode { process: TaskProcess; children: ProcessNode[] }
export function taskRows(rows: readonly ResourceRow[], report: TasksReport | null): TaskRow[]
export function processTree(processes: readonly TaskProcess[]): ProcessNode[]
export function findTasks(rows: readonly TaskRow[], filter: TaskFilter, query: string): { row: TaskRow; opened: boolean }[]
export function sortTasks(rows: readonly TaskRow[], sort: TaskSort): TaskRow[]
export function holdOrder(shown: readonly string[], sorted: readonly string[]): string[]
export function keepHistory(before: TasksReport | null, next: TasksReport): TasksReport
export function treeSize(processes: readonly TaskProcess[], pid: number): number
export function question(action: TaskSignal, process: TaskProcess, pane: { title: string; main?: MainProcess }, count: number): Question
export interface Question { title: string; text: string; confirm: string; offerFreeze: boolean }
export function cpuLabel(cpu: number | undefined): string            // 2120 → "212%", undefined → "—"
```

Wording of `question`, where `{it}` is the program with its script:

| Case | Title | Text |
|---|---|---|
| Interrupt | `Interrupt {it}?` | `This is like pressing Ctrl-C in {pane}.` |
| End | `End {it}?` | `{it} in {pane} is asked to finish.` |
| Force end | `Force end {it}?` | `{it} in {pane} stops at once. Unsaved work is lost.` |
| Agent, Interrupt | same | `The agent quits and leaves a shell in {pane}. Its conversation stays saved.` |
| Agent, End or Force end | same | adds `Amber then starts it again with the same conversation. To stop it and free its memory, freeze the pane instead.` and offers Freeze |
| Pane's shell, End or Force end | same | adds `This is the pane's shell. Ending it closes the pane.` |
| `count` above 1 | same | adds `This affects {count} processes.` |

- [ ] **Step 1: Write failing tests**: every row of the table; search by title, folder, kind, program, script, process number and `:5173`, where a match inside a pane opens it and a match on its title doesn't; "Paused or frozen" includes frozen panes, panes paused for memory and panes with one paused process; unmeasured panes sort last in every order; `holdOrder` keeps shown rows in place, drops closed ones and adds new ones at the end; a process whose parent isn't listed is a root and parent cycles end; `keepHistory` keeps old points when a report has none and drops those of closed panes; without a report rows still carry today's memory figure.
- [ ] **Step 2: Run** `npx vitest run src/renderer/taskManager.test.ts`. Expected: FAIL. **Implement. Run again.** Expected: PASS.
- [ ] **Step 3: Commit** `feat(tasks): add task manager logic for the app`

### Task 9: The dialog on the desktop

**Files:** Create `useTasks.ts`, `TaskManager.tsx`, `TaskProcesses.tsx`, `TaskQuestion.tsx`, `Sparkline.tsx`, `taskManagerMounted.test.ts`. Modify `client/commands.ts`, `preload/index.ts`, `main.tsx`, `theme.css`, `resourceManager.test.ts`. Delete `ResourceManager.tsx`.

**Interfaces — Consumes:** Tasks 1, 8. **Produces:** `window.amber.getTasks(id, open, history)`, `window.amber.taskAction(id, request)`, and

```ts
export function useTasks(o: { wanted: boolean; connected: boolean; supported: boolean; open: readonly string[] }):
  { report: TasksReport | null; missing: boolean; act: (r: TaskRequest) => Promise<{ reached: number; error: string | null }>; onEvent: (msg: ControlMsg) => boolean }
```

- `useTasks` asks at once, then two seconds after each answer, with `history` on every third request and whenever a pane is new. No answer within six seconds: ask again. Nothing is asked while the window is hidden. An answer with an older id is dropped. An action without an answer after ten seconds fails with `Amber didn't answer. Check whether it worked.`
- The dialog follows the sketch in the spec and keeps the review of memory-heavy agents, Freeze, Unfreeze, Protect and the tab actions. New on a pane: Show, Memory limit…, Close (the existing question). Grouping by tab is a checkbox. Opening a search opens all panes it needs details for.
- The order holds while the pointer is over the list, for three seconds after a touch, and while a menu or question is open.
- An End without effect after five seconds marks the row `Still running` with a Force end button. A pending question closes when its process or pane is gone.
- The notes: `Processes share memory, so they don't add up to the pane's total.` and, for an old daemon, `Restart Amber to see CPU and processes here.`
- The memory limit dialog shows `memoryKb` of the same pane when a report has it.
- Name, menu entry and command palette say "Task manager". "Resource manager" stays as a search keyword.

- [ ] **Step 1: Write failing tests** for `useTasks` with fake timers (each rule above) and for the mounted dialog: rows, opening a pane, the menu of a process, each question, Cancel sends nothing, one press sends one action, read-only disables all actions, focus returns to the row's menu button, Escape closes the question before the dialog, an old daemon shows today's rows with the note, a renamed pane stays open and a new one in its slot isn't.
- [ ] **Step 2: Move the tests** in `resourceManager.test.ts` that render `ResourceManager` to the new component. Only the name of the dialog and the figures that the report replaces may change; list each changed assertion in the ledger.
- [ ] **Step 3: Run** `npx vitest run src/renderer`. Expected: FAIL. **Implement. Run** it again plus `npm run typecheck` and `npm run build`. Expected: PASS.
- [ ] **Step 4: Look at it** on a private daemon (xvfb and CDP, as in the `verify` skill, without its install steps) at 1024, 1400 and 700 px: no overflow, sparklines draw, End works on a real process.
- [ ] **Step 5: Commit** `feat(tasks): replace the resource manager with the task manager`

### Task 10: Browser and phone

**Files:** Modify `app/src/web/amber.ts`, `TaskManager.tsx`, `TaskProcesses.tsx`, `theme.css`, `main.tsx`. Tests: `app/src/web/amber.test.ts`, `taskManagerMounted.test.ts`.

- The bridge maps both messages of Task 7 onto the same events the desktop gets. `unavailable` becomes a `Tasks` event without a report, which shows the note for an old daemon.
- On a phone a pane is a card and a process a row. Actions open in a bottom sheet like the ones in `PocketSheets.tsx`, with the question as its second page. The platform's back gesture closes the question, then the sheet, then the window. The phone's Sessions screen gets a "Task manager" entry.

- [ ] **Step 1: Write failing tests**: both messages on the wire, an answer for another id is ignored, a lost connection fails a pending action, every button of the sheet has at least 44 px in the stylesheet's coarse-pointer block, back closes one level at a time.
- [ ] **Step 2: Run** `npx vitest run src/web src/renderer`. Expected: FAIL. **Implement. Run again** plus `npm run build:web`. Expected: PASS.
- [ ] **Step 3: Look at it** in a 390×844 touch browser against a private daemon and `amber web`: open, search, end a process, back gesture, no sideways scrolling.
- [ ] **Step 4: Commit** `feat(tasks): bring the task manager to browser and phone`

### Task 11: The simple page

**Files:** Modify `crates/amber/assets/{app.js,index.html,style.css}`. Test: `crates/amber/src/web.rs`, next to `embedded_mobile_client_says_paused_and_can_continue`.

A "Tasks" button above the session list opens a plain list: panes by CPU, tap to open, a process opens a sheet with the five actions, "with everything it started" as a checkbox, and a question for Interrupt, End and Force end with the wording of Task 8. It asks every three seconds and only while visible. Text goes in with `textContent` only.

- [ ] **Step 1: Write failing tests**: the page has the list and sheet elements; `app.js` sends exactly the two messages of Task 7; it contains no `innerHTML`.
- [ ] **Step 2: Run** `cargo test -j 6 -p amber embedded_mobile`. Expected: FAIL. **Implement. Run again** plus `node --check crates/amber/assets/app.js`. Expected: PASS.
- [ ] **Step 3: Look at it** at 390×844: end a real process, a program named `<img src=x onerror=alert(1)>` shows as text.
- [ ] **Step 4: Commit** `feat(tasks): add a task list to the simple page`

### Task 12: Proof, review and documentation

- [ ] **Step 1: Idle cost.** Two private daemons with 20 shell panes each, one from main and one from this branch, 60 s without any client, CPU ticks from `/proc/<pid>/stat`, three times in alternating order. Expected: the median difference is at most 0.5% of one core. Also record the cost while one client watches, as information.
- [ ] **Step 2: Mixed versions.** New app with main's daemon: today's rows and the note, nothing in the daemon's log. Main's app with the new daemon: works as before. New `amber web` with main's daemon: `unavailable`.
- [ ] **Step 3: Full gates.** `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, all delegated tests with `-- --ignored --test-threads=1`, both shapes of `scripts/memory-replay.py`, `npx vitest run`, `npm run typecheck`, `npm run build`, `npm run build:web`. Known flaky on main: `pi_reboot`.
- [ ] **Step 4: Document.** Status entry in `CLAUDE.md`, `amber top` and the task manager in `README.md`, evidence in `.reports/task-manager/`. **Commit** `docs(tasks): document the task manager`
- [ ] **Step 5: Independent review** of the whole branch by one fresh reviewer, one fix pass, Step 3 again.
- [ ] **Step 6: Report** results, rulings and what wasn't verified. Ask for approval to merge and release.

### Task 13: Release (needs its own approval)

It restarts the daemon, so every pane's agent stops and resumes, including the one doing the release.

- [ ] **Step 1:** Merge into local `main`, build the static binary, AppImage and web bundle.
- [ ] **Step 2:** Reuse the detached runner from the memory release (`release.py`): backup, rehearsal on a private unit both ways, then the live run with automatic rollback.
- [ ] **Step 3:** Verify: same panes and conversations, limits in place, `verify-web-release.sh`, `amber top --once` against the live daemon, task manager in the relaunched app. Record it in `CLAUDE.md`.
