# Amber Memory Containment Implementation Plan (stages 1 and 2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One runaway pane can no longer freeze this machine or get another app killed, and amber becomes the only thing setting pane memory limits.

**Architecture:** Each pane's `workload` cgroup gets a hard `memory.max` and a swap cap, with jobs marked to die before the agent. Two new daemon threads do the rest: `guard` watches machine-wide free memory and pauses the pane that is eating it, and `pane-watch` applies marks, reports kills and records history. The guard thread never touches disk or a manager lock, so it still works while the machine is stalling.

**Tech Stack:** Rust (`amber-core`, `amber`; std, `libc`, `nix`, no new dependency), TypeScript strict, React, vitest, Python 3 for the replay, systemd user units.

**Spec:** `docs/superpowers/specs/2026-12-24-amber-memory-ownership-design.md`

**Scope:** Spec stages 1 (contain) and 2 (hand over). Stages 3, 4 and 5 (free early, use less, explain) get their own plans once stage 2 is live, because their thresholds should be checked against recorded history.

## Global Constraints

- Default pane limit: 25% of RAM rounded to the nearest GiB, at least 2 GiB. Swap cap: one eighth of the limit. Largest custom limit: 75% of RAM. There is no "off" value for a pane.
- `memory.high` is `max` on the session and its children. `memory.oom.group` is 0.
- Pause below 8% free, clear above 25% free for 10 s. Grew at least 256 MiB and at least half of the drop. At most one pause every 2 s. Continue exempts for 60 s. At most three automatic resumes in 10 minutes.
- Job kill priority margin: `clamp(1.25 × agent memory ÷ pane limit × 1000, 100, 600)`, refreshed every 2 s for panes above 25% of their limit.
- Program names only. Never read, log, store or send a command line, environment value, prompt, reply or terminal content.
- New protocol messages are additive, go only to clients that opted in, and are added to `known_control_variant` in `crates/amber-core/src/proto.rs`.
- No new runtime dependency for `amber`. No bytes injected into a pty.
- macOS and Windows compile and behave as today. Every cgroup function returns "unavailable" there.
- Any cgroup write that fails leaves the pane running, without a limit, and visibly so.
- Never touch the live daemon, its socket or `~/.local/state/amber-ide` before Task 15. Private daemons use their own root, socket and `HOME`. With the real `HOME`, a daemon registers its own path in `~/.claude/settings.json` and leaves a dead hook behind when its folder is deleted.
- The machine is short of memory. Build and test with `-j 6`. Run independent suites in parallel only when `MemAvailable` is above 10 GB.
- Work in `~/worktrees/amber-ide/memory-containment` on branch `feat/memory-containment`, from current `main`. Approving this plan authorizes local commits on that branch. It does not authorize push, merge, install, restart or machine changes.
- Conventional commit messages, with no `Co-Authored-By` line.
- Existing tests may change only where the spec changes the behaviour they assert. Those are named in the tasks.

## Review Focus

1. **Slow growth below the pause line** (say 40 MB/s, too slow for the 3 s rule): it must still be paused, not left to exhaust memory. → Task 8
2. **A job that reads or writes huge files** (clone, large build): cached file data must neither trigger a pause nor get the job killed. → Tasks 3 and 8
3. **A pane closed, renamed, frozen or restarted while paused:** nothing stays stuck and the next process doesn't start paused. → Task 9
4. **The job ends, or its process id is reused, between showing "Stop biggest job" and the click:** only the job shown may be killed. → Task 9
5. **Nonsense config** (`pause_below_pct = 90`, clear below pause, a 10 MB limit): safe values are used, and a typo can't pause or kill everything. → Task 1

## File Structure

| File | Responsibility |
|---|---|
| `crates/amber/src/pane_limit.rs` (new) | Pure rules: default limit, swap cap, validation, kill priority |
| `crates/amber/src/pane_jobs.rs` (new) | Sample a pane's processes, find the agent, the biggest job and what was killed |
| `crates/amber/src/headroom.rs` (new) | Pure policy: when to pause, resume or blame an outside app |
| `crates/amber/src/memory_guard.rs` (new) | The `guard` and `pane-watch` threads that connect the above to the daemon |
| `crates/amber/src/memory_history.rs` (new) | History records, files, retention, outside groups |
| `crates/amber/src/cgroup.rs` | Limit, freeze, event and process-list primitives |
| `crates/amber/src/manager.rs`, `pty.rs` | Limit persistence, paused state, resolving a pause |
| `crates/amber/src/supervisor.rs` | Memory kills are not crashes |
| `crates/amber-core/src/{state,proto}.rs` | Config, metadata, messages |
| `app/src/renderer/memoryGuard.ts`, `MemoryGuardNotices.tsx`, `MemoryLimitDialog.tsx` (new) | Wording, pause overlay and kill notice, limit dialog |
| `scripts/memory-replay.py` (new) | The crash replay that decides whether this ships |

---

### Task 1: Limit rules, config and metadata

**Files:**
- Create: `crates/amber/src/pane_limit.rs` (add `pub mod pane_limit;` to `lib.rs`)
- Modify: `crates/amber-core/src/state.rs` (`MemoryConfig`, `SessionMeta`)
- Modify: `crates/amber/src/manager.rs` (`set_memory_budget`)

**Interfaces:**
- Produces, in `pane_limit.rs`:
  - `pub fn default_pane_max_kb(physical_kb: u64) -> u64`
  - `pub fn swap_max_kb(limit_kb: u64) -> u64`
  - `pub fn largest_pane_limit_kb(physical_kb: u64) -> u64` (75% of RAM, rounded down to a MiB)
  - `pub enum LimitError { TooSmall { min_kb: u64 }, TooLarge { max_kb: u64 }, BelowCurrentUse { current_kb: u64 } }` with `Display`
  - `pub fn validate_pane_limit_kb(requested_kb: u64, physical_kb: u64, current_kb: u64) -> Result<u64, LimitError>` (explicit minimum 512 MiB)
  - `pub fn suggested_limit_kb(limit_kb: u64, physical_kb: u64) -> Option<u64>` (double, capped at the largest; `None` when not larger)
  - `pub fn job_oom_score_adj(agent_adj: i32, agent_rss_kb: u64, limit_kb: u64) -> i32` (never above 1000)
- Produces, in `MemoryConfig`: `pane_limit: bool`, `pane_max_mb: Option<u64>`, `emergency_pause: bool`, `pause_below_pct: u8`, `clear_above_pct: u8`, `history: bool`, and `pub fn normalized(&self) -> MemoryConfig`
- Produces, in `SessionMeta`: `memory_limit_mb: Option<u64>` (serde default, skipped when `None`)

- [ ] **Step 1: Write failing tests in `pane_limit.rs`**

