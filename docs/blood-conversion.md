# Blood conversion log

Converting the amber terminal app from Rust to the Blood language
(anomalyco/blood). Work happens in the `convert/blood` worktree; versions
below are recorded verbatim from `blood --version`.

## Phase 0a — toolchain install and skeleton (2026-12-31)

- **Installed Blood version (verbatim):**
  `blood 0.0.29 (#60aab0c7, store vintage #0a10e4f8)`
- **Install method:** downloaded `https://blood-lang.org/install.sh`
  (29,588 bytes, 798 lines) to a temp file, inspected it, then ran it
  with `sh`. The installer downloads `blood-0.0.29-linux-x86_64.tar.gz`
  and `SHA256SUMS.txt` from the `anomalyco/blood` GitHub release, verifies
  SHA-256 fail-closed, extracts to `~/.blood/toolchains/v0.0.29`, and
  symlinks `~/.blood/bin/blood` to the default toolchain. No repository
  clone. Installer output:
  `Installed blood 0.0.29 to /home/poyto/.blood/toolchains/v0.0.29`
- **Skill/guide location:** agent skill at
  `~/.blood/toolchains/v0.0.29/share/skill/SKILL.md` (offline guide topics
  under `~/.blood/toolchains/v0.0.29/share/guide/`, e.g. `packages.md`,
  `upgrading.md`; also `blood guide`). Inner loop per the skill: edit,
  `blood test` to iterate, finish with `blood check` + `blood lint`.
- **Where the version is pinned:** `blood/package.blood` carries
  `toolchain: "0.0.29"`, written by `blood toolchain use 0.0.29` as
  documented in `blood guide packages` ("Compiler version": put
  `toolchain: "X.Y.Z"` in `workspace.blood`, or standalone
  `package.blood`).
- **Skeleton:** `blood new --name amber blood` created a standalone
  Blood package at `blood/` (`blood/package.blood`, entry `amber.main`)
  with the generated hello/test program in `blood/main.blood`
  (`greet()` returns `"hello from amber\n"`; `main()` writes it to
  stdout; one inline `test "greets"`), plus generated `AGENTS.md`,
  `.gitignore`, and `.gitattributes`. No root `.gitignore` change was
  needed: the generated `blood/.gitignore` already ignores `.blood/`
  and the `/amber` binary, and no cache/store files appeared untracked
  in the worktree.
- **Proof commands** (run in `blood/`, all exit 0; verbatim output):
  - `blood test` → `ok listed=0 picked=1 executed=1 passed=1 failed=0 skipped=0 refused=0`
  - `blood check` → `ok: check`
  - `blood lint` → `ok: 0 lint findings`
  - `blood run` → `hello from amber`
- **Disk usage** (`du -sh ~/.blood ~/.cache/blood` at proof time, after
  the commands above):
  - `249M	/home/poyto/.blood`
  - `32M	/home/poyto/.cache/blood`

## Phase 0b — golden fixtures from the Rust build (2027-01-01)

The Rust build is the oracle. Production code is unchanged.

| Fixtures | Content | Checked by |
|---|---|---|
| `blood/fixtures/proto/` | 220 encoded frames, 162 decode cases, Pi command validation | `cargo test -p amber-core --test golden_proto` |
| `blood/fixtures/state/` | 104 cases: files as written, legacy and corrupt input, rename and crash recovery, atomic-write rules | `cargo test -p amber-core --test golden_state`, then `cargo test -p amber --test golden_state` |
| `blood/fixtures/cli/` | 366 cases: help of every command, errors, no daemon, a private daemon | `blood/fixtures/cli/run.sh --compare <binary>` |
| `blood/fixtures/baseline.md` | Rust 1450 passed, 18 ignored; app 1723 passed, 1 skipped | |

- `AMBER_BLESS=1` rewrites the fixtures (amber-core first, then amber).
  `proto/README.md` and the index files describe the formats without Rust terms.
- `run.sh` needs `bwrap` and runs the binary with no network, no user bus and
  a private home, so it can't reach a live daemon.
- **Do they notice a change?** Every `default`, `skip_serializing_if` and
  `rename` in `proto.rs`, `tasks.rs` and `state.rs` was removed in turn: 163 of
  243 failed a golden. The other 80 can't change behaviour (67 are `default` on
  an `Option`, 13 are comments).
- **No fixtures for:** `last-crash-report.json`, `web-gateway.json`, the
  `browser-host-*` files, the `ui-layout.json.lock` format, `router.toml`,
  attaching with a terminal, `amber web` serving, `amber run`.

Behaviour of the Rust build that the fixtures record and a port must copy, or
change on purpose:

- `known_control_variant()` omits 11 messages (`PiHook`, `PiHookAck`,
  `SupervisorHello`, `SupervisorCommand`, `ListClosed`, `ClosedSessions`,
  `ReopenClosed`, `ForgetClosed`, `GetUsage`, `RefreshUsage`, `Usage`). A
  malformed one is skipped as if it came from a newer version. Not fixed.
- serde_json doesn't always round parsed floats correctly (`1.25e-300` is
  written back as `1.2499999999999998e-300`). Infinite or NaN percentages are
  written as `null`, which then can't be read.
- Many error texts come from serde_json, toml, clap or the OS. Compare success
  or failure there, not the wording.

Next: Phase 1 feasibility spikes
