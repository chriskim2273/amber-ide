# Blood daemon: design for Phase 3 (crates/amber)

Five workers port at the same time: **A** pty, input_queue, pane_jobs. **B** manager, capture_queue. **C** daemon, transport, watchers, startup/shutdown, `host/`. **D** memory_guard, memory_guardian, pause_guard, memory_details, tasks, task_actions. **E** supervisor. Names and behaviour stay as in Rust unless this file says otherwise. Read `blood-conversion.md` (rules of Phases 1 and 2) first. Namespaces are the Rust module names, except `tasks.rs` is `amber.pane_tasks` (`amber.tasks` is already the task model in core).

## 1. Threads

Every thread starts through `amber.host.spawn`. Whoever starts one sends `amber.crew.Started{worker, on_trap}` to main, which alone joins (`reap_finished`, every 200 ms). Exceptions: `restore` spawns and task lookups are joined by their owner, which counts a trapped one as Rust counts a panic. A trapped thread releases nothing: no channel, handle, permit or lock. `on_trap` is how main makes up for that.

| Thread | Started by | On trap |
|---|---|---|
| main (`run`): startup, reaping, poison sweep, signalfd for TERM/INT, shutdown | host | process ends |
| `pty`: all masters, pidfds, batching, fan-out, input writes | main | Die |
| accept | main | Die |
| connection reader, one per client | accept | Connection |
| attach forwarder; InputOutcome writer; dump, search, task request, pi command writer; event snapshot | reader | Connection |
| watcher forwarder, one per watcher | Watchers | Connection (else a live client silently gets no more events) |
| snapshot timer, guardian, pane-watch, guard, task recorder, usage | main, through each module's `start` | Restart, at most 3 times, then log and leave it off; main keeps what the `start` call needs |
| task lookups (4), restore spawns (min of ready, 8, cores) | owner | owner counts it |

Connection cleanup (main, on trap; the reader itself on a normal end): shut the socket, unsubscribe every id recorded for the connection id, return its search and task permits, unregister pi bridge and supervisor. So subscriptions and permits live in a shared `ConnState`, never only on a thread's stack.