```rust
const GIB: u64 = 1024 * 1024;
#[test]
fn default_limit_is_a_quarter_of_ram_rounded_with_a_floor() {
    assert_eq!(default_pane_max_kb(32_620_692), 8 * GIB); // this machine
    assert_eq!(default_pane_max_kb(64 * GIB), 16 * GIB);
    assert_eq!(default_pane_max_kb(4 * GIB), 2 * GIB);
    assert_eq!(swap_max_kb(8 * GIB), GIB);
}
#[test]
fn explicit_limits_are_bounded_and_never_below_current_use() {
    let ram = 32 * GIB;
    assert_eq!(validate_pane_limit_kb(16 * GIB, ram, 3 * GIB).unwrap(), 16 * GIB);
    assert!(matches!(validate_pane_limit_kb(25 * GIB, ram, 0), Err(LimitError::TooLarge { max_kb }) if max_kb == 24 * GIB));
    assert!(matches!(validate_pane_limit_kb(10 * 1024, ram, 0), Err(LimitError::TooSmall { .. })));
    assert!(matches!(validate_pane_limit_kb(2 * GIB, ram, 3 * GIB), Err(LimitError::BelowCurrentUse { current_kb }) if current_kb == 3 * GIB));
}
#[test]
fn suggestion_doubles_until_the_ceiling() {
    assert_eq!(suggested_limit_kb(8 * GIB, 32 * GIB), Some(16 * GIB));
    assert_eq!(suggested_limit_kb(16 * GIB, 32 * GIB), Some(24 * GIB));
    assert_eq!(suggested_limit_kb(24 * GIB, 32 * GIB), None);
}
#[test]
fn jobs_always_outrank_the_agent_by_the_smallest_margin_that_works() {
    assert_eq!(job_oom_score_adj(200, 500 * 1024, 8 * GIB), 300);        // floor of 100
    assert_eq!(job_oom_score_adj(200, 172 * 1024, 400 * 1024), 737);     // the measured case
    assert_eq!(job_oom_score_adj(200, 7 * GIB, 8 * GIB), 800);           // cap of 600
    assert_eq!(job_oom_score_adj(900, 7 * GIB, 8 * GIB), 1000);
}
```

- [ ] **Step 2: Write failing tests in `state.rs`**

```rust
#[test]
fn memory_guard_settings_default_on_and_load_from_old_files() {
    let cfg: MemoryConfig = toml::from_str("budget_mb = 28672\nsession_high_mb = 12288\n").unwrap();
    assert!(cfg.pane_limit && cfg.emergency_pause && cfg.history);
    assert_eq!((cfg.pause_below_pct, cfg.clear_above_pct, cfg.pane_max_mb), (8, 25, None));
}
#[test]
fn nonsense_guard_settings_become_safe_ones() {
    let bad = MemoryConfig { pause_below_pct: 90, clear_above_pct: 5, pane_max_mb: Some(10), ..Default::default() };
    let ok = bad.normalized();
    assert_eq!((ok.pause_below_pct, ok.clear_above_pct, ok.pane_max_mb), (8, 25, None));
    let edge = MemoryConfig { pause_below_pct: 20, clear_above_pct: 22, ..Default::default() }.normalized();
    assert_eq!((edge.pause_below_pct, edge.clear_above_pct), (20, 25));
}
#[test]
fn session_metadata_without_a_custom_limit_is_unchanged_on_disk() {
    let json = serde_json::to_string(&sample_session("s")).unwrap(); // existing fixture, state.rs:1534
    assert!(!json.contains("memory_limit_mb"));
}
```

  `normalized` rules: `pause_below_pct` outside 2..=30 becomes 8. `clear_above_pct` outside 10..=60 becomes 25, then is raised to at least `pause_below_pct + 5`. `pane_max_mb` below 512 becomes `None`.

- [ ] **Step 3: Write a failing manager test for a live-edited config**

  `budget_change_keeps_settings_edited_on_disk`: start a manager, rewrite `config.toml` on disk with `emergency_pause = false`, call `set_memory_budget(Some(4096))`, reload the file, and assert `emergency_pause == false` and `budget_mb == Some(4096)`. Today it saves its startup copy and loses the edit.

- [ ] **Step 4: Run them and see them fail**

Run: `cargo test -j 6 -p amber-core memory_ && cargo test -j 6 -p amber --lib -- pane_limit budget_change_keeps`
Expected: compile errors for the missing items, then the manager test failing on `emergency_pause`.

- [ ] **Step 5: Implement.** In `set_memory_budget`, start from `self.store.load_config()?` instead of `self.cfg.clone()`.
- [ ] **Step 6: Run the same command.** Expected: PASS. Also run `cargo test -j 6 -p amber-core`.
- [ ] **Step 7: Commit** `feat(memory): add pane limit rules and settings`

---

### Task 2: Cgroup primitives

**Files:** Modify and test `crates/amber/src/cgroup.rs`

**Interfaces:**
- Produces on `CgroupManager`:
  - `pub fn set_workload_limit(&self, slot: u32, limit_kb: Option<u64>) -> io::Result<LimitOutcome>` (`None` writes `max` to both files)
  - `pub enum LimitOutcome { Applied, AppliedWithoutSwapCap, Unavailable }`
  - `pub fn set_workload_frozen(&self, slot: u32, frozen: bool) -> io::Result<bool>`
  - `pub fn thaw_all(&self) -> io::Result<usize>` (count of groups that were frozen)
  - `pub fn workload_kills(&self, slot: u32) -> io::Result<Option<u64>>` (`oom_kill` from `memory.events.local` plus the `user.oomd_kill` mark when present)
  - `pub fn workload_pids(&self, slot: u32) -> io::Result<Vec<u32>>`
  - `pub fn workload_path(&self, slot: u32) -> Option<PathBuf>`
- Produces: `pub fn workload_kills_from_current(slot: u32) -> io::Result<Option<u64>>` for the supervisor, resolved the way `kill_workload_from_current` does
- Removes: `session_high_bytes`, `set_session_high_kb`, `rewrite_session_high`, `SESSION_HIGH_UNSET`

- [ ] **Step 1: Extend the `test_root` layout** in `prepare_session` so `workload` also holds `memory.max`, `memory.swap.max` and `memory.high` = `max`, `memory.oom.group` = `0`, `cgroup.freeze` = `0`, `memory.events.local` = `oom 0\noom_kill 0\n`. The parent's `memory.high` becomes `max`.
- [ ] **Step 2: Write failing tests**

```rust
#[test]
fn new_sessions_have_no_soft_limit_and_a_killable_workload() {
    let (temp, m) = fake(3); // tempdir + CgroupManager::test_root + prepare_session(3)
    let s = temp.path().join("session-3");
    assert_eq!(body(&s.join("memory.high")), "max");
    assert_eq!(read_user_xattr(&s.join("workload"), "user.oomd_avoid"), None);
    assert_eq!(read_user_xattr(&s.join("workload"), "user.oomd_omit"), None);
    assert!(read_user_xattr(&s.join("supervisor"), "user.oomd_omit").is_some());
    let _ = m;
}
#[test]
fn a_limit_sets_memory_and_swap_together_and_can_be_removed() {
    let (temp, m) = fake(3);
    let w = temp.path().join("session-3/workload");
    assert_eq!(m.set_workload_limit(3, Some(8 * 1024 * 1024)).unwrap(), LimitOutcome::Applied);
    assert_eq!((body(&w.join("memory.max")), body(&w.join("memory.swap.max"))), ("8589934592".into(), "1073741824".into()));
    m.set_workload_limit(3, None).unwrap();
    assert_eq!((body(&w.join("memory.max")), body(&w.join("memory.swap.max"))), ("max".into(), "max".into()));
}
#[test]
fn a_kernel_without_swap_accounting_still_gets_the_memory_limit() {
    let (temp, m) = fake(3);
    std::fs::remove_file(temp.path().join("session-3/workload/memory.swap.max")).unwrap();
    assert_eq!(m.set_workload_limit(3, Some(2 * 1024 * 1024)).unwrap(), LimitOutcome::AppliedWithoutSwapCap);
}
#[test]
fn disabled_containment_reports_unavailable_not_an_error() {
    let m = CgroupManager::disabled();
    assert_eq!(m.set_workload_limit(3, Some(1)).unwrap(), LimitOutcome::Unavailable);
    assert!(!m.set_workload_frozen(3, true).unwrap());
    assert_eq!(m.thaw_all().unwrap(), 0);
}
#[test]
fn thaw_all_clears_every_frozen_workload() {
    let (temp, m) = fake(3);
    m.prepare_session(4).unwrap();
    m.set_workload_frozen(3, true).unwrap();
    assert_eq!(m.thaw_all().unwrap(), 1);
    assert_eq!(body(&temp.path().join("session-3/workload/cgroup.freeze")), "0");
}
#[test]
fn killing_a_tree_always_leaves_it_thawed() {
    // A new process placed in a group left frozen would start paused.
    let (temp, _m) = fake(3);
    let w = temp.path().join("session-3/workload");
    std::fs::write(w.join("cgroup.kill"), "").unwrap();
    std::fs::write(w.join("cgroup.freeze"), "1").unwrap();
    assert!(kill_tree(&w).unwrap());
    assert_eq!(body(&w.join("cgroup.freeze")), "0");
}
```

