# Baseline test counts (Rust oracle and app)

Source: base commit `342b90a`. Every file of `crates/`, `Cargo.toml`, `Cargo.lock`, `app/src`, `app/test` and
`app/package.json` in the clean export used for Rust hashed the same as that commit. The app tests ran in the
worktree, where `git status app` was clean.

Machine: Ubuntu 24.04.5, Linux 7.0.0-44-generic. rustc 1.98.0 (88d9e12ae), cargo 1.98.0, Node 24.16.0,
npm 11.13.0, vitest 2.1.9, TypeScript 5.9.3, Electron 43.1.0, bubblewrap 0.9.0. `uv` is not installed.

## How they were run

Each command ran through the `cleanenv` wrapper (empty environment, private HOME, runtime dir and cargo
target, `CARGO_BUILD_JOBS=4`) inside

    bwrap --dev-bind / / --proc /proc --ro-bind /sys/fs/cgroup /sys/fs/cgroup \
          --unshare-pid --unshare-net --die-with-parent <command>

so that no test daemon can change the cgroup it was started in, signal an outside process or reach the
network. Loopback works. Debug builds.

| Command | Where | Result |
|---|---|---|
| `cargo test --workspace --no-fail-fast --offline` | clean export | exit 0 |
| `npm test` (`vitest run`) | `app/` | exit 0 |
| `npm run typecheck` | `app/` | exit 0, no errors |

No test failed, so nothing was rerun. This is one run of each; some Rust tests are known to be
load-sensitive (`collect_cached_*`, `suspend_refuses_while_input_queued*`, `resume_attach`, `pi_reboot`).

## App

133 test files passed and 1 was skipped (134). 1723 tests passed and 1 was skipped (1724). The skipped one is
`test/realDaemon.test.ts`, which needs `AMBER_REAL_DAEMON=1` and a running daemon.

The modules are hard links of an existing install (`cp -al`), not a fresh `npm ci`.

## Rust

The 18 ignored tests: 15 need user systemd with delegated cgroups (10 in `claude_supervise`, 5 in
`task_manager`); in the `amber` library, 1 needs a delegated service, 1 a live Codex account and 1 is a manual
benchmark.

| Test binary | passed | failed | ignored |
|---|---|---|---|
| amber (src/lib.rs) | 944 | 0 | 3 |
| amber (src/main.rs) | 32 | 0 | 0 |
| amberd (src/bin/amberd.rs) | 0 | 0 | 0 |
| activity (tests/activity.rs) | 1 | 0 | 0 |
| backlog_hol (tests/backlog_hol.rs) | 1 | 0 | 0 |
| claude_supervise (tests/claude_supervise.rs) | 15 | 0 | 10 |
| codex_supervise (tests/codex_supervise.rs) | 4 | 0 | 0 |
| ctl (tests/ctl.rs) | 12 | 0 | 0 |
| ctl_browser_host (tests/ctl_browser_host.rs) | 1 | 0 | 0 |
| ctl_web (tests/ctl_web.rs) | 3 | 0 | 0 |
| dump_backlog (tests/dump_backlog.rs) | 1 | 0 | 0 |
| duplicate_daemon (tests/duplicate_daemon.rs) | 1 | 0 | 0 |
| guard_alloc (tests/guard_alloc.rs) | 1 | 0 | 0 |
| handoff (tests/handoff.rs) | 3 | 0 | 0 |
| input_isolation (tests/input_isolation.rs) | 10 | 0 | 0 |
| kill_group (tests/kill_group.rs) | 2 | 0 | 0 |
| pi_reboot (tests/pi_reboot.rs) | 1 | 0 | 0 |
| pi_supervise (tests/pi_supervise.rs) | 2 | 0 | 0 |
| restart (tests/restart.rs) | 4 | 0 | 0 |
| resume_attach (tests/resume_attach.rs) | 7 | 0 | 0 |
| run_state (tests/run_state.rs) | 3 | 0 | 0 |
| slots (tests/slots.rs) | 2 | 0 | 0 |
| snapshot_stall (tests/snapshot_stall.rs) | 1 | 0 | 0 |
| socket (tests/socket.rs) | 34 | 0 | 0 |
| task_manager (tests/task_manager.rs) | 18 | 0 | 5 |
| usage_control (tests/usage_control.rs) | 2 | 0 | 0 |
| watch (tests/watch.rs) | 3 | 0 | 0 |
| web (tests/web.rs) | 33 | 0 | 0 |
| web_assets (tests/web_assets.rs) | 7 | 0 | 0 |
| wedged_client (tests/wedged_client.rs) | 1 | 0 | 0 |
| windows_attach (tests/windows_attach.rs) | 0 | 0 | 0 |
| windows_daemon (tests/windows_daemon.rs) | 0 | 0 | 0 |
| windows_pipe (tests/windows_pipe.rs) | 2 | 0 | 0 |
| amber_core (src/lib.rs) | 182 | 0 | 0 |
| amber_router (src/lib.rs) | 29 | 0 | 0 |
| amber_router (src/main.rs) | 0 | 0 | 0 |
| admin (tests/admin.rs) | 7 | 0 | 0 |
| failover (tests/failover.rs) | 15 | 0 | 0 |
| harness_smoke (tests/harness_smoke.rs) | 1 | 0 | 0 |
| routes (tests/routes.rs) | 7 | 0 | 0 |
| selector (tests/selector.rs) | 8 | 0 | 0 |
| streaming (tests/streaming.rs) | 16 | 0 | 0 |
| router_core (src/lib.rs) | 34 | 0 | 0 |
| doc-tests amber | 0 | 0 | 0 |
| doc-tests amber_core | 0 | 0 | 0 |
| doc-tests amber_router | 0 | 0 | 0 |
| doc-tests router_core | 0 | 0 | 0 |
| **total (47)** | **1450** | **0** | **18** |