**The `pty` thread** owns every `pty.Pty`, on one `std.sys.Poll`: non-blocking masters, one pidfd per child, one waker, and a command channel (add, resize done, input queued, drained, remove). It does: read, batch (Rust's windows, as poll timeouts), ring push and modes under `ring` then `modes` then `subs`, `try_send` to subscribers, write queued input on writable, `try_wait` on pidfd, the 100 ms drain grace, activity notices (`try_send` of the name). It never: blocks on a lock that any thread holds across a wait (`transition`: `try_with` before the read, which covers only the `last_output_ms` stamp; exit handling never takes it), touches a client socket, reads `/proc` or cgroups, forks, joins, sleeps, or calls `Pty.close` or `kill_and_close` on a live child (they wait up to 2 s). Before it sleeps without timeout it checks for queued work. EOF deregisters the master but the child lives until the pidfd says so. A master it may not read now (`transition` busy, or stalled, section 4) is **deregistered** and retried on a 2 ms timer: left registered, level-triggered readiness span 1.4 million turns in one second (probe; 485 when deregistered), and `EPOLLHUP` arrives whatever the interest. `Poll` takes only a `BorrowedFd`: `std.os.from_raw(raw)`, borrow, `std.os.into_raw` on every path. **Commands** go through `std.sync.Channel.unbounded`, sent with no session lock held, then wake. A bounded channel sent to under `input` deadlocks against `pty` taking `input` (probe). `drained` is sent once until `pty` has seen it (an atomic per session). The `Add` command carries the linear `pty.Pty` (compiles and runs, probe), so the channel ends with `close_drain`, and a refused send must `kill_and_close`. The `amber.crew.Started` channel is unbounded too: main may be waiting on `maintenance`. `pidfd_open` failing falls back to `try_wait` every 100 ms.

**Spawn** happens on the calling thread (fork is slow and restore is parallel); the `Pty` is then moved to the `pty` thread over the command channel. The session keeps its own dup of the master for `resize` (TIOCSWINSZ on the caller's thread, error returned as in Rust), opened with `F_DUPFD_CLOEXEC` and closed when the last handle is released. Children get an empty signal mask and no inherited descriptors (vendored `pty.c`).

A function lists every service its body reaches: nothing can provide one lower down (probe). Spawn needs `pty.PtySys, std.os.Libc, amber.host.Native`; resize and closing an fd need `std.os.Libc`, and the fd resize goes into the vendored `pty.PtySys` service, so resize lists that too. Services: `amber_work` provides everything a thread may `need`: Stdio, Fs, Threads, Clock, Poll, Net, Unix, Env, Process, `std.os.Libc`, `std.os.FdAtSys` (the `/proc` readers), `pty.PtySys`, `Native`, and what cgroup needs. Only C edits `host/`. Each module exposes `pub fn <name>_main(move args: <Name>Args, scope: amber.host.Scope) -> u32` and `<name>_discard(move args)`; C adds the `Work` arm. Others add the arm in their own copy only.

## 2. Locks and shared state

`Arc<T>` becomes `std.sync.Shared<T>`, `Mutex` a `std.sync.Mutex` field, atomics `std.sync.Atomic`, a sticky event `std.sync.WaitFlag`, an mpsc channel `std.sync.Channel` (capacity as Rust; producer holds a `Sink`). There is no condvar: wait on a channel or a flag with a timeout.

Proven by probes (scratch, 0.0.29):
- A struct with mutexes, atomics, a `WaitFlag`, a `Sink` and a `Waker` works inside `Shared` across threads. Nested lock closures and service calls inside them work (the enclosing function declares `needs`).
- A handle to a struct with locks is linear: release it with `PtySession.release` (`release_with`), never drop it. `?` or `fail` while holding one is refused without `defer release(move h)`; `return` is refused too. A linear `Option` can't be overwritten; find an index, then return.
- `Map` refuses linear values. The session table is `Vec<Entry{name, session}>` made with `Vec.new_linear`, searched by name.
- `Mutex.with` and `Shared.with_mutex` forward `fails`; `Shared.with` does not (return a `Result` out of it). A generic helper can't forward them at all, so lock the `pub` field where you use it.
- Releasing the receiving `Channel` makes the sender see `.Closed`, and releasing the last `Sink` drains then `.Closed`. Same as Rust, so subscriber pruning ports as is.
- A test seam can be a `shareable service` with a test layer, but a layer provided on a test thread does not reach spawned threads.

**Order** (take only downwards; Blood locks are not re-entrant and a second lock of the same one traps, so no method is called from inside a closure that already holds its lock):

1. `maintenance` (manager). Never on the write or resize path.
2. `transition` (per session, `suspend_transition`). Never two sessions at once.
3. `cpu_reconciliation`, taken with no `transition` held.
4. `sessions` (table). Look up, share handles, store reads as Rust; no socket, pipe, wait or join.
5. manager maps: `claude_absent`, `muse_absent`, `codex_absent`, `persisted_scrollback`, `last_snapshot`, `component_snapshot`, `last_pass_failed`. Never hold `persisted_scrollback` across `sessions`.
6. per session: `ring` > `modes` > `subs`; `paused` > `run_state`; `input`; `exit`.
7. leaves: `pane_limits`, `deferred_meta`, `branch_cache`, `supervisors`, StateStore's own, capture queue state, ConnState.

Separate, never nested with each other: a connection's writer `out`; the watcher registry (only `try_send` under it); the guard's table (swap the pointer, drop the old one outside, never allocate on a warm tick); usage cache; task list and lookups.

Rust invariants and where they stay: transition is held by `admit_input`, `resize`, `suspend`, `resume`, `focus_session`, `set_run_state_report`, `stop_session`, `reap`, `rename` (agents), `remove` and the second half of `resolve_pause`, with the identity recheck (`ensure_current_session`) inside it (B). `remove` waits for exit under it, which is why `pty` may only `try_with` (A). Attach takes `ring`, `modes`, `subs` in the batcher's order, so no byte is lost or doubled (A). The subscription token is checked under `out`, and cancel comes before unsubscribe (C). Input outcomes are sent after the queue lock is left (A). `register_sessions` registers first and builds the snapshot with no registry lock (C). Freeze runs under `paused`, so a resume can't get between (A). `AttachBacklog` is written before the forwarder starts (C).

**Descriptors of clients.** A connection's fd is in no `Scope`. `out: Mutex<u8>` holds 0 open, 1 closed; every write checks it under the lock; only the reader (main, if the reader trapped) closes the fd, under `out`, after setting 1. Otherwise a late forwarder writes into whatever reused the number. Others only `shutdown`. Test `is_poisoned` before locking `out`; if it is poisoned, shut down and leave the fd open.

**Identity.** `Shared` has no pointer equality. `PtySession.id` (a counter in `PtyHost`) replaces `Arc::ptr_eq` and `Weak::ptr_eq`: `ensure_current_session`, deferred metadata, capture batches. Comparing names only lets input reach a session recreated under the same name.

**The `pty` thread is the one place where a fault in one pane ends all of them** (in Rust a panic there loses one pane), and a pane whose saved output triggers it would do so again after the restart. So everything that runs there on pane bytes must be unable to trap: saturating arithmetic, no slicing by computed index without a check, no `assert`, and a fuzz test of the whole step (read, batch, ring, modes, fan-out) with at least a million random chunks.

**Poison.** A trap under a lock poisons it. Main sweeps each turn, never blocking (`is_poisoned` first; `try_with` the table and skip the turn if busy, as `sessions` is held across store reads): `SessionManager.poisoned` (its locks and every listed session's), `Watchers.poisoned`, `Tasks.poisoned`, usage, pi bridges, guard table. Any true: `Native.die`, systemd restarts. A poisoned `out` only closes that connection.

**Capture queue.** Each waiter gets a one-shot channel. A trapped leader runs no `Drop`: waiters give up after 30 s with an error, and the next enroll replaces a batch older than that, by batch id, so a late `finish` of the old one does nothing. Rust's `Drop` of a batch is an explicit `abandon`, which the dropped and panicking leader tests call.

**Input queue.** A pure state machine under the session's `input` lock (push, next chunk, wrote n, fail, cancel); `pty` drives it, tests drive it with a fake writer. No thread per pane, so `worker_active` and the idle grace go. A ticket is a number, unique only within its pane; its outcome goes with the session name to the `amber.input_queue.Notify` given at enqueue (channel of 128; a full one adds to `dropped`, the count in Rust's overflow message), which replaces `watch_terminal`.

## 3. Interfaces

Real shared types are committed in `blood/daemon/iface_{pty,manager,guard,crew}.blood`. The block below is the rest of the surface between parts. It compiled as stubs with those files (`blood check`). Each consumer puts the stubs it needs in `daemon/stub_*.blood` in its own copy and never copies them back: append `{ assert false\n stub() }` to each line, with `fn stub<T: ?Discard>() -> T { stub<T>() }` in `namespace amber`. After `|` come a type's fields or variants; a struct without them is private to its owner. `## ns` means `namespace ns`. Owners may add functions, and change a listed one only by telling its consumers. `PtySession.release` and friends take the handle; other methods take `s: PtySession` from inside `Shared.with`.

```
## amber.pty
pub struct PtyHost
pub fn PtyHost.start(started: view std.sync.Sink<amber.crew.Started>) -> PtyHost needs { std.sys.Threads, std.sys.Poll, amber.host.Native } fails { amber.Error }
pub fn PtyHost.share(h: PtyHost) -> PtyHost
pub fn PtyHost.release(move h: PtyHost)
pub struct Pause | pub info: amber.proto.PauseInfo, pub job: Option<amber.pane_jobs.JobTree>
pub struct PtySession | pub transition: std.sync.Mutex<u8>, pub paused: std.sync.Mutex<Option<Pause>>   // Rust's pause_with, resume_with, set_pause_job, pause_choice: lock it inline
pub fn PtySession.spawn(host: PtyHost, move spec: SpawnSpec, rows: u16, cols: u16, cap: u64) -> std.sync.Shared<PtySession> needs { pty.PtySys, std.os.Libc, amber.host.Native } fails { amber.Error }
pub fn PtySession.release(move s: std.sync.Shared<PtySession>) needs { std.os.Libc }
pub fn PtySession.id(s: PtySession) -> u64
pub fn PtySession.pid(s: PtySession) -> Option<u32>
pub fn PtySession.is_alive(s: PtySession) -> bool
pub fn PtySession.exit_code(s: PtySession) -> Option<u32>
pub fn PtySession.wait_for_exit(s: PtySession, timeout_ms: u64) -> bool
pub fn PtySession.kill(s: PtySession) needs { std.sys.Fs, std.os.Libc } fails { amber.Error }
pub fn PtySession.poisoned(s: PtySession) -> bool
pub fn PtySession.preload(s: PtySession, bytes: [u8])
pub fn PtySession.scrollback(s: PtySession) -> Vec<u8>
pub fn PtySession.scrollback_written(s: PtySession) -> u64
pub fn PtySession.scrollback_epoch(s: PtySession) -> u64
pub fn PtySession.history_stamp(s: PtySession) -> amber.ring.HistoryStamp
pub fn PtySession.capture_history(s: PtySession, saved: Option<amber.ring.HistoryStamp>) -> Option<(amber.ring.HistoryStamp, Vec<u8>)>
pub fn PtySession.live_cwd(s: PtySession) -> Option<str> needs { std.sys.Fs }
pub fn PtySession.primary_agent_in(s: PtySession, slot: Option<u32>) -> Option<str> needs { std.sys.Fs }
pub fn PtySession.enqueue_input(s: PtySession, bytes: [u8], tag: str, move notify: Option<amber.input_queue.Notify>) -> u64 fails { amber.Error }
pub fn PtySession.write(s: PtySession, bytes: [u8]) needs { std.sys.Clock } fails { amber.Error }
pub fn PtySession.cancel_pending_input(s: PtySession)
pub fn PtySession.resize(s: PtySession, rows: u16, cols: u16) needs { pty.PtySys, std.os.Libc } fails { amber.Error }
pub fn PtySession.size(s: PtySession) -> (u16, u16)
pub fn PtySession.set_activity(s: PtySession, move to: std.sync.Shared<amber.watchers.Watchers>, name: str)   // `pty` broadcasts Activity itself
pub fn PtySession.subscribe_from(s: PtySession, epoch: u64, offset: u64) -> Subscription
pub fn PtySession.unsubscribe(s: PtySession, id: u64)
pub fn PtySession.drained(s: PtySession)
pub fn PtySession.run_state(s: PtySession) -> Option<str>
pub fn PtySession.set_run_state(s: PtySession, move state: Option<str>)
pub fn PtySession.suspend_origin(s: PtySession) -> SuspendOrigin
pub fn PtySession.claim_suspend(s: PtySession, origin: SuspendOrigin) -> Option<SuspendOrigin>
pub fn PtySession.clear_suspend_origin(s: PtySession)
pub fn PtySession.pause_info(s: PtySession) -> Option<amber.proto.PauseInfo>
pub fn PtySession.mark_user_activity(s: PtySession) needs { std.sys.Clock }
pub fn PtySession.last_used_ms(s: PtySession) -> u64
pub fn PtySession.last_user_ms(s: PtySession) -> u64
pub fn PtySession.restore_suspend_origin(s: PtySession, expected: SuspendOrigin, previous: SuspendOrigin)
pub fn PtySession.set_continued(s: PtySession)
pub fn PtySession.take_continued(s: PtySession) -> bool
pub fn PtySession.run_state_seq(s: PtySession) -> u64
pub fn PtySession.set_run_state_seq(s: PtySession, seq: u64)
pub fn PtySession.memory_suspend_started_ms(s: PtySession) -> u64
pub fn PtySession.set_memory_suspend_started_ms(s: PtySession, ms: u64)
pub fn PtySession.await_initial_suspend_ready(s: PtySession)
pub fn PtySession.initial_suspend_ready(s: PtySession) -> bool
pub fn PtySession.mark_initial_suspend_ready(s: PtySession)
pub fn PtySession.queue_pending_resume(s: PtySession)
pub fn PtySession.take_pending_resume(s: PtySession) -> bool
pub fn PtySession.restore_pending_resume(s: PtySession)
pub fn PtySession.input_outstanding_bytes(s: PtySession) -> u64
pub fn PtySession.wait_input_drained(s: PtySession, timeout_ms: u64) -> bool needs { std.sys.Clock }
pub fn PtySession.subscriber_count(s: PtySession) -> u64
pub fn PtySession.muse_descendant_pids(s: PtySession, table: [amber.procinfo.ProcEntry]) -> Vec<u32>
pub fn kill_process_tree(pid: u32) needs { std.sys.Fs, std.os.Libc }
pub fn monotonic_ms() -> u64 needs { std.sys.Clock }
## amber.pane_jobs
pub fn sample(pids: [u32]) -> Vec<JobProcess> needs { std.sys.Fs }
pub fn stop(job: JobTree) needs { std.sys.Fs, std.os.Libc }
pub fn with_new_children(move job: JobTree, members: [JobProcess]) -> JobTree
pub fn killed_job(before: [JobProcess], after: [JobProcess], kills: u64) -> amber.proto.JobInfo
pub fn principal_pid(session_pid: u32, members: [JobProcess]) -> Option<u32>
pub fn supervised_agent(session_pid: u32, members: [JobProcess]) -> Option<JobProcess>
pub fn jobs(principal: u32, members: [JobProcess]) -> Vec<JobProcess>
pub fn biggest_job(principal: u32, members: [JobProcess]) -> Option<JobTree>
## amber.input_queue
pub enum Outcome | Written, Failed { error: str }, Partial { written: u64, error: str }, Cancelled
pub struct Report | pub session: str, pub outcome: Outcome
pub linear struct Notify | pub sink: std.sync.Sink<Report>, pub dropped: std.sync.Shared<std.sync.Atomic<u64>>
## amber.watchers
pub struct Conn | pub id: u64, pub fd: i32, pub out: std.sync.Mutex<u8>
pub struct Watchers
pub fn Watchers.new() -> Watchers
pub fn Watchers.release(move w: std.sync.Shared<Watchers>)
pub fn Watchers.poisoned(w: Watchers) -> bool
pub fn Watchers.broadcast(w: Watchers, msg: amber.proto.ControlMsg)
pub fn Watchers.broadcast_pressure(w: Watchers, msg: amber.proto.ControlMsg)
pub fn Watchers.broadcast_resource_pressure(w: Watchers, msg: amber.proto.ControlMsg)
pub fn Watchers.broadcast_guard(w: Watchers, msg: amber.proto.ControlMsg)
## amber.transport
pub fn connect(path: str) -> std.os.Fd needs { std.sys.Unix } fails { std.sys.IoError }
## amber.manager
pub struct SessionManager
pub fn SessionManager.release(move m: std.sync.Shared<SessionManager>)
pub fn SessionManager.poisoned(m: SessionManager) -> bool
pub fn SessionManager.session(m: SessionManager, name: str) -> Option<std.sync.Shared<amber.pty.PtySession>>
pub fn SessionManager.names(m: SessionManager) -> Vec<str>
pub fn SessionManager.root(m: SessionManager) -> str
pub fn SessionManager.create_with_title(m: SessionManager, name: str, cwd: str, kind: amber.state.SessionKind, title: Option<str>) -> std.sync.Shared<amber.pty.PtySession> needs { pty.PtySys, std.sys.Fs, std.sys.Clock, std.os.Libc, amber.host.Native } fails { amber.Error }
pub fn SessionManager.remove(m: SessionManager, name: str) needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.rename(m: SessionManager, from: str, to: str) -> amber.proto.SessionInfo needs { pty.PtySys, std.sys.Fs, std.sys.Clock, std.os.Libc, amber.host.Native } fails { amber.Error }
pub fn SessionManager.reap(m: SessionManager) -> Vec<str> needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.restore(m: SessionManager) needs { pty.PtySys, std.sys.Fs, std.sys.Threads, std.sys.Clock, std.os.Libc, amber.host.Native } fails { amber.Error }
pub fn SessionManager.snapshot(m: SessionManager) needs { std.sys.Fs, std.sys.Clock } fails { amber.Error }
pub fn SessionManager.snapshot_session(m: SessionManager, name: str) needs { std.sys.Fs, std.sys.Clock } fails { amber.Error }
pub fn SessionManager.shutdown_after_final_snapshot(m: SessionManager) needs { std.sys.Fs, std.sys.Clock } fails { amber.Error }
pub fn SessionManager.session_infos(m: SessionManager) -> Vec<amber.proto.SessionInfo> needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.session_info(m: SessionManager, name: str) -> amber.proto.SessionInfo needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.admit_input(m: SessionManager, name: str, bytes: [u8], move notify: Option<amber.input_queue.Notify>) -> u64 needs { std.sys.Clock } fails { amber.Error }
pub fn SessionManager.resize(m: SessionManager, name: str, rows: u16, cols: u16) needs { pty.PtySys, std.os.Libc } fails { amber.Error }
pub fn SessionManager.suspend(m: SessionManager, name: str, origin: amber.pty.SuspendOrigin) needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.resume(m: SessionManager, name: str, cause: ResumeCause) -> bool needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.focus_session(m: SessionManager, name: str) -> bool needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.set_run_state_report(m: SessionManager, name: str, state: str, seq: u64) -> bool needs { std.sys.Fs, std.sys.Clock } fails { amber.Error }
pub fn SessionManager.set_title(m: SessionManager, name: str, title: Option<str>) -> amber.proto.SessionInfo needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.set_protected(m: SessionManager, name: str, protected: bool) -> amber.proto.SessionInfo needs { std.sys.Fs, std.os.Libc } fails { amber.Error }
pub fn SessionManager.set_pane_memory_limit(m: SessionManager, name: str, mb: Option<u64>) -> amber.proto.SessionInfo needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.resolve_pause(m: SessionManager, name: str, action: amber.proto.PauseAction, since: u64) needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.set_memory_budget(m: SessionManager, mb: Option<u64>) -> BudgetStatus needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.search_scrollback(m: SessionManager, query: str, names: Vec<str>, limit: u16, cancel: std.sync.Atomic<bool>) -> Option<Vec<amber.proto.SearchResult>> fails { amber.Error }
pub fn SessionManager.list_closed(m: SessionManager) -> Vec<amber.proto.ClosedSessionInfo> needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.reopen_closed(m: SessionManager, id: str, name: str) -> std.sync.Shared<amber.pty.PtySession> needs { pty.PtySys, std.sys.Fs, std.sys.Clock, std.os.Libc, amber.host.Native } fails { amber.Error }
pub fn SessionManager.memory_candidates(m: SessionManager, per_session_kb: Map<str, u64>) -> Vec<amber.memory_guardian.Candidate> needs { std.sys.Fs, std.sys.Clock }
pub fn SessionManager.suspend_for_memory_bound(m: SessionManager, bound: amber.memory_guardian.BoundCandidate, now_ms: u64) needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.suspend_for_pressure_bound(m: SessionManager, bound: amber.memory_guardian.BoundCandidate) -> u64 needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
pub fn SessionManager.guard_panes(m: SessionManager) -> Vec<amber.memory_guard.PaneRef> needs { std.sys.Fs }
pub fn SessionManager.pane_frozen(m: SessionManager, slot: u32) -> bool needs { std.sys.Fs }
pub fn SessionManager.pane_pids(m: SessionManager, slot: u32) -> Vec<u32> needs { std.sys.Fs }
pub fn SessionManager.thaw_all_workloads(m: SessionManager) needs { std.sys.Fs }
pub fn SessionManager.record_recovery_event(m: SessionManager, level: str, event: str, session: Option<str>, detail: str, code: Option<i32>) needs { std.sys.Fs, std.sys.Clock }
pub fn SessionManager.new_with_cgroups(root: str, move cfg: amber.state.Config, move cgroups: amber.cgroup.CgroupManager) -> SessionManager needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.with_watchers(move m: SessionManager, move watchers: std.sync.Shared<amber.watchers.Watchers>) -> SessionManager
pub fn SessionManager.with_pty_host(move m: SessionManager, move host: amber.pty.PtyHost) -> SessionManager   // required before any spawn
pub fn SessionManager.with_socket(move m: SessionManager, socket: str) -> SessionManager
pub fn SessionManager.validate_title(title: Option<str>) -> Option<str> fails { amber.Error }
pub fn SessionManager.write(m: SessionManager, name: str, bytes: [u8]) needs { std.sys.Clock } fails { amber.Error }
pub fn SessionManager.session_kind(m: SessionManager, name: str) -> Option<amber.state.SessionKind> needs { std.sys.Fs }
pub fn SessionManager.snapshot_health(m: SessionManager) -> amber.state.SnapshotHealth needs { std.sys.Fs }
pub fn SessionManager.snapshot_interval_secs(m: SessionManager) -> u64
pub fn SessionManager.record_pi_hook(m: SessionManager, name: str, event: str, session_id: str, session_file: Option<str>, cwd: str, pid: u32, start_time: u64) needs { std.sys.Fs, std.sys.Clock } fails { amber.Error }
pub fn SessionManager.recovery_events(m: SessionManager, limit: u16) -> Vec<amber.proto.RecoveryEvent> needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.clear_recovery_events(m: SessionManager) needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.forget_closed(m: SessionManager, id: str) needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.memory_details(m: SessionManager) -> amber.proto.MemoryDetailsReport needs { std.sys.Fs, std.sys.Clock } fails { amber.Error }
pub fn SessionManager.get_memory_budget(m: SessionManager) -> BudgetStatus needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.store_effective_budget_kb(m: SessionManager, kb: Option<u64>)
pub fn SessionManager.effective_budget_kb(m: SessionManager) -> Option<u64>
pub fn SessionManager.live_pids(m: SessionManager) -> Vec<(str, u32)>
pub fn SessionManager.cgroup_memory_enabled(m: SessionManager) -> bool
pub fn SessionManager.cgroup_memory_sample(m: SessionManager) -> Option<(u64, Map<str, u64>)> needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.host_pressure_candidates(m: SessionManager, now_ms: u64, per_session_kb: Map<str, u64>) -> Vec<amber.host_pressure.HostPressureCandidate> needs { std.sys.Fs }
pub fn SessionManager.shadow_candidates(m: SessionManager, per_session_kb: Map<str, u64>, snapshot_ok: bool) -> Vec<amber.memory_guardian.ShadowCandidate> needs { std.sys.Fs }
pub fn SessionManager.pressure_suspend_pending_since(m: SessionManager) -> Option<u64>
pub fn SessionManager.memory_suspend_pending_since(m: SessionManager) -> Option<u64>
pub fn SessionManager.reload_memory_settings(m: SessionManager) needs { std.sys.Fs }
pub fn SessionManager.memory_settings(m: SessionManager) -> amber.state.MemoryConfig
pub fn SessionManager.thaw_stray(m: SessionManager, slot: u32) needs { std.sys.Fs } fails { amber.Error }
pub fn SessionManager.cgroup_location(m: SessionManager) -> Option<(str, str)>
pub fn SessionManager.pane_usage_kb(m: SessionManager, slot: u32) -> Option<(u64, u64)> needs { std.sys.Fs }
pub fn SessionManager.pane_held_kb(m: SessionManager, slot: u32) -> Option<u64> needs { std.sys.Fs }
pub fn SessionManager.pane_cpu_usec(m: SessionManager, slot: u32) -> Option<u64> needs { std.sys.Fs }
pub fn SessionManager.pane_kills(m: SessionManager, slot: u32) -> Option<(u64, u64)> needs { std.sys.Fs }
pub fn SessionManager.session_slot(m: SessionManager, name: str, session: amber.pty.PtySession) -> Option<u32> needs { std.sys.Fs }
pub fn SessionManager.announce_agent_end(m: SessionManager, session: amber.pty.PtySession) needs { std.os.Libc }
pub fn resolve_command_exe() -> str needs { std.sys.Fs, std.sys.Env } fails { amber.Error }
pub fn hook_command(executable: str) -> str
## amber.memory_guard
pub struct PaneRef | pub slot: u32, pub name: str, pub session: std.sync.Shared<amber.pty.PtySession>, pub limit_kb: Option<u64>, pub can_freeze: bool, pub protected: bool, pub workload: Option<str>
pub struct PauseSwitch
pub fn PauseSwitch.stop(p: PauseSwitch)
pub fn PauseSwitch.release(move p: PauseSwitch)
pub fn start(manager: view std.sync.Shared<amber.manager.SessionManager>, watchers: view std.sync.Shared<amber.watchers.Watchers>, started: view std.sync.Sink<amber.crew.Started>, meminfo: str) -> PauseSwitch needs { std.sys.Fs, std.sys.Threads, amber.host.Native } fails { amber.Error }
pub fn publish_pause_change(manager: amber.manager.SessionManager, watchers: amber.watchers.Watchers, name: str, kind: amber.proto.MemoryGuardKind, job: Option<str>) needs { std.sys.Fs, std.sys.Clock }
## amber.pane_tasks
pub struct Tasks
pub struct Permit
pub fn Tasks.start(manager: view std.sync.Shared<amber.manager.SessionManager>, meminfo: str, started: view std.sync.Sink<amber.crew.Started>) -> std.sync.Shared<Tasks> needs { std.sys.Threads, amber.host.Native } fails { amber.Error }
pub fn Tasks.release(move t: std.sync.Shared<Tasks>)
pub fn Tasks.poisoned(t: Tasks) -> bool
pub fn Tasks.admit(t: Tasks, connection: u64) -> Option<Permit>
pub fn Tasks.done(t: Tasks, move permit: Permit)
pub fn Tasks.forget_connection(t: Tasks, connection: u64)
pub fn Tasks.answer(t: Tasks, open: Vec<str>, history: bool) -> amber.tasks.TasksReport needs { std.sys.Fs, std.sys.Clock, std.sys.Threads, amber.host.Native }
pub fn Tasks.look_again(t: Tasks)
## amber.task_actions
pub struct Request | pub pane: str, pub pid: u32, pub start_time: u64, pub whole_tree: bool, pub action: str
pub struct Done | pub reached: u32, pub advice: Option<str>
pub fn act(manager: amber.manager.SessionManager, request: Request) -> Done needs { std.sys.Fs, std.sys.Clock, std.os.Libc } fails { amber.Error }
## amber.memory_details
pub struct LiveSession | pub key: ObservationKey, pub session: std.sync.Shared<amber.pty.PtySession>
pub fn collect_cached(owner: str, cgroups: amber.cgroup.CgroupManager, move sessions: Vec<LiveSession>, is_current: (ObservationKey) -> bool) -> amber.proto.MemoryDetailsReport needs { std.sys.Fs, std.sys.Clock }
## amber.memory_guardian
pub fn start(manager: view std.sync.Shared<amber.manager.SessionManager>, watchers: view std.sync.Shared<amber.watchers.Watchers>, started: view std.sync.Sink<amber.crew.Started>, config: amber.state.MemoryConfig, pressure: amber.state.PressureConfig) needs { std.sys.Threads, amber.host.Native } fails { amber.Error }
## amber.supervisor
pub fn run_session(root: str, name: str, socket: str, kind: str, slot: Option<u32>) needs { std.sys.Stdio, std.sys.Fs, std.sys.Threads, std.sys.Clock, std.sys.Env, std.os.Libc, amber.host.Native } fails { amber.Error }
## amber.cgroup
pub struct CgroupManager
## amber.host_pressure
pub struct HostPressureCandidate
```

Errors are `amber.Error` with Rust's words. `&dyn Fn() -> bool` became an `Atomic<bool>`. The activity hook became `set_activity(watchers, name)`.

## 4. Backpressure and slow clients

Each subscriber has a channel of 8 chunks. All full: `pty` keeps the chunk, drops read interest on that master, and retries on `drained` or every 2 ms. One full while others take: removed 300 ms after the first of them took the chunk (Rust's 150 rounds of 2 ms). A deadline, not a count of loop turns, which `drained` and other panes drive. No byte is skipped for a live subscriber. Other panes keep running. All client sockets are non-blocking; `write_bounded(conn, bytes, timeout)` loops `send_from` and polls for writable against one wall-clock deadline (8 s per frame, 1 s for watcher frames), under `out`; on timeout or error it shuts the socket down. No `SO_SNDTIMEO`, so nothing to save and restore. Watchers: queue of 1024, `try_send` only, full or closed evicts. The reader thread never writes a backlog. There is no deadline for an unfinished frame, as in Rust: every client has its own reader thread, so it holds up only itself, and a deadline would drop an app that was paused in the middle of a frame.

| Rust test | Mechanism |
|---|---|
| wedged_client | 8 s deadline shuts the socket; cleanup unsubscribes; the pane resumes |
| backlog_hol | the forwarder writes the backlog; the reader goes on to the next frame |
| snapshot_stall | snapshot copies the ring under `ring` only and writes with no lock that input takes |
| input_isolation (10) | non-blocking master and bounded queue per pane (512 KiB, 128 frames, 8 MiB total) on one thread; cancel at incarnation change; outcomes per connection |
| resume_attach (7) | `subscribe_from` under `ring`, `modes`, `subs`; `AttachBacklog` first, then one replay frame |
| socket, watch, dump_backlog, activity | same code paths; watcher eviction as above |

## 5. Lifecycle

- **Exit and EOF.** Exit status only from the pidfd and `try_wait`. On exit: publish code (atomic, `WaitFlag`), close input, drain up to 100 ms or EOF, release the subscriber sinks, set `exit_teardown_done`. A chunk held for a full subscriber is still delivered: it keeps its own shared sinks until taken or `.Closed`, as Rust's sender clones do. Reap by pid, never `waitpid(-1)`.
- **Kill.** Carried out by `pty` for the caller, who waits up to 5 s: cancel input; `kill_process_tree` (SIGKILL to the leader's group and to every descendant in the process table, read before the first signal). On Linux the rest of the session is left alone, as in Rust: a process the user detached into a group of its own lives on. A reaped leader's group is still signalled. Then wait on the flag.
- **Boot.** `prepare_socket` before any state; then watchers, config, cgroups, manager, hooks, `thaw_all_workloads`, `restore` (serial prepare, parallel spawns, serial commit), timers, guards, task recorder, accept. Block signals before the first thread (host does).
- **Rename.** Manager, under `maintenance`: thaw; a shell keeps its child; an agent stops and respawns with rollback. Daemon drops the old name's subscriptions.
- **Snapshot timer** sleeps in steps on a stop flag, reaps, broadcasts removals, snapshots.
- **SIGTERM/INT** (main): stop the pause switch, thaw all, `shutdown_after_final_snapshot` (marker only on success), then `_exit` through a new `Native.exit`, as Rust's `process::exit`: no joins, no releases. The unit's `TimeoutStopSec` is 10 s; nothing on this path may wait on a client or a worker except `maintenance`.

## 6. Test seams

| Rust seam | In Blood |
|---|---|
| fake clock (`_with_clock`, `now_ms` arguments) | pass `now_ms`; for the two `_with_clock` functions pass a `Vec<u64>` script the code pops |
| injected closures (`apply_action`, `step`) | keep as inline closure parameters |
| stored hooks (`cpu_reconcile_hook`, reopen probe) | a field `Option<Shared<Gate>>` (two `WaitFlag`s, a log); code calls `at(point)` |
| `lock_*_for_test` | the test thread takes the lock in a closure and waits on a flag with a timeout while a spawned thread runs |
| private fields, `with_test_shell`, inserted fake sessions | tests in the same namespace see `priv`; same helpers (B keeps `fake_supervisor`, `while_sessions_are_locked` in `manager_test_support.blood` for D) |
| marker files `.fail-restore`, `.fail-prepare-N` | unchanged |
| `.panic-restore`, thread panics | `blood test` does not contain traps: test with a built binary in `host/check.sh` |
| mock `Write` | InputQueue is pure; socket tests use a real socketpair with small buffers |
| counting allocator (`guard_alloc`) | no Blood equivalent found: list as not ported, check with a heap profiler |
| `set_var` | pass the value as a parameter; never change the process environment in a test |

Every wait in a test has a timeout. Fake agents are scripts run through `/bin/sh`, so no test execs a file another thread still holds open.

## 7. Order and ownership

| Worker | Owns (under `blood/daemon/` unless said) | Integration tests | Testable alone |
|---|---|---|---|
| A | pty, input_queue, pane_jobs, vendored `blood/pty/`, iface_pty | kill_group, activity | everything |
| B | manager, capture_queue, iface_manager | restart, slots, run_state, golden_state | pure functions, capture_queue, metadata paths; spawning once A is in |
| C | daemon, transport, watchers, iface_crew, `host/`, `main.blood`, `package.blood`, `build.sh` | socket, watch, wedged_client, backlog_hol, snapshot_stall, input_isolation, resume_attach, dump_backlog, duplicate_daemon | watchers, transport, framing, write_bounded, prepare_socket; sockets once B is in |
| D | memory_*, pause_guard, pane_tasks, task_actions, iface_guard, `mlock` shim | guard_alloc, task_manager | guardian, pause guard on a fake cgroup tree, pure task code |
| E | supervisor, usage, search, the commands `run` and `hook` (`daemon/cmd_run.blood`, `daemon/cmd_hook.blood`) | claude_, codex_, pi_supervise, usage_control | nearly everything, with a fake daemon socket |

Publish order, so nobody waits long: A first copies back a `pty.blood` that spawns, reads, writes, resizes and exits; C first copies back `crew`, `host` arms, watchers and transport; then B's create/session/remove; then D and C integrate. The leaf modules (cgroup, procinfo, proc_facts, headroom, host_pressure, task_model, pane_limit, memory_history, platform, json, pi_bridge and the agent modules) are finished; use them, don't stub them. C alone edits `package.blood`; A tells C the lines its package needs. Each finishes with `blood test`, `check` and `lint` clean.