- [ ] **Step 3: Run** `cargo test -j 6 -p amber --lib cgroup::` and see the new tests fail.
- [ ] **Step 4: Implement.** `protect_session_from_oomd` no longer marks the workload. `kill_tree` writes `0` to `cgroup.freeze` after the group is empty and ignores a missing file. Write the swap cap before the memory limit.
- [ ] **Step 5: Update tests whose behaviour the spec changes:** the `user.oomd_avoid` assertion near `cgroup.rs:1084` now expects no mark; the budget test at `manager.rs:4443` expects `memory.high` to be `max` before and after a budget change; the test at `cgroup.rs:1267` that sets a session high is replaced by the limit test above. In `state.rs`, `session_high_mb` still parses, so keep the assertions at 2377 and 2391 and delete `session_high_kb()` with its assertion at 2406.
- [ ] **Step 6: Keep `BudgetApplied.session_high_kb` on the wire** and fill it with the default pane limit, since both UIs already label it as the per-pane ceiling. Update its doc comment.
- [ ] **Step 7: Run** `cargo test -j 6 -p amber --lib && cargo clippy -j 6 --workspace --all-targets -- -D warnings`. Expected: PASS, no warnings.
- [ ] **Step 8: Commit** `feat(cgroup): replace the soft session limit with hard limit and pause primitives`

---

### Task 3: Apply, change and show pane limits

**Files:**
- Modify: `crates/amber/src/manager.rs` (the four `cgroups.prepare_session` calls near 1022, 1205, 1972 and 4143; `session_infos`), `crates/amber/src/lib.rs`, `crates/amber/src/daemon.rs`, `crates/amber/src/main.rs`, `crates/amber-core/src/proto.rs`
- Test: same files, plus `crates/amber/tests/claude_supervise.rs`

**Interfaces:**
- Consumes: Tasks 1 and 2
- Produces on `SessionManager`: `pub fn pane_limit_kb(&self, meta: &SessionMeta) -> Option<u64>`, `pub fn set_pane_memory_limit(&self, name: &str, mb: Option<u64>) -> anyhow::Result<SessionInfo>`, `pub fn reapply_pane_limits(&self, config: &MemoryConfig)`
- Produces in `proto.rs`: `pub const FEATURE_MEMORY_GUARD: &str = "memory-guard"` (added to `supported_features()`), `ControlMsg::SetPaneMemoryLimit { name: String, #[serde(default)] mb: Option<u64> }`, and on `SessionInfo`: `memory_limit_kb: u64` (0 means no limit in force) and `memory_limit_custom: bool`, both serde default
- Produces: CLI `amber limit <pane> [size|default]`

- [ ] **Step 1: Write failing manager tests** using the existing fake-cgroup manager fixture:
  - `every_way_of_starting_a_pane_applies_its_limit`: create, restore from disk, agent rename, and a rolled-back rename each leave `workload/memory.max` at the expected bytes.
  - `a_custom_limit_survives_rename_and_restart_and_default_clears_it`: set 3072 MiB, rename, rebuild the manager from the same root, assert 3 GiB on disk and `memory_limit_custom == true`. Then set `None` and assert the default.
  - `lowering_below_current_use_is_refused_and_changes_nothing`: write `memory.current` as 3 GiB, request 2048, assert the error contains `3.0 GiB` and that the metadata and `memory.max` are unchanged.
  - `an_unwritable_limit_never_blocks_the_pane`: remove `memory.max` before the write, assert create succeeds, `memory_limit_kb == 0`, and exactly one `memory.limit_unavailable` recovery event exists after three attempts.
  - `turning_pane_limits_off_writes_max_everywhere`: `reapply_pane_limits` with `pane_limit: false`.
- [ ] **Step 2: Write failing protocol tests:** round trip for `SetPaneMemoryLimit`; a `SessionInfo` JSON without the new fields decodes to `0` and `false`; `known_control_variant("SetPaneMemoryLimit")`.
- [ ] **Step 3: Write a failing delegated test** `a_job_that_streams_a_file_twice_its_limit_is_not_killed` in `claude_supervise.rs`, marked `#[ignore]` like its neighbours: private daemon, `pane_max_mb = 512`, a shell pane runs `dd if=/dev/zero of=big bs=1M count=1024 && cat big >/dev/null; echo done-$?`. Assert the output contains `done-0` and `oom_kill` is 0.
- [ ] **Step 4: Run** `cargo test -j 6 -p amber-core proto:: && cargo test -j 6 -p amber --lib manager::` and see them fail.
- [ ] **Step 5: Implement.** Call one private `apply_pane_limit(&self, meta: &SessionMeta)` straight after each successful `prepare_session`. It never returns an error to the caller. Persist changes the way `set_protected` does, keeping `updated`. In `daemon.rs`, copy the `SetProtected` handler: recovery event `memory.limit_changed`, then a `SessionsChanged` broadcast.
- [ ] **Step 6: Add the CLI**, modelled on `run_protect` and reusing `parse_size_mb`. With no size it prints `#44 agent-hub: 8.0 GiB (default), using 1.2 GiB`. Accept `default`; reject `auto` and `0` with `use "default" to go back to the automatic limit`. Test the argument parsing in `main.rs`.
- [ ] **Step 7: Run** Step 4's command plus `cargo test -j 6 -p amber --test claude_supervise a_job_that_streams -- --ignored`. Expected: PASS.
- [ ] **Step 8: Commit** `feat(memory): give every pane a hard, adjustable memory limit`

---

### Task 4: Know a pane's processes and mark jobs first to die

**Files:** Create `crates/amber/src/pane_jobs.rs`, `crates/amber/src/memory_guard.rs`. Modify `crates/amber/src/lib.rs`.

**Interfaces:**
- Produces in `pane_jobs.rs`:
  - `pub struct JobProcess { pub pid: u32, pub ppid: u32, pub start_time: u64, pub comm: String, pub rss_kb: u64 }`
  - `pub struct JobTree { pub label: String, pub rss_kb: u64, pub pids: Vec<(u32, u64)> }` (pid and start time)
  - `pub fn sample(pids: &[u32]) -> Vec<JobProcess>` (reads only `/proc/<pid>/stat` and `statm`)
  - `pub fn principal_pid(session_pid: u32, members: &[JobProcess]) -> Option<u32>`
  - `pub fn biggest_job(principal: u32, members: &[JobProcess]) -> Option<JobTree>`
- Produces in `memory_guard.rs`:
  - `pub struct PaneRef { pub slot: u32, pub name: String, pub session: Arc<PtySession>, pub limit_kb: Option<u64> }`
  - `pub fn start(manager: Arc<SessionManager>, watchers: Arc<Watchers>, meminfo: PathBuf)`
  - `struct PaneWatch` with `fn tick(&mut self, now_ms: u64)`, run once a second by the `pane-watch` thread
