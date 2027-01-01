# amber-core in Blood (Phase 2)

`compare-tests.sh` checks the names; a test under `@skip` or `@target` does not count. Byte formats are checked by
`fixtures/proto` and `fixtures/state`. `state_powerloss_tests` is the only test of the fsyncs. `../../blood-parity/run.sh`
runs both builds on generated input and on each other's directories, with forced kills.

| Module | Rust tests | Ported | Not ported | Blood-only tests |
|---|---|---|---|---|
| ring | 32 | 32 | 0 | 2 |
| text (shared helpers) | 0 | 0 | 0 | 1 |
| modes | 13 | 13 | 0 | 1 |
| git | 9 | 9 | 0 | 2 |
| proto (with tasks.rs, no tests) | 60 | 60 | 0 | 11 |
| state (with config) | 71 | 68 | 3 | 21 |

## Not ported (Windows only: tombstone removal)

- not ported: `state.durable_removal_hides_authoritative_name_before_tombstone_cleanup`
- not ported: `state.durable_removal_retries_when_tombstone_name_already_exists`
- not ported: `state.rename_commit_removes_source_metadata_through_durable_removal`

## Deferred Windows branches (crates/amber-core/src/state.rs)

625-628 and 644-669 file stamp; 863-920 atomic replace with write-through; 929-933 directory sync;
952-1030 tombstones and durable removal. Only Linux was built and run; macOS is untried.

## Known differences from Rust

All modules: error texts from serde, toml or the OS differ; Rust's own messages are kept word for word
(the `injected ... failure` texts belong to the test hook, which is now a function argument). Paths are `str`,
so a file name that is not UTF-8 cannot be passed or listed.

- ring: epoch is a mix of monotonic time and pid plus a per-process id, not a counter from one seed.
  `allocated()` can exceed a cap below about 1 KiB (size classes).
- proto: `ReportRunState.seq`, `MemoryDetail.incarnation` are `Option` (None is Rust's 0; never store Some(0)).
  `PiEvent.event` is canonical JSON text; non-JSON text would be written as `null`.
- proto, input only: floats round correctly (the one listed decode case); arrays in place of a struct are
  refused, as is `{"Unit":null}` for a nested enum; `-0` for a signed integer is accepted. `blood-parity/run.sh`
  allows these four and nothing else.
- config: float ties print the even digit (seen only from about 1e14, outside the clamped range).
  TOML nesting stops at 64 levels, not 80. A table keyed `$__toml_private_datetime` is an ordinary table.
  `render_config` alone writes a number above i64::MAX as i64::MAX; `save_config` refuses it as Rust does.
- store: a session name starting with `/` is appended to the root, not used as an absolute path.
  Removal does an `lstat` first and refuses directories. A closed-pane row with duplicate keys is skipped.
  `StateStore` and `FileCache` must be closed. The rename checkpoint hook returns `Option<str>`.
- state files, input only (files amber did not write): a lone `\ud800` escape reads as U+FFFD where Rust refuses the
  file, so a closed-pane journal with one is rewritten where Rust leaves it alone; the same for a number like
  `1e999` in a closed-pane row, which only drops that row. `{"claude":null}` for a kind, `-0` for a signed integer
  and an unknown field nested too deeply or holding invalid UTF-8 are handled differently too.
  Syscalls: `O_DIRECTORY` on directory fsync, `stat` where Rust gets `EEXIST`; write, fsync and rename order match.

## Open for the daemon

- `Decoder` has no deadline for a frame that never finishes.
- An unknown message nested about 120 levels deep costs 1.6 s per 32 MiB frame (Rust 0.06 s). Only a local client can
  send one, and it holds only its own connection.
- Traps are only contained on threads started through `amber.host`, and tested only by `host/check.sh`.
