# The amber daemon in Blood (Phase 3)

`compare-tests.sh` checks that every Rust test of `crates/amber` is a Blood test of the same name, is run by
`blood-parity/daemon/rust-tests.sh` or `limits.sh`, or has a line below. Matching is by name, not by module, and a test under
`@skip` or `@target` does not count. Beside `blood test`:

- `blood-parity/daemon/session.py`: one scripted session against both daemons, every reply and file compared.
- `blood-parity/daemon/rust-tests.sh <binary>`: the Rust integration tests against the binary. Until Phase 4, 26 of
  the 133 fail because they use `amber create`, `kill`, `ctl`, `top` or `handoff`; with `AMBER_CLI=<Rust amber>`
  for those commands all of them pass.
- `blood-parity/daemon/limits.sh <binary> <Rust amber>`: the Rust tests with real memory limits, pause and parking.
- `check.sh <binary>`: a restore worker that traps, and creates that race.
- `cgroup_check.sh`: real control groups, in a scope of its own.

## Tests per module

'Blood' has a Blood test of that name, 'Rust only' is covered by `rust-tests.sh` or `limits.sh` alone.

| Module | Rust tests | Blood | Rust only | Not ported or check.sh |
|---|---|---|---|---|
| capture_queue | 6 | 5 | 0 | 1 |
| cgroup | 37 | 36 | 0 | 1 |
| claude | 35 | 35 | 0 | 0 |
| codex | 26 | 26 | 0 | 0 |
| codex_skill | 8 | 8 | 0 | 0 |
| codex_usage | 8 | 7 | 0 | 1 |
| daemon | 15 | 15 | 0 | 0 |
| grok | 4 | 4 | 0 | 0 |
| headroom | 22 | 22 | 0 | 0 |
| hermes | 3 | 3 | 0 | 0 |
| host_pressure | 10 | 10 | 0 | 0 |
| input_queue | 9 | 8 | 0 | 1 |
| lib | 1 | 0 | 0 | 1 |
| manager | 146 | 142 | 0 | 4 |
| memory_details | 14 | 14 | 0 | 0 |
| memory_guard | 28 | 28 | 0 | 0 |
| memory_guardian | 22 | 22 | 0 | 0 |
| memory_history | 9 | 9 | 0 | 0 |
| muse | 8 | 8 | 0 | 0 |
| opencode | 6 | 6 | 0 | 0 |
| pane_jobs | 16 | 16 | 0 | 0 |
| pane_limit | 7 | 7 | 0 | 0 |
| pause_guard | 2 | 2 | 0 | 0 |
| pi | 12 | 12 | 0 | 0 |
| pi_bridge | 3 | 3 | 0 | 0 |
| platform | 9 | 4 | 0 | 5 |
| proc_facts | 10 | 10 | 0 | 0 |
| procinfo | 35 | 35 | 0 | 0 |
| pty | 31 | 29 | 0 | 2 |
| search | 22 | 22 | 0 | 0 |
| supervisor | 47 | 47 | 0 | 0 |
| task_actions | 2 | 2 | 0 | 0 |
| task_model | 8 | 8 | 0 | 0 |
| tasks | 12 | 12 | 0 | 0 |
| tests/activity | 1 | 1 | 0 | 0 |
| tests/backlog_hol | 1 | 0 | 1 | 0 |
| tests/claude_supervise | 25 | 5 | 17 | 3 |
| tests/codex_supervise | 4 | 2 | 2 | 0 |
| tests/ctl | 12 | 0 | 10 | 2 |
| tests/ctl_browser_host | 1 | 0 | 1 | 0 |
| tests/ctl_web | 4 | 0 | 3 | 1 |
| tests/dump_backlog | 1 | 0 | 1 | 0 |
| tests/duplicate_daemon | 1 | 0 | 1 | 0 |
| tests/golden_state | 1 | 0 | 0 | 1 |
| tests/guard_alloc | 1 | 1 | 0 | 0 |
| tests/handoff | 3 | 0 | 3 | 0 |
| tests/input_isolation | 10 | 1 | 9 | 0 |
| tests/kill_group | 2 | 2 | 0 | 0 |
| tests/pi_reboot | 1 | 0 | 1 | 0 |
| tests/pi_supervise | 2 | 2 | 0 | 0 |
| tests/restart | 4 | 4 | 0 | 0 |
| tests/resume_attach | 7 | 2 | 5 | 0 |
| tests/run_state | 3 | 0 | 3 | 0 |
| tests/slots | 2 | 1 | 1 | 0 |
| tests/snapshot_stall | 1 | 1 | 0 | 0 |
| tests/socket | 34 | 10 | 24 | 0 |
| tests/task_manager | 23 | 1 | 22 | 0 |
| tests/usage_control | 2 | 2 | 0 | 0 |
| tests/watch | 3 | 1 | 2 | 0 |
| tests/web | 34 | 0 | 31 | 3 |
| tests/web_assets | 7 | 0 | 7 | 0 |
| tests/wedged_client | 1 | 0 | 1 | 0 |
| tests/windows_attach | 4 | 0 | 0 | 4 |
| tests/windows_daemon | 1 | 0 | 0 | 1 |
| tests/windows_pipe | 4 | 0 | 0 | 4 |
| tests/windows_pty | 3 | 0 | 0 | 3 |
| transport | 10 | 6 | 0 | 4 |
| usage | 47 | 47 | 0 | 0 |
| watchers | 14 | 14 | 0 | 0 |
| total | 907 | 720 | 145 | 42 |