- Produces on `SessionManager`: `pub fn guard_panes(&self) -> Vec<PaneRef>`

`principal_pid`: the session's own pid when it is a member (shell pane), otherwise the member whose parent is the session's pid (the agent under `amber run`). A member whose parent is outside the pane for any other reason is an orphaned job, not the agent.

`biggest_job`: group members into trees whose root is a direct child of the principal, or an orphan. Return the tree with the most memory, labelled with its largest process's name. Return `None` below 256 MiB, which keeps ordinary helpers from being offered.

- [ ] **Step 1: Write failing tests** with hand-built `JobProcess` lists: `the_agent_is_the_supervisors_child`, `a_shell_pane_is_its_own_principal`, `an_orphan_is_a_job_not_the_agent`, `the_biggest_job_is_a_whole_tree_named_after_its_largest_process` (a `bash` root with a 5 GiB `node` child returns label `node` and both pids), `small_helpers_are_never_offered`.
- [ ] **Step 2: Write a failing Linux test** `marks_jobs_but_never_the_agent`: spawn two real `sleep` children, treat one as the principal, call `apply_marks(principal: u32, members: &[JobProcess], limit_kb: u64)`, then read `/proc/<pid>/oom_score_adj`. The job rose by at least 100 and the principal is unchanged.
- [ ] **Step 3: Write a failing test** `config_edits_take_effect_without_a_restart`: `PaneWatch::tick` re-reads `config.toml` when its modified time changes, at most every 5 s, and calls `reapply_pane_limits`.
- [ ] **Step 4: Run** `cargo test -j 6 -p amber --lib -- pane_jobs:: memory_guard::` and see them fail.
- [ ] **Step 5: Implement.** Every 2 s, sample panes above 25% of their limit and mark them. Ignore processes that have exited. Log a permission failure once per pane. Start the threads in `lib.rs` after `memory_guardian::start`. Add a hidden `--meminfo <path>` option to `amber daemon`, default `/proc/meminfo`, for the replay, and pass it through `daemon_main(root, socket, meminfo)`.
- [ ] **Step 6: Run** the same command. Expected: PASS.
- [ ] **Step 7: Commit** `feat(memory): mark pane jobs to be killed before the agent`

---

### Task 5: Say what was killed

**Files:** Modify `pane_jobs.rs`, `memory_guard.rs`, `watchers.rs`, `daemon.rs`, `crates/amber-core/src/proto.rs`

**Interfaces:**
- Produces in `proto.rs`:
  - `pub struct JobInfo { pub label: String, pub rss_kb: u64, pub certain: bool }`
  - `pub enum MemoryGuardKind { JobKilled, AgentKilled, AgentParked, Paused, Resumed, OutsidePressure, LimitUnavailable }` (kebab-case)
  - `ControlMsg::WatchMemoryGuard { version: u16 }`
  - `ControlMsg::MemoryGuard { kind: MemoryGuardKind, name: Option<String>, job: Option<JobInfo>, limit_kb: u64, suggested_limit_kb: u64, at: u64 }`
- Produces: `Watchers::register_guard(&self, writer, version: u16)` and `Watchers::broadcast_guard(&self, msg: &ControlMsg)`, with a `guard_version` on `Entry` following `pi_version`
- Produces: `pane_jobs::killed_job(before: &[JobProcess], after: &[JobProcess], kills: u64) -> JobInfo`

- [ ] **Step 1: Write failing tests**

```rust
#[test]
fn one_missing_process_is_named_with_certainty() {
    let k = killed_job(&[p(10, "claude", 300), p(11, "node (vitest)", 5_000_000)], &[p(10, "claude", 300)], 1);
    assert_eq!((k.label.as_str(), k.rss_kb, k.certain), ("node (vitest)", 5_000_000, true));
}
#[test]
fn several_missing_processes_name_the_largest_as_likely() {
    let k = killed_job(&[p(11, "node", 900), p(12, "cc1plus", 4_000)], &[], 1);
    assert_eq!((k.label.as_str(), k.certain), ("cc1plus", false));
}
#[test]
fn growth_too_fast_to_sample_still_produces_a_report() {
    let k = killed_job(&[], &[], 1);
    assert_eq!((k.label.as_str(), k.rss_kb, k.certain), ("a job", 0, false));
}
```

- [ ] **Step 2: Write failing watcher tests:** `only_opted_in_clients_receive_guard_events` (a `WatchSessions`-only client receives nothing and stays connected), and protocol round trips for the new messages, including `"job-killed"` as the wire spelling.
- [ ] **Step 3: Write a failing `PaneWatch` test** `a_rising_kill_count_reports_once`: with a fake cgroup, raise `oom_kill` from 0 to 2 between ticks. Expect one `JobKilled` broadcast and one `memory.job_killed` recovery event. A third tick with no change adds nothing. A pane first seen with a count of 5 reports nothing.
- [ ] **Step 4: Run** `cargo test -j 6 -p amber-core proto:: && cargo test -j 6 -p amber --lib -- pane_jobs:: memory_guard:: watchers::` and see them fail.
- [ ] **Step 5: Implement.** Keep the process list each second for panes above 50% of their limit. Fill `suggested_limit_kb` from `pane_limit::suggested_limit_kb`, 0 when `None`.
- [ ] **Step 6: Run** the same command. Expected: PASS.
- [ ] **Step 7: Commit** `feat(memory): report which job a pane limit killed`

---

### Task 6: A memory kill is not a crash

**Files:** Modify and test `crates/amber/src/supervisor.rs`, `crates/amber/src/memory_guard.rs`

**Interfaces:**
- Consumes: `cgroup::workload_kills_from_current`
- Produces: `struct MemoryDeaths` with `fn allow_free_retry(&mut self, now: Instant) -> bool` (three free retries in any 10 minutes)

- [ ] **Step 1: Write failing supervisor tests:** `memory_deaths_do_not_use_up_crash_retries` (`allow_free_retry` is true three times, false the fourth, true again after 10 minutes); `an_ordinary_sigkill_still_counts_as_a_crash` (kill count unchanged); `an_old_kill_does_not_excuse_a_later_crash` (count rose more than 2 s before exit).
- [ ] **Step 2: Write a failing `PaneWatch` test** `a_second_agent_death_in_ten_minutes_parks_the_pane`: when the kill count rises and the principal pid is gone, the first event is `AgentKilled`. The second within 10 minutes calls `manager.suspend(name, SuspendOrigin::Pressure)` and sends `AgentParked`.
- [ ] **Step 3: Write a failing delegated test** `an_agent_killed_by_its_limit_resumes_the_same_conversation`, ignored like its neighbours: `pane_max_mb = 512`. The fake agent records an id, then allocates 800 MiB on its first run only. Assert the second launch's arguments contain `--resume` and that id, the scrollback still holds the first run's marker, and the run state returns to `claude`.
- [ ] **Step 4: Run** `cargo test -j 6 -p amber --lib -- supervisor:: memory_guard::` and see them fail.
- [ ] **Step 5: Implement.** In the wait loop, sample the kill count once a second. On a `Signaled` exit whose count rose since the last sample and `allow_free_retry`, call `reclaim_workload`, reset `escalation` and `prev_recording` as a resume does, wait 1 s and relaunch without raising `attempts`. If automatic parking fails, leave the pane to the supervisor and record the error.
- [ ] **Step 6: Run** the same command plus the delegated test with `-- --ignored`. Expected: PASS.
- [ ] **Step 7: Commit** `feat(supervisor): resume an agent that ran out of memory`

