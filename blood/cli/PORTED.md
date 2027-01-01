# The command line of amber in Blood (Phase 4)

`daemon/compare-tests.sh` checks that every Rust test of `crates/amber` is a Blood test of the same name, is run
against the program, or has a line in one of the three `PORTED.md` files. Beside `blood test`:

- `fixtures/cli/run.sh --compare <binary>`: help, errors, no daemon and a private daemon, byte for byte.
- `blood-parity/daemon/rust-tests.sh <binary>`: the Rust integration tests against the binary alone.
- `blood-parity/daemon/tty_session.py <rust> <blood> <seed>`: `attach`, bare `amber` and `top` in real ptys.
- `blood-parity/daemon/web_session.py`: also runs `ctl web`, `ctl router` and `ctl browser-host` against stubs.

## Tests per module

| Module | Rust tests | Blood | Rust only | Not ported |
|---|---|---|---|---|
| attach | 30 | 28 | 0 | 2 |
| browser_host_ctl | 11 | 10 | 0 | 1 |
| browser_ops | 5 | 5 | 0 | 0 |
| main | 32 | 32 | 0 | 0 |
| router_ops | 6 | 6 | 0 | 0 |
| router_pi | 9 | 9 | 0 | 0 |
| routerctl | 6 | 6 | 0 | 0 |
| tailscale | 6 | 6 | 0 | 0 |
| top | 12 | 12 | 0 | 0 |
| webctl | 7 | 7 | 0 | 0 |
| tests/ctl | 12 | 0 | 10 | 2 |
| tests/ctl_browser_host | 1 | 0 | 1 | 0 |
| tests/ctl_web | 4 | 0 | 3 | 1 |
| tests/handoff | 3 | 0 | 3 | 0 |

## Not ported

- not ported: `attach.windows_console_modes_enable_vt_and_keep_restorable_bits` Windows only; no Windows build of the Blood port
- not ported: `attach.windows_console_size_reads_visible_window` Windows only; no Windows build of the Blood port
- not ported: `browser_host_ctl.windows_enable_is_unsupported_without_mutating_the_inhibit` Windows only; no Windows build of the Blood port
- not ported: `tests/ctl.install_script_passes_bash_syntax_check` checks a shell script of the repository, not the binary
- not ported: `tests/ctl.linux_web_upgrade_restarts_an_already_running_service` checks a shell script of the repository, not the binary
- not ported: `tests/ctl_web.managed_lifecycle_is_explicitly_unsupported_on_windows` Windows only; no Windows build of the Blood port

## Deferred branches (Windows and other non-Linux; lines of crates/amber/src)

Only Linux was built and run. macOS branches are chosen at run time from the target and were never compiled
or run there; `tty_shim.c` and `ctl_shim.c` were never built on macOS.

- attach.rs 567-997 (Windows console and attach loop)
- browser_host_ctl.rs 62, 212, 221, 271, 340
- browser_ops.rs 152; router_ops.rs 59, 141, 206, 212
- main.rs 1005, 1827, 1868, 2087, 2181, 2251, 2436
- routerctl.rs 87 (`.exe`)

## Known differences from Rust

- A `--socket`, `--root` or `--meminfo` that is not UTF-8 is refused (exit 2); Rust takes any bytes.
- The program name in usage lines comes from `/proc/self/cmdline`; without `/proc` it is `amber`.
- Only common OS errors (the list in `amber.os_error_text`) are worded as Rust words them.
- A recording with a missing or mistyped field is refused without serde's line and column; TOML and JSON
  number-range or surrogate errors are worded by Blood's parsers.
- `amber hook` refuses a payload that serde would also read as an array of the fields.
- An unexpected reply of the daemon (`limit`, the capability probe, `top`) is reported without Rust's debug
  dump. A malformed control frame gives the decoder's own text.
- `attach` and `top` put the terminal back after a trap; a Rust panic restores only raw mode, in `attach`.
  On signals both behave alike: those that Rust does not take leave the terminal as it is.
- `top` ends on TERM or HUP even while the terminal takes no output; Rust waits until it drains.
- `top` and `top --json` into a closed pipe answer with an error and exit 1; Rust's `println!` would panic (read
  in the code, not run).
- `attach` reads standard input in 4096-byte pieces, without Rust's buffer in between.
- `ctl install` and `uninstall` look for `install.sh` from the running program and from the source path of
  `ctl_shim.c`, which the program therefore carries (Rust carries `CARGO_MANIFEST_DIR`).
- Refusals of bad JSON are rebuilt in `core/serde_text.blood`.
- Replies and documents on stdin are bounded at 32 MiB.

## Not checked

- `ctl install` and `uninstall` without `--dry-run`, and real systemd, tailscale, curl or journalctl: stubs only.
- Windows (not ported), macOS and arm64.