39 Blood tests in these directories have no Rust test of their name.

## Modules of later phases

- later phase: `attach` `amber attach` (Phase 4)
- later phase: `browser_host_ctl` `amber ctl browser-host` (Phase 4)
- later phase: `browser_ops` `amber browser` (Phase 4)
- later phase: `layout_cas` the layout sidecar, written only by `amber web` (Phase 4)
- later phase: `layout_file` the layout sidecar, read only by `amber web` (Phase 4)
- later phase: `main` the CLI subcommands (Phase 4); `run`, `hook` and `__cgroup-exec` are in main.blood with their tests
- later phase: `mosaic` `amber web` (Phase 4)
- later phase: `router_ops` `amber ctl router` (Phase 4)
- later phase: `router_pi` `amber ctl router` (Phase 4)
- later phase: `routerctl` `amber ctl router` (Phase 4)
- later phase: `tailscale` `amber ctl web` (Phase 4)
- later phase: `top` `amber top` (Phase 4)
- later phase: `web` `amber web` (Phase 4)
- later phase: `web/upstream` `amber web` (Phase 4)
- later phase: `web/viewer` `amber web` (Phase 4)
- later phase: `webctl` `amber ctl web` (Phase 4)

## Checked on the built binary

- in check.sh: `manager.concurrent_creates_get_unique_slots_without_persisted_reservations` needs threads calling create at once; `check.py` does it over 8 connections
- in check.sh: `manager.restore_accounts_for_panicked_worker` needs a trapped restore worker; `check.py` uses the `.panic-restore` hook of the built binary

## Not ported

- not ported: `capture_queue.panicking_leader_does_not_wedge_queue` a Rust test panics a leader thread; here a leader that trapped runs no code and the next batch takes over after 30 s (capture_queue tests cover abandonment, not a trap)
- not ported: `cgroup.real_nested_cgroup_cleanup` needs real delegation; `cgroup_check.sh` runs the scenario in a scope of its own
- not ported: `codex_usage.live_quota_smoke` reads the real account; under `@skip` here and `#[ignore]` there
- not ported: `input_queue.idle_queues_hold_no_worker_and_worker_exits_after_drain` there are no per-pane input workers: one pty thread writes all input
- not ported: `lib.daemon_entrypoint_is_available_to_secondary_binaries` checks a Rust function signature for `amberd`
- not ported: `manager.queued_focus_rechecks_identity_after_remove_finishes_teardown` needs a hook that holds a child killer lock; there is none, kill runs on the pty thread. Not checked another way
- not ported: `manager.reap_removes_session_after_terminal_wait_error` injects a failed `child.wait()`; the Blood pty has no such state to inject
- not ported: `platform.private_descriptor_rejects_absent_and_null_dacls` Windows only; no Windows build of the Blood port
- not ported: `platform.private_descriptor_rejects_owner_mismatch_and_extra_aces` Windows only; no Windows build of the Blood port
- not ported: `platform.private_open_rejects_a_reparse_point` Windows only; no Windows build of the Blood port
- not ported: `platform.windows_replace_file_overwrites_an_existing_destination` Windows only; no Windows build of the Blood port
- not ported: `platform.windows_socket_for_root_is_the_single_named_pipe` Windows only; no Windows build of the Blood port
- not ported: `pty.bench_batching_quiet_echo_and_flood` manual benchmark, ported under `@skip`
- not ported: `pty.wait_exit_returns_a_recorded_wait_error_after_teardown` the same
- not ported: `tests/claude_supervise.delegated_daemon_inspection_failure_cleans_exact_private_unit_and_root` tests the Rust harness, not amber
- not ported: `tests/claude_supervise.lean_fake_cli_starts_no_helpers_and_preserves_exact_resume` tests.tsv cannot run it; the supervisor worker ran the Rust test against the Blood binary by hand and it passed (not repeated by the integrator)
- not ported: `tests/claude_supervise.private_root_validator_rejects_temp_directory_and_unmarked_children` tests the Rust harness, not amber
- not ported: `tests/ctl.install_script_passes_bash_syntax_check` checks a shell script of the repository, not the binary
- not ported: `tests/ctl.linux_web_upgrade_restarts_an_already_running_service` checks a shell script of the repository, not the binary
- not ported: `tests/ctl_web.managed_lifecycle_is_explicitly_unsupported_on_windows` Windows only; no Windows build of the Blood port
- not ported: `tests/golden_state.golden_app_state` calls the Rust library across the manager, memory history and the web modules (Phase 4). Gap: the manager and memory-history files are not compared with the fixtures by a Blood test
- not ported: `tests/web.concurrent_token_creation_returns_the_single_established_token` `amber web` (Phase 4)
- not ported: `tests/web.token_file_is_private_and_stable_until_regenerated` `amber web` (Phase 4)
- not ported: `tests/web.websocket_focus_refreshes_a_live_session` `amber web` (Phase 4)
- not ported: `tests/windows_attach.windows_attach_loop_returns_when_the_real_named_pipe_peer_closes` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_attach.windows_attach_loop_uses_a_real_named_pipe_for_focus_attach_resize_input_and_detach` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_attach.windows_console_restore_raii_restores_output_before_input` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_attach.windows_console_size_reads_visible_window` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_daemon.windowless_daemon_with_null_stdio_accepts_connections` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pipe.local_stream_round_trips_a_protocol_frame` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pipe.local_writer_shutdown_releases_an_already_blocked_peer` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pipe.named_pipe_accepts_two_clients_and_forces_a_live_peer_closed` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pipe.named_pipe_recovers_from_client_close_before_accept` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pty.child_wait_closes_subscriptions_without_reader_eof` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pty.pty_fixture_child_exits_immediately` Windows only; no Windows build of the Blood port
- not ported: `tests/windows_pty.supervisor_command_parks_then_resumes_agent` Windows only; no Windows build of the Blood port
- not ported: `transport.busy_connect_waits_for_accept_to_replenish_capacity` Windows only; no Windows build of the Blood port
- not ported: `transport.create_file_client_is_switched_to_nonblocking_mode` Windows only; no Windows build of the Blood port
- not ported: `transport.forced_shutdown_releases_reader_after_pipe_read_loop_entry` Windows only; no Windows build of the Blood port
- not ported: `transport.peer_close_reads_as_eof` Windows only; no Windows build of the Blood port