---

### Task 7: Record memory history

**Files:** Create `crates/amber/src/memory_history.rs`. Modify `memory_guard.rs`, `lib.rs`.

**Interfaces:**
- Produces:
  - `pub struct GroupSample { pub label: String, pub kb: u64 }`
  - `pub struct PaneRecord { pub slot: u32, pub name: String, pub kb: u64, pub swap_kb: u64 }`
  - `pub struct HistoryRecord { pub at: u64, pub total_kb: u64, pub available_kb: u64, pub swap_free_kb: u64, pub memory_full_avg10: Option<f64>, pub panes: Vec<PaneRecord>, pub outside: Vec<GroupSample> }` (serde)
  - `pub fn outside_groups(cgroup_mount: &Path, own_root: &Path, uid: u32, limit: usize) -> Vec<GroupSample>`
  - `pub fn group_label(dir_name: &str) -> String`
  - `pub struct HistoryWriter`: `pub fn new(dir: PathBuf) -> Self`, `pub fn append(&mut self, record: &HistoryRecord, incident: bool) -> io::Result<()>`

- [ ] **Step 1: Write failing tests**
  - `group_label`: `app-gnome-google\x2dchrome-1234.scope` → `google-chrome`; `org.gnome.Shell@wayland.service` → `org.gnome.Shell`; `docker-` plus 64 hex characters plus `.scope` → `docker ` plus the first 12; `run-rf77.scope` → `run-rf77`.
  - `outside_groups` on a fake tree lists children of `user@<uid>.service/*.slice` and `system.slice`, leaves out amber's own group, sorts by size and returns five.
  - `history_keeps_two_weeks_and_64_mib`: 20 daily files leave the newest 14. When the total passes 64 MiB the oldest goes first, never today's.
  - `history_is_private`: directory 0700, files 0600 on Unix.
  - `a_full_disk_never_stops_the_watch_thread`: `append` returns the error, and `PaneWatch::tick` logs it once and carries on.
  - `records_carry_no_command_lines`: spawn `sleep 30 --secret-looking-arg`-style child with a marker argument, record it, and assert the marker isn't in the file.
- [ ] **Step 2: Run** `cargo test -j 6 -p amber --lib memory_history::` and see them fail.
- [ ] **Step 3: Implement.** One JSON object per line in `<state>/memory-history/YYYY-MM-DD.jsonl` (UTC; compute the date from days since 1970, no new crate). Record every 30 s, and every second below 20% free. Call `sync_data` every 5 s during an incident and on the first record of one. A pane's figure is `memory.current`; leave out suspended panes. Stop when `history = false`.
- [ ] **Step 4: Run** the same command. Expected: PASS.
- [ ] **Step 5: Commit** `feat(memory): record per-pane memory history`

---

### Task 8: Decide when to pause

**Files:** Create and test `crates/amber/src/headroom.rs`

**Interfaces:**
- Produces:
  - `pub struct HostMemory { pub total_kb: u64, pub available_kb: u64 }`, `pub fn parse_meminfo(body: &str) -> Option<HostMemory>`
  - `pub struct PaneSample { pub slot: u32, pub private_kb: u64, pub paused: bool }`, where `private_kb` = `anon` + `shmem` from `memory.stat` + `memory.swap.current`. Cached file data is left out.
  - `pub enum GuardAction { None, Pause { slot: u32, grew_kb: u64, over_ms: u64 }, Resume { slot: u32 }, Outside }`
  - `pub struct HeadroomGuard`: `new(pause_below_pct: u8, clear_above_pct: u8)`, `poll_interval(&self, host: HostMemory) -> Duration`, `tick(&mut self, now_ms: u64, host: HostMemory, panes: &[PaneSample]) -> GuardAction`, `user_continued(&mut self, slot: u32, now_ms: u64)`, `will_auto_resume(&self, slot: u32) -> bool`, `forget(&mut self, slot: u32)`

Growth is judged over the last 3 s and, separately, the last 30 s, with the same 256 MiB and half-of-the-drop rules. The spec names only the 3 s window. The 30 s window is added so slower growth isn't missed.

- [ ] **Step 1: Write failing tests.** Use a helper that feeds a scripted series of `(ms, available, [pane sizes])` and collects actions, with 32 GiB total (pause line 2.56 GiB, clear line 8 GiB):
  - `nothing_happens_above_the_line_however_fast_a_pane_grows`
  - `the_growing_pane_is_paused_not_the_biggest_one` (slot 1 holds a steady 7 GiB; slot 2 grows 1 → 3 GiB; expect `Pause { slot: 2, .. }`)
  - `slow_growth_is_caught_by_the_longer_window` (40 MiB/s, paused within 10 s of crossing)
  - `cached_files_do_not_count_as_growth` (available falls, private figures flat: never `Pause`)
  - `an_outside_app_is_blamed_when_no_pane_explains_the_drop` (expect one `Outside`, not repeated within 60 s)
  - `a_steady_low_level_pauses_nobody`
  - `one_pause_every_two_seconds_while_memory_keeps_falling`
  - `continue_protects_a_pane_for_sixty_seconds` (not chosen at 59 s, chosen at 61 s)
  - `paused_panes_resume_after_ten_seconds_above_the_clear_line` (9 s is not enough, a dip restarts the clock, resumes are 2 s apart)
  - `the_fourth_automatic_resume_waits_for_the_user`
  - `a_reused_slot_starts_clean` (after `forget`)
  - `poll_interval`: 1 s at 30% free, 250 ms at 24%
  - `parse_meminfo` returns `None` when either field is missing or total is 0
- [ ] **Step 2: Run** `cargo test -j 6 -p amber --lib headroom::` and see them fail.
- [ ] **Step 3: Implement** as pure code with no clock or file access. Keep samples in a fixed-size ring per slot, so a tick allocates nothing once warm.
- [ ] **Step 4: Run** the same command. Expected: PASS.
- [ ] **Step 5: Commit** `feat(memory): add the free-memory pause policy`

---

### Task 9: Pause, and never get stuck

**Files:** Modify `memory_guard.rs`, `manager.rs`, `pty.rs`, `daemon.rs`, `lib.rs`, `main.rs`, `crates/amber-core/src/proto.rs`. Test there and in `crates/amber/tests/claude_supervise.rs`.

**Interfaces:**
- Consumes: Tasks 2, 4, 5, 7 and 8
- Produces in `proto.rs`:
  - `pub struct PauseInfo { pub since: u64, pub grew_kb: u64, pub over_ms: u64, pub current_kb: u64, pub biggest: Option<JobInfo>, pub can_freeze: bool, pub auto_resume: bool }`
  - `SessionInfo.paused: Option<PauseInfo>` (serde default, skipped when `None`)
  - `pub enum PauseAction { Continue, StopBiggestJob, Freeze }` (kebab-case)
  - `ControlMsg::ResolvePause { name: String, action: PauseAction }`
- Produces on `PtySession`: `pause_info(&self) -> Option<PauseInfo>`, `set_paused(&self, PauseInfo)`, `take_paused(&self) -> Option<PauseInfo>`, `set_pause_job(&self, JobTree)`, `pause_job(&self) -> Option<JobTree>`
- Produces on `SessionManager`: `resolve_pause(&self, name: &str, action: PauseAction) -> anyhow::Result<()>`, `thaw_all_workloads(&self)`
- Produces: CLI `amber ctl thaw-all`

**How the guard avoids blocking:** `pane-watch` builds a table once a second with one entry per running pane: slot, session handle, and already-open files for `memory.stat`, `memory.swap.current` and `cgroup.freeze`. It swaps the table in under a short lock. The `guard` thread uses only that table, `/proc/meminfo` and `HeadroomGuard`. It takes no manager lock and writes nothing to disk. Recovery events, broadcasts and finding the biggest job are handed to `pane-watch` over a channel.

**Who resumes:** whoever gets the value from `take_paused` does the thaw, so a click and an automatic resume can't both act.

- [ ] **Step 1: Write failing unit tests** with a fake cgroup and a fake meminfo file:
  - `the_guard_pauses_the_growing_pane_and_says_why`: `cgroup.freeze` is `1`, `pause_info` has the growth figures, and a `Paused` event is broadcast
  - `the_guard_works_while_the_manager_is_locked`: another thread holds the sessions lock for 2 s, and the pause still lands within 1 s
  - `typing_into_a_paused_pane_is_refused`: `admit_input` fails with `session is paused: the machine is low on memory`
  - `continue_thaws_and_tells_the_policy`
  - `stop_biggest_job_kills_only_the_job_that_was_shown`: with a stale start time for one pid, that process survives, and the pane still resumes
  - `stop_biggest_job_when_it_already_ended_just_resumes`
  - `freeze_is_refused_for_shells_and_agents_without_a_conversation`
  - `resolving_a_pane_that_is_not_paused_is_a_clear_error`: `session is not paused: <name>`
  - `closing_or_renaming_a_paused_pane_leaves_nothing_frozen`
  - `turning_emergency_pause_off_resumes_every_pane`
  - `daemon_start_and_shutdown_thaw_everything`
- [ ] **Step 2: Write failing delegated tests**, ignored like their neighbours:
  - `freezing_a_paused_agent_then_unfreezing_starts_it_running`: pause, `ResolvePause` with `Freeze`, resume. The new agent writes its marker within 5 s, and `cgroup.freeze` is `0`.
  - `a_daemon_killed_while_a_pane_is_paused_restarts_clean`: `systemctl --user kill -s KILL` on the private unit, start it again on the same root, and assert the pane produces output and nothing is frozen.
- [ ] **Step 3: Run** `cargo test -j 6 -p amber --lib -- memory_guard:: manager:: daemon::` and see them fail.
- [ ] **Step 4: Implement.**
  - `StopBiggestJob` sends `SIGKILL` to each recorded pid whose start time still matches, then thaws. The kernel delivers a fatal signal to a paused process.
  - `Freeze` calls the existing `suspend(name, SuspendOrigin::Manual)` and clears the paused state on success. The group stays paused until the supervisor's `kill_tree` empties and thaws it, so the job can't grow in between.
  - Thaw in `lib.rs` before `manager.restore()`, and first thing in the signal handler, before the final snapshot.
  - Recovery events: `memory.paused`, `memory.resumed`, `memory.outside_pressure`. `OutsidePressure` carries the largest entry from `outside_groups`.
  - `ls_status` adds `paused`.
- [ ] **Step 5: Implement `amber ctl thaw-all`** without the daemon: find the group with `systemctl --user show amber.service -p ControlGroup --value`, write `0` to every `session-*/workload/cgroup.freeze`, and print `thawed N pane(s)`. Off Linux, print `nothing to thaw on this system`. Test the path handling against a fake root.
- [ ] **Step 6: Run** Step 3's command plus both delegated tests with `-- --ignored`. Expected: PASS.
- [ ] **Step 7: Commit** `feat(memory): pause the pane that is exhausting memory`

---

### Task 10: Keep the guard alive under pressure

**Files:** Modify and test `crates/amber/src/memory_guard.rs`

**Interfaces:** Produces `fn lock_guard_memory() -> io::Result<u64>` (bytes locked; `Ok(0)` off Linux)

- [ ] **Step 1: Write failing tests:** `guard_locks_its_code_but_not_the_whole_daemon` (after the call, `VmLck` in `/proc/self/status` is above 0 and below 64 MiB), and `a_refused_lock_is_logged_and_ignored` (inject a failing lock function; the guard still starts).
- [ ] **Step 2: Run** `cargo test -j 6 -p amber --lib memory_guard::guard_locks` and see it fail.
- [ ] **Step 3: Implement.** `mlock` the readable and executable mappings of amber's own binary listed in `/proc/self/maps`, and the top 256 KiB of the guard thread's stack. Do not use `mlockall`: it would count every thread's full stack against the lock limit. Read files with `pread` into reused buffers.
- [ ] **Step 4: Add** `a_warm_guard_tick_allocates_nothing`, using a counting allocator in a test-only binary at `crates/amber/tests/guard_alloc.rs`. Allow zero allocations on ticks 11 to 100.
- [ ] **Step 5: Run** `cargo test -j 6 -p amber --lib memory_guard:: && cargo test -j 6 -p amber --test guard_alloc`. Expected: PASS.
- [ ] **Step 6: Commit** `perf(memory): keep the memory guard resident`

---

### Task 11: Desktop app

**Files:**
- Create: `app/src/renderer/memoryGuard.ts`, `MemoryGuardNotices.tsx`, `MemoryLimitDialog.tsx`, and tests beside each
- Modify: `app/src/shared/proto.ts`, `app/src/client/desktopSync.ts`, `app/src/client/commands.ts`, `app/src/preload/index.ts`, `app/src/renderer/store.ts` (`sameSessionChrome`, `PaneModel`, `deriveTab`), `main.tsx`, `SplitView.tsx`, `uiModel.ts`, `theme.css`

**Interfaces:**
- Consumes: messages from Tasks 3, 5 and 9
- Produces:
  - `proto.ts`: `JobInfo`, `PauseInfo`, `PauseAction`, `MemoryGuardEvent`, `FEATURE_MEMORY_GUARD`, and the new `SessionInfo` fields
  - `memoryGuard.ts`: `pauseText(info: PauseInfo): { title: string; detail: string; job: string | null }`, `noticeText(event: MemoryGuardEvent, kind: SessionKind): { title: string; body: string; raiseToMb: number | null } | null`, `formatGb(kb: number): string` (one decimal, none when whole)
  - Bridge: `setPaneMemoryLimit(name: string, mb: number | null): void`, `resolvePause(name: string, action: PauseAction): void`
- Copy, exactly:
  - Pause title: `Paused: the machine is almost out of memory`
  - Pause detail: `This pane grew 6.2 GB in 40 seconds and holds 7.4 GB.`
  - Pause job: `Biggest job: vitest, 5.1 GB`
  - Pause buttons: `Continue`, `Stop biggest job`, `Freeze`
  - Waiting line, only when `auto_resume`: `It resumes by itself when memory recovers.`
  - Job killed: `Amber stopped a job: vitest, about 5.1 GB.` When not certain: `Amber stopped a job, likely vitest, about 5.1 GB.` With size 0: `Amber stopped a job.`
  - Job killed body: `This pane reached its 8 GB limit. The agent is still running.` Shell panes: `The shell is still running.`
  - Buttons: `Raise limit to 16 GB`, `Dismiss`
  - Agent killed: `This pane's agent ran out of memory. Amber is reopening the same conversation.`
  - Agent parked: `This agent ran out of memory twice in 10 minutes, so Amber put it to sleep. Open the pane to try again.`
  - Outside: `The machine is low on memory, and the cause is outside Amber. Largest app: google-chrome, 6.1 GB.`