## Deferred branches (Windows and other non-Linux; lines of crates/amber/src)

Only Linux was built and run. macOS is untried.

- manager.rs 10, 141, 258, 621, 754, 1199, 2565, 3598, 3838, 3848, 3855
- pty.rs 1234, 1260
- pane_jobs.rs 48, 73, 311, 361
- memory_guard.rs 533; memory_guardian.rs 1173, 1244; pause_guard.rs 323
- tasks.rs 670; task_actions.rs 196, 258, 276
- daemon.rs about 1255-1290 (`SupervisorHello`); the named pipe transport; lib.rs `winlifecycle`
- supervisor.rs about 476, 1351 (with `STATUS_CONTROL_C_EXIT`), 1435; main.rs about 1830 (`HookInput` pid)

## Known differences from Rust

Process and threads:

- SIGTERM and SIGINT are blocked from the start of the process and polled, so one that arrives during restore
  is acted on after it.
- One pty thread with one poller owns every pane. `PtySession.kill` runs on it, waits up to 5 s and does not
  fail with ESRCH.
- While all subscribers of a pane are full, the pty reads on into the next batch up to one batch (256 KiB),
  as Rust's reader thread does, so that waiting output is stamped. The design said to drop read interest.
- A periodic thread that traps is started again at most 3 times.
- Restore reads scrollback and builds the spawn specs one after another; Rust does it in its worker pool.

Connections:

- Ending a connection drops its watcher entry and closes the socket even with a threaded reply pending, so a
  client that half-closes (the Pi extension's `socket.end()`) can lose that reply.
- Input refusals travel as `Outcome.Failed` with a NUL marker.
- `amber daemon` refuses an option that is not UTF-8.

Panes and state:

- A child that died of a signal reports exit code 1, and a missing cwd falls back to `$HOME` (both as
  portable-pty does, as remembered; not verified against its source).
- The memory details cache and the login `PATH` are kept per manager, not per process.
- The crash report is serialised by hand.
- A capture queue replaces a leader that has not answered for 30 s.

Guards and agents:

- pidfd and mlock calls go through `guard_shim.c`; `run` and `hook` start children with their own fork/execvp.
- Wording differs for the Hermes plugin enable error and for hook JSON errors; a top-level array is refused.
- The usage poller lists codex rollout files differently.

- `~/.codex/config.toml` is created 0600; Rust used the umask (its rewrite lands with the settings fix of Rust
  commit 58b2c92).

## Not checked

- `scripts/memory-replay.py` (the whole desktop under memory pressure), `amber ctl thaw-all` (Phase 4), and
  the daemon under its real service file.
- A connection after its reader trapped, and the poison sweep, by injection.
- The memory history file compared byte for byte with the one Rust writes.
- Zero allocation of the pause guard is shown only by `std.perf.heap_allocs`.