- [ ] **Step 1: Write failing tests**
  - `memoryGuard.test.ts`: each line of copy above from a matching event. `raiseToMb` is `null` when `suggested_limit_kb` is 0.
  - `proto.test.ts`: decode every new message. An unknown guard `kind` decodes to `null` and is skipped, not thrown.
  - `store.test.ts`: `sameSessionChrome` is false when `paused` or `memory_limit_kb` changes. A pane's `paused` clears when the next listing leaves it out.
  - `desktopSync.test.ts`: sends `WatchMemoryGuard` version 1. A `paused`, `resumed` or `agent-parked` event triggers an immediate `ListSessionsDetailed`, so the overlay doesn't wait for the 2 s poll.
  - `daemonCommand.test.ts`: `setPaneMemoryLimit` and `resolvePause` map to their messages.
  - `memoryGuardMounted.test.ts` (mounted like `piChatMounted.test.ts`): `Stop biggest job` is missing when there is no job. `Freeze` is missing when `can_freeze` is false. Buttons disable after one click. The overlay blocks typing, and `Escape` does nothing.
- [ ] **Step 2: Run** `cd app && npx vitest run src/renderer/memoryGuard.test.ts src/renderer/memoryGuardMounted.test.ts src/shared/proto.test.ts src/client src/renderer/store.test.ts` and see them fail.
- [ ] **Step 3: Implement.** Render the pause overlay beside `ParkedOverlay` in `SplitView.tsx`, in the same style, ranked above frozen and parked and below exited. The kill notice sits over the pane without changing its height. Send a desktop notification through the existing `desktop-notify` for `job-killed`, `agent-parked` and `paused`, once per pane per minute, honouring the notification preference and mutes.
- [ ] **Step 4: Add `Memory limit…`** to the pane menu and the sessions dialog, only when the daemon advertises `memory-guard`. The dialog shows current use, the limit, whether it is the default, a size field parsed by `shared/budget.ts`, and `Use default`. A refusal from the daemon stays in the dialog.
- [ ] **Step 5: Show `limit unavailable`** in the resource manager for a live pane whose `memory_limit_kb` is 0 while the daemon advertises `memory-guard`.
- [ ] **Step 6: Run** `cd app && npx vitest run & (cd app && npm run typecheck) & wait`, then `cd app && npm run build`. Expected: all pass.
- [ ] **Step 7: Commit** `feat(app): show paused panes, killed jobs and memory limits`

---

### Task 12: Phone and browser

**Files:** Modify `crates/amber/src/web.rs`, `crates/amber/assets/app.js`, `app/src/web/amber.ts`, and `app/src/renderer/PocketSheets.tsx`, with tests in `web.rs` and `app/src/web/amber.test.ts`

**Interfaces:** Browser messages `{"t":"resolve-pause","name","action"}` and `{"t":"set-memory-limit","name","mb"}` (`mb` null for default). Server message `{"t":"memoryGuard", ...}` with the fields of `ControlMsg::MemoryGuard`. `session_json` adds `memory_limit_kb` and `memory_limit_custom` always, and `paused` when present.

- [ ] **Step 1: Write failing tests in `web.rs`:** each message maps only for a live session. Unknown actions, negative or fractional sizes, and sizes below 512 or above 1,048,576 MiB map to nothing. Extend the test that lists every `BrowserMsg`. `agent-turn` and `watch-memory-guard` stay unreachable from a browser. The hub sends `WatchMemoryGuard` when it connects.
- [ ] **Step 2: Write failing tests in `amber.test.ts`:** the guard event reaches the renderer in the same shape as on desktop, and the bridge functions send the messages above.
- [ ] **Step 3: Run** `cargo test -j 6 -p amber --lib web::tests:: & (cd app && npx vitest run src/web/amber.test.ts) & wait` and see them fail.
- [ ] **Step 4: Implement.** Reuse Task 11's components in the hosted app and add the three actions to the phone's session sheet, at least 44 px high. In the simple `app.js` page, show `Paused: low memory` with `Continue` only.
- [ ] **Step 5: Run** the same command, then `cd app && npm run build:web` and `python3 app/test/web-banner-layout.py`. Expected: PASS.
- [ ] **Step 6: Commit** `feat(web): resolve paused panes from the phone`

---

### Task 13: The crash replay

**Files:** Create `scripts/memory-replay.py`, `scripts/test_memory_replay.py`

**Interfaces:** `python3 scripts/memory-replay.py --amber <binary> --shape 1|2 [--baseline] --output <report.json>`. Exits 0 only when every check passes.

**Set-up**
- Refuse to start when the real `MemAvailable` is below 10 GB, or when the root or socket belongs to the live daemon.
- Create `amber-replay.slice` with `MemoryMax=6G` and `MemorySwapMax=512M`. Everything below runs inside it: a private daemon (`Delegate=cpu memory`, private `HOME`), a stand-in desktop holding 200 MiB that ticks every 50 ms, and the outside load.
- Every 50 ms, write a fake meminfo file: `MemTotal` 6 GiB, and `MemAvailable` = 6 GiB minus the slice's `anon`, `shmem` and `kernel` memory. Pass it with `--meminfo`.
- Config: `pane_max_mb = 1536`. For `--baseline`, use `session_high_mb = 1536` and leave out `--meminfo`.
- The fake agent records a conversation id through `amber hook`, prints a marker, and starts 20 workers when told.
- Always remove the slice, the units and the temporary root at the end, including after a failure or Ctrl-C. The whole run has a 90 s limit.

**Shapes**
1. 20 workers that would reach 3 GiB. The pane's 1.5 GiB limit should kill workers.
2. 3 GiB held by a process outside amber, and the pane's limit raised to 4 GiB with `amber limit`. The pause line (about 490 MiB free) should be crossed before the limit.

- [ ] **Step 1: Write failing unit tests** for the scoring function `evaluate(samples: dict) -> dict[str, bool]`, one passing and one failing sample per check:

| Check | Pass |
|---|---|
| `desktop_gap_ms` | 500 or less |
| `outside_kills` | 0, counting the stand-in desktop, the outside load, the daemon and other panes |
| `agent_survived` | alive, or relaunched with the same id |
| `scrollback_kept` | the marker is still there |
| `pause_latency_ms` | under 1000 (shape 2 only) |
| `report_correct` | the event names the right pane and job |

- [ ] **Step 2: Run** `python3 -m unittest scripts/test_memory_replay.py` and see it fail.
- [ ] **Step 3: Implement** the script and make the unit tests pass.
- [ ] **Step 4: Prove the replay detects today's problem.** Build `main` in a second worktree and run both shapes with `--baseline`. Expected: exit 1, with `desktop_gap_ms` or `outside_kills` failing on at least one shape. If only `report_correct` fails, the replay isn't reproducing the crash: stop, fix the replay, and don't use it as evidence.
- [ ] **Step 5: Run both shapes on this branch**, one after the other, three times each. Expected: exit 0 all six times. Keep the reports in `.reports/memory-containment/`.
- [ ] **Step 6: Measure the real limit once.** With at least 14 GB free, run shape 1 with the slice at 10 GB and `pane_max_mb = 8192`. Record the stall and update the estimate in the spec's "Known limits". Skip it and say so if the machine is too busy.
- [ ] **Step 7: Commit** `test(memory): replay the December crash safely`

---

### Task 14: Service file, doctor, documentation and full checks

**Files:** Modify `infra/daemon/amber.service`, `app/src/main/serviceManager.ts` and its test, `crates/amber/src/main.rs` (`run_doctor`, `run_budget`), `CLAUDE.md`, `README.md`, and the status headers of the two August specs

- [ ] **Step 1: Write failing tests:** both service templates contain `MemoryMax=85%` and no `MemoryHigh`. `ctl doctor` prints `session_high_mb is no longer used; panes now have a hard limit (amber limit)` when that key is in the file, and `pane limits: 8.0 GiB default` or `pane limits: unavailable (<reason>)`. `ctl budget --systemd` raises `MemoryMax` rather than setting `MemoryHigh`.
- [ ] **Step 2: Run** the affected tests, see them fail, implement, and run again.
- [ ] **Step 3: Update documentation.** In `CLAUDE.md`, add to core rule 7 that a memory kill resumes the same conversation and isn't a crash, and add a status entry listing what was and wasn't verified. Mark the replaced rules in the two August specs with a pointer to the December one. Document `amber limit`, `amber ctl thaw-all` and the new settings in `README.md`.
- [ ] **Step 4: Run every check.** The first two groups in parallel only if at least 10 GB is free:
  - `cargo clippy -j 6 --workspace --all-targets -- -D warnings`, then `cargo test -j 6 --workspace`, twice
  - `cd app && npx vitest run`, `npm run typecheck`, `npm run build`, `npm run build:web`
  - The delegated tests: `cargo test -j 6 -p amber --test claude_supervise -- --ignored --test-threads=1`
  - `python3 -m unittest discover -s scripts -p 'test_*.py'`
  - The Windows cross-target check used by CI
- [ ] **Step 5: Check old against new** with private daemons: today's installed app against the new daemon, and the new app against today's daemon. Panes open, no reconnect loop, and the limit actions are hidden on the old daemon.
- [ ] **Step 6: Drive the real app** with the `/verify` skill on a private daemon: pause overlay, all three buttons, kill notice, raise limit, limit dialog, and the phone layout. Save screenshots with the reports.
- [ ] **Step 7: Review.** Read the whole branch diff against the spec. Get one independent review of the branch and resolve its findings.
- [ ] **Step 8: Commit** `docs(memory): document pane limits and emergency pause`

---

### Task 15: Release 1 (STOP: needs the user's approval)

Ask first, with the replay reports, the review result and this warning: **restarting the daemon ends every running job in every pane. Agents resume their conversations.** Let the user pick the time. Releases 1 and 2 should happen in the same sitting.

- [ ] **Step 1:** Merge to `main` as approved, then build with `scripts/dist.sh`, `app/scripts/dist.sh` and `npm run build:web`. Record the commit and checksums.
- [ ] **Step 2:** Back up `~/.local/bin/amber`, `~/.local/bin/amber-web-bin`, the AppImage, `~/.local/state/amber-ide/web` and `config.toml` to `~/recovery/amber-ide/memory-containment-<UTC time>/`.
- [ ] **Step 3:** Install the binaries, bundle and AppImage. Restart `amber.service` and `amber-web.service` from a detached unit with automatic rollback, as the December 20 release did, because this session may live in a pane.
- [ ] **Step 4: Verify the live system:** every pane listed before is listed after; `amber ls` works; each running pane's `workload/memory.max` is `8589934592` and `memory.swap.max` is `1073741824`; nothing is frozen; a history file is being written; `scripts/verify-web-release.sh` passes.
- [ ] **Rollback:** restore the backup and restart. To switch off only the new behaviour, set `pane_limit = false` and `emergency_pause = false` under `[memory]`. It takes effect within 5 s, without a restart.

---

### Task 16: Release 2, hand the machine over (STOP: needs the user's approval)

Each step is shown to the user and approved before it runs. Steps 4 and 5 need the user's password, so they run them. Back everything up first to `~/recovery/amber-ide/memory-handover-<UTC time>/`: `~/.local/bin/chatgpt-cgroup-guard`, `~/.config/systemd/user/{amber.service.d,app.slice.d}`, and `~/.config/systemd/user.control/{amber.service.d,app.slice.d}`.

- [ ] **Step 1: Retire the balancer.** In `chatgpt-cgroup-guard`, delete the `BALANCE=` line and the `if [ -x "$BALANCE" ]` block, and keep the reparenting. Then `systemctl --user restart chatgpt-cgroup-guard.service`. Leave the `amber-codex-mem-balance` file in place.
- [ ] **Step 2: Replace the soft limits.**

```bash
systemctl --user set-property amber.service MemoryHigh=infinity MemoryMax=26G
systemctl --user set-property app.slice MemoryHigh=infinity
```

  **Correction (2026-12-24):** this did not survive a `daemon-reload`. Drop-ins are read in file name order, so `amber.service.d/90-memory-calibration.conf` and `app.slice.d/memory-cap.conf` win over the `50-*.conf` files that `set-property` writes. Set the same values in those two files. Also remove the `user.oomd_avoid` marks the old balancer left on `session-*/workload`.

- [ ] **Step 3: Protect GNOME itself**, not just its parent. Create `~/.config/systemd/user/org.gnome.Shell@wayland.service.d/50-oomd.conf` with `[Service]` and `ManagedOOMPreference=avoid`, then run `systemctl --user daemon-reload`. It applies at the next login.
- [ ] **Step 4: Make the desktop's memory protection effective** (root). Create `50-desktop-protection.conf` in `/etc/systemd/system/user.slice.d/`, `/etc/systemd/system/user-1000.slice.d/` and `/etc/systemd/system/user@1000.service.d/`. Use `[Slice]` for the first two and `[Service]` for the third, each with `MemoryLow=2G`. Then run `systemctl daemon-reload`.
- [ ] **Step 5: Turn on kernel anti-thrashing** (root). Create `/etc/tmpfiles.d/mglru-min-ttl.conf` containing `w /sys/kernel/mm/lru_gen/min_ttl_ms - - - - 1000`, then run `systemd-tmpfiles --create mglru-min-ttl.conf`.
- [ ] **Step 6: Verify**, after waiting 15 s so a surviving balancer would show itself:

| Check | Expected |
|---|---|
| `memory.high` of `amber.service` and `app.slice` | `max` |
| `memory.max` of `amber.service` | `27917287424` |
| `getfattr -d -m user.oomd` on every `session-*/workload` | no marks |
| The same on `session-*/supervisor` | `omit` |
| `memory.low` of the three parent groups | `2147483648` |
| `/sys/kernel/mm/lru_gen/min_ttl_ms` | `1000` |
| GNOME Shell's own group, after the next login | `user.oomd_avoid` |

- [ ] **Step 7: Run both replay shapes again** on the live machine with the installed binary. Expected: exit 0.
- [ ] **Step 8: Watch for two days.** From `memory-history`, report the lowest free memory, any pauses or kills, and the largest panes and outside apps. Bring those numbers to the stage 3 plan.
- [ ] **Rollback:** restore the backed-up files, run `systemctl --user daemon-reload`, restart `chatgpt-cgroup-guard.service`, and remove the three root files and the tmpfiles entry.

`amber-idle-freeze.timer` stays on until stage 3 replaces it.

---

## Spec coverage

| Spec section | Task |
|---|---|
| Hard limit, swap cap, no soft limit, changing the limit | 1, 2, 3 |
| Who dies first | 1, 4 |
| When a job is killed; agent killed; parked after two | 5, 6, 11 |
| Emergency pause, the three actions, automatic resume, outside cause | 8, 9, 11, 12 |
| Never stuck; `thaw-all` | 2, 9 |
| Keeping the guard alive | 9, 10 |
| oomd marks | 2, 16 |
| Recorder | 7 |
| Protocol, web, config, service file, doctor | 1, 3, 5, 9, 12, 14 |
| Replay and acceptance checks | 13 |
| This machine, stage 2 rows | 16 |
| Layer 2, layer 1, history views, `amber-idle-freeze` | later plans (stages 3 to 5) |
