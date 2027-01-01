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

## Phase 1 — feasibility spikes, the kill gate (2027-01-01)

Four throwaway programs in `blood-spikes/`, each with a `check.sh` and
`NOTES.md`. A separate reviewer re-ran and attacked them
(`blood-spikes/review/`). All 32 checks passed in every review run.

| Spike | Result | Own C or FFI |
|---|---|---|
| pty | works; the I/O design must change | official `pty` package (about 1,000 lines of C), `write` |
| unix socket | works; the spike's server has a bug, don't copy it | none |
| signals, snapshot, reaping | works only as a library with a C `main` | 32-line `shim.c` |
| `/proc`, pidfd, cgroup | works | `syscall`, for pidfd only |

The plan assumed that Blood had no counterpart for `portable-pty`, `nix` and
`signal-hook`. It has: the `pty` package, `std.sys.Unix`, `std.sys.Poll`,
`std.sys.Signals` and `std.os`. Static musl builds work for all four.

**The main risk: a trap ends the process.** Index out of range, overflow,
division by zero and failed asserts are traps. In a Blood executable a trap on
any thread ends the whole program (exit 101), and there is no catch. Amber needs
one bad connection not to end every session. The proven way out is to build the
daemon as a static library with a small C `main`, and to join each finished
thread inside an exported function. Compared with Rust:

| | Rust today | Blood with the C `main` |
|---|---|---|
| Panic or trap in a connection thread | contained | contained |
| Stack overflow | ends the daemon | the same |
| Panic or trap while holding a lock | poisoned; later `lock().unwrap()` panics | the same |
| Cleanup of the failed thread | unwinds: closes files, frees memory | none: files need a registry outside the thread, memory leaks (65 KiB measured with a 64 KiB buffer) |
| Message | printed | none; only a trap code |

**Design rules for the port**

1. Pty: non-blocking masters on one `std.sys.Poll` thread with a bounded input
   queue per pane. Blocking reads or writes in pool tasks starve the other
   panes: with 50 stuck writers only 25 tasks ever ran. 600 ptys on one thread
   worked.
2. Pty: EOF isn't the end of the child, and only `wait` gives the exit status.
   Vendor `pty.c`: it leaks descriptors into children, and it can't kill the
   session once the leader is gone.
3. Event loop: after every change, check whether queued work can run before
   sleeping without a timeout. The socket spike forgot this, and a request
   waited until another client spoke.
4. Wire: decode control messages into real types. `std.json.Value` needed 1 GB
   for a 32 MiB message. (The deadline for unfinished frames that stood here was
   dropped in Phase 3: each client has its own thread, as in Rust.)
5. Daemon: reap every thread through the export and log its trap code. Abort on
   a poisoned lock, so that systemd restarts the daemon. Limit recursion depth.
6. Signals: block them before the first thread starts.
7. `/proc` and cgroup: treat `ENODEV` like `ENOENT`. Only `ENOENT` and `ESRCH`
   mean that a process is gone.

**Build cost** (4 jobs, generated code): 80,000 lines take 6 s in a dev build,
under 1 s after one change, and 137 s with 1.3 GB in a release build.

**Not proven:** JSON output identical to serde_json (Phase 2 settles it), pty
resize, exit and kill in the one-thread design, arm64, macOS, Windows.

**Decision (2027-01-01):** the daemon is a Blood static library under a small C
`main`.

## Phase 2 — `amber-core` (2027-01-01)

Ring, terminal modes, git lookup, wire protocol, config and state store are in
`blood/core/`; the C `main` and the crash containment are in `blood/host/`. No
Rust code changed. The program itself still answers "not ported yet".

Of 185 Rust tests, 182 are ported under their own names and 3 are Windows only.
`blood/core/PORTED.md` lists them, the deferred Windows branches and every known
difference from Rust.

| Check | Result |
|---|---|
| `blood test --all-reaching`, `check`, `lint` in `blood/` | 226 passed, clean |
| `blood/host/check.sh` (dev, release, static musl) | all passed |
| `blood/core/compare-tests.sh` | 182 ported, 3 listed |
| `blood-parity/run.sh`, seeds 77, 777 and 4242 | all agree |

`blood-parity/run.sh` is the comparison to repeat after every change. It takes
about a minute: 19,140 ring and mode steps, 40,000 control messages, 6,518
configs, 4,059 git cases, stores that each build changes for the other, and 160
forced kills that the other build has to recover. Four faults planted on purpose
were each caught by it and by the unit tests.

**Differences on the wire** are on input only, and no known client sends any of
them: Blood rounds long decimals correctly where serde_json does not, refuses an
array in place of an object and `{"Name":null}` for a nested name without
fields, and accepts `-0` for an integer.

**Speed**, Rust and Blood, optimised builds on a busy machine, three runs:

| | Rust | Blood |
|---|---|---|
| Ring, 256-byte push at the cap | 7.7 ns | 10.2 ns |
| Ring, 64 KiB push | 1.67 µs | 1.67 µs |
| 2 MiB data frame, encode / decode | 548 / 219 µs | 74 / 147 µs |
| List of 50 sessions, encode / decode | 9.3 / 96 µs | 7.7 / 42 µs |

**What the crash containment does.** A worker thread started through
`amber.host` may trap: its name, the trap code, function and line go to stderr,
also in a release build, its registered files are closed, and the daemon goes on.
This corrects the table in Phase 1, which said that there is no message. Measured
cost per trap: nothing much if the thread held no heap memory, otherwise 1 MiB of
address space and about 72 KiB of memory. A trap while holding one of the
daemon's own locks ends the process, and systemd restarts it.

**Rules added for the next phases**

1. Start threads only through `amber.host`, and register descriptors in the
   worker's `Scope`.
2. `Vec.reserve` at least doubles. Where memory is capped, allocate with
   `Vec.with_capacity`.
3. `std.sys.Fs.stat` and `exists` don't follow symlinks, and `remove` also
   removes an empty directory. Use the helpers in `state_atomic.blood`.
4. A derived enum reader is more lenient than serde. Check new message types
   with `blood-parity`.

**Not proven:** macOS and arm64; `amber-core` in the static build, since nothing
calls it yet; power loss on a real disk (simulated only). CI runs most of
these checks since Phase 7.

## Phase 3 — the daemon (2027-01-01)

`amber daemon`, `amber run`, `amber hook` and the internal `__cgroup-exec` work
in Blood. The code is in `blood/daemon/`, the vendored pty package in
`blood/pty/`, the thread and lock design in `docs/blood-daemon-design.md`. No Rust
code changed, and nothing is installed. Every other command still answers "not
ported yet" (Phase 4).

`blood/daemon/PORTED.md` accounts for all 907 Rust tests of these modules: 720
have a Blood test of the same name, 145 run against the Blood program, and 42
are listed with a reason (22 of them Windows only). It also lists the known
differences.

| Check | Result |
|---|---|
| `blood test --all-reaching`, `check`, `lint` | 982 passed, 2 skipped, advice only |
| `session.py`, one scripted session against Rust and Blood | 0 differences, also with the static build |
| `rust-tests.sh`, Rust commands with the Blood daemon | 133 of 133 |
| `rust-tests.sh`, the Blood program alone | 107 of 133; the 26 need commands of Phase 4 |
| `limits.sh`, real memory limits, pause, parking, task manager | 15 of 15 |
| `stress.sh`, 8 clients and 12 kills, 3 seeds | no problems, on Rust as well |
| `faults.py`, eight planted faults | all noticed |
| `daemon/check.sh`, `host/check.sh`, `cgroup_check.sh`, `blood-parity/run.sh` | all passed |

The scripts are in `blood-parity/daemon/`; its README says what each one judges.

**Live**, in the same sandbox: a state folder handed from Rust to Blood, back to
Rust and to Blood again kept every session, slot, title and the history in order,
so going back to the Rust build stays possible. Both skip a session whose history
is unreadable and restore the others. The unmodified Electron app opened panes on
the Blood daemon, typed, reconnected after a daemon restart with the history shown
once, and dropped a pane that was killed from the command line.

**Review.** After these checks passed, four reviewers compared the code with Rust
and found eleven faults that no test had seen. Each was reproduced, or shown with
an injected delay or a full table, and then fixed:

- restored history could end up behind the first output of the new shell;
- a pane killed in the instant it was created could live on without a session
  (no regression test: the window can't be forced without a hook);
- closing a pane also killed programs that the user had detached;
- programs started by the daemon and by `amber run` had signals blocked;
- `hermes plugins enable` could be ended by Ctrl-C;
- a client that kept asking for the task list and leaving got unlimited threads;
- about 32,000 threads at once ended the daemon instead of one request;
- the size that a program set on its own terminal was not reported;
- panes had no `SHELL` if the daemon had none;
- `--socket name` without a folder failed, an empty folder at the socket path was
  deleted, and repeated or empty options were accepted.

A search thread that traps now gives its place back as well.

**Speed**, 50 idle shells, released Rust build and static Blood build, two runs
(`bench.py`):

| | Rust | Blood |
|---|---|---|
| Output of one pane to one client | 167–171 MB/s | 377–398 MB/s |
| CPU for 400 MB of output | 3.5 s | 1.3 s |
| Threads | 157 | 8 |
| Memory (RSS) with 50 panes / after the load | 6.3 / 8.6 MB | 4.3 / 6.8 MB |
| Echo of a key, median | 2.4 ms | 2.3 ms |
| CPU when idle, without control groups | 7.7 % | 7.5 % |
| Start with 50 panes to restore | 96–222 ms | 87–146 ms |
| Size of the program | 5.9 MB, complete | 3.5 MB, daemon only |

Memory stays level over 4,000 connections and 400 panes created and closed.

**Rules added for the next phases**

1. `build.sh` links with `--wrap=posix_spawnp`, which gives every program that
   Blood's std starts an empty signal mask. The linker of macOS has no `--wrap`:
   that build needs another way (Phase 7).
2. What a thread holds outside its own memory (a place in a queue, a permit) does
   not come back by itself when it traps. Give it back in `clean_up`
   (`daemon_start.blood`).
3. Collect the commands for a thread before the objects they are about, or a
   command can arrive before its object.

**Not proven:** macOS, Windows and arm64; the daemon under its real service file;
`scripts/memory-replay.py`. One of about sixty runs of `session.py` during the
review showed two differences whose log was not kept; 47 repeats of that seed
showed none. CI runs most of these checks since Phase 7.

After the settings fix of Rust (commit 58b2c92, its own branch) is merged,
`claude.blood` and `codex.blood` must follow it.

Next: Phase 4, the commands and `amber web`.

## Phase 4 — the commands and `amber web` (2027-01-01)

Every command of `amber`, and `amber web`, work in Blood (`blood/cli/`, `blood/web/`; design of the server's
threads in `docs/blood-web-design.md`). The router binary stays Rust. No Rust code changed, nothing is
installed. `cli/PORTED.md` and `web/PORTED.md` list the tests and known differences. No Rust test waits for a
later phase any more.

Results of the dynamic and of the static musl build:

| Check | Result |
|---|---|
| `blood test --all-reaching`, `check`, `lint` | 1303 passed, 2 skipped, advice only |
| `fixtures/cli/run.sh --compare` | no differences |
| `session.py`, `web_session.py`, `tty_session.py` against Rust | 0 differences |
| `rust-tests.sh`, the Blood program alone | 134 of 134 |
| `limits.sh`, `stress.sh`, `daemon/check.sh`, `cgroup_check.sh` | 15 of 15, no problems, passed, passed |
| `faults.py`, `web_faults.py`, planted faults | all noticed |
| `host/check.sh`, `blood-parity/run.sh` | passed |

**In a browser.** Headless Chrome with the real web bundle, in the sandbox, once per program: the desktop
page logs in, opens panes and types, also outside ASCII; an emulated phone (390×844, touch) opens a pane at
44×40; the simple page lists the sessions; the page shows that the daemon is away and comes back; history
appears once after a restart of the daemon and of the web server. Rust and Blood gave the same results.

**Review.** Four reviewers compared the code with Rust after the checks had passed. Fixed:

- a viewer thread that trapped after its browser had left kept its socket to the daemon open;
- ended viewer threads kept their stacks for up to 200 ms: a browser that opens panes in a loop now peaks at
  about 1,600 memory maps and 20 MB (23,500 and 241 MB before), and an idle browser costs no more than before;
- commands ended with 0 when their output could not be written;
- a failed start of the desktop app was reported as a success, and the app ignored Ctrl-C;
- `amber hook` and the launcher file accepted a field given twice;
- escape sequences in a command-line word reached the terminal in error messages;
- a byte order mark in `router.toml` hid the slots from Pi;
- variables that are not UTF-8 counted as unset, and several error texts and usage lines differed.

The reviewers also found a weakness in the login of `amber web` that the Rust program had as well. Both are
fixed since 2027-01-01, see "Fixes taken over from Rust".

**The comparison scripts.** On a busy machine `web_session.py` found differences that were only timing: Rust
compared with itself differed in 3 of 10 runs. Eight places now wait for what they judge, or leave out what
is timing; the README names the latter. With seven of them done, 30 runs with new seeds (10 of them Rust
against itself) gave one difference, and that was the eighth. `limits.sh` builds in a folder of its own (after `rust-tests.sh` in the same target folder it ran
0 tests and failed), `blood-parity/run.sh` copies `cli/`, `web/` and the web assets and no longer depends on
the folder it is started from, and `host/check.sh` expects the command line's answers where it expected "not
ported yet".

**Rules added for the next phases**

1. `core/` builds alone; `blood-parity/run.sh` is the check that notices when it doesn't.
2. Before a difference between the programs is taken for a fault, run Rust against itself with the same seed.

**Not proven:** a real phone, macOS, Windows, arm64, `ctl install` without `--dry-run`, and real systemd,
tailscale or curl behind the commands (stubs only).

Next: Phase 5, the decision about the router.

## Fixes taken over from Rust (2027-01-01)

Three faults were found during the port and fixed in Rust first. Blood has the same code and the same tests:

- **Settings files of the user** (`replace_user_config`, `settings_of`): a Claude or Codex settings file that can't
  be read is left alone, and a rewritten one keeps its mode and its symbolic link. `settings_session.py` compares
  29 kinds of files.
- **Login of `amber web`** (`serve_identity_ok`): `Host` must be the tailnet name as well.
- **Header names** (`header_of`): a name that is not a plain one is refused instead of trimmed, so that a proxy and
  `amber web` always read the same name.

`web_session.py` has the cases for the last two, and `web_faults.py` plants both faults again.

All checks of Phase 4 were repeated for both builds: 1312 Blood tests passed, 2 skipped; 136 of 136 Rust tests against
the Blood program; no differences in the three comparisons; all planted faults noticed. Live in the sandbox: a page on a
foreign name in real Chrome gets 401 from Blood (200 from the program before the fix), disguised header names through
the LAN proxy get no answer, and a phone with its link still logs in, lists sessions and opens a terminal.

Two corrections to the checks: `blood-parity/run.sh` now recognises the listed difference for `-0` (Rust skips such a
message, the script expected an error), and `build.sh --static` builds for any x86-64. Blood's default needs AVX2, which
the Rust program never did.

## Phase 5 — the router stays on Rust (2027-01-01)

Decision: `crates/router-core` and `crates/amber-router` are not ported now. The router sends people's provider keys
over HTTPS. Blood's own TLS is ruled out, and `tls.awslc`, the one candidate left, falls short:

| Needed | `tls.awslc` in Blood 0.0.29 |
|---|---|
| One static musl program | No archive for musl. It linked only with AWS-LC built by ourselves, from a mix of musl and glibc headers, and a fork of two Blood packages whose security updates would be ours |
| TLS 1.2 as well as 1.3 | 1.3 only. The Rust router reaches a gateway that speaks 1.2, this one can't |
| No unaudited TLS code | AWS-LC does the handshake, encryption and certificate checks. Blood's unaudited `tls` package still splits the incoming records, reads the root certificates and parses the server's certificates a second time |
| Maturity | Marked "early"; the archives were a few days old |

What did hold, tested twice independently: every wrong certificate was refused (39 cases, made-up roots), 9,600
altered handshakes caused no trap, hang or false acceptance, a stream that is cut off is told apart from one that
ended, and neither memory nor descriptors grew over thousands of connections. A thread that traps does leak its
connection. Two valid but rare certificates that the Rust router accepts were refused.

Look at it again when there is an official musl archive, TLS 1.2 or the decision to do without it, and a release that
is no longer "early". `docs/blood-router-design.md` has the router's complete behaviour and a plan: about 4,500 lines.

**What follows for Phase 7.** The router needs cargo in the build, and a few helpers of the `amber` crate (state
folder, secret files, random bytes, base64url). They move into the router's crate before `crates/amber` can go.

**Found on the way, in the Rust router:** a 429 answer with an enormous `retry-after` broke it until it was reloaded
(fixed), and a stream that starts with a byte order mark is cut without trying the next provider (not fixed). Section 9
of the design lists the smaller ones.

## Decisions for the last phases (the owner, 2027-01-01)

- **The desktop app stays TypeScript.** The conversion is done with the daemon, the commands and the web server.
- **macOS and Windows keep the Rust program**, and so does the router everywhere. Blood replaces Rust on Linux x86_64
  only, so Phase 7 deletes no Rust source: `crates/` stays, and CI builds and tests both.

## Phase 7 — packages and CI (2027-01-01)

**Packages.** On Linux, `scripts/dist.sh` builds `amber` with `blood/build.sh --static` and only `amber-router` with
cargo. It checks the tools first, deletes the previous program first, always builds for a generic CPU, and refuses a
program with AVX instructions. There is no fallback to Rust: when the Blood build fails, nothing is packaged.
`infra/daemon/install.sh` (and so `amber ctl install`) installs the same two files on Linux x86_64. macOS, Windows and
Linux on other processors are built with cargo as before.

**CI.** The job `blood (linux)` installs the pinned toolchain (`scripts/install-blood.sh`, SHA-256 checked), runs the
Blood tests and lints, builds the packaged programs, and runs the comparisons with Rust and 136 Rust integration tests
against the packaged program. "Web terminal continuity" also runs the web tests against it. Left out, and still to be run
by hand before a release: `limits.sh` and `daemon/cgroup_check.sh` (they need control groups from systemd), `faults.py`
and `web_faults.py` (15 minutes; they test the comparisons), `stress.sh` and `bench.py`.

**Checked:**

- The whole new job passed in an Ubuntu 24.04 container, 9 minutes, without a network after the downloads: 1312 Blood
  tests, 2 skipped; no differences in the comparisons; 136 of 136 Rust tests. The step that changes an AppArmor setting
  can't run in a container.
- The AppImage holds the same `amber` that `dist.sh` built: static, no AVX instructions, also with `BLOOD_CPU` set by the
  caller. A build in the worktree is identical, byte for byte, to the program all checks of the last section ran on.
- The packaged app, unpacked, in the sandbox with a stand-in for systemd: the first run installs and starts the daemon,
  a pane opens and answers; web and router can be switched on; after a daemon restart the history is there once.
- `amber ctl install` in the sandbox: installs the packaged program over an older one, and its daemon works.
- The static program runs in Debian 9, Ubuntu 16.04, Alpine 3.12 and CentOS 7 containers like the Rust one, and on
  emulated processors without AVX. A build with Blood's default ends there with an illegal instruction.
- `dist.test.sh`, `install.test.sh` and `install-blood.test.sh` fail when the rules above are broken on purpose.
- Speed, generic Blood against the static Rust release (medians): output 379 against 173 MB/s with 1.3 against 3.3 s of
  processor time; echo 2.3 against 2.4 ms; 50 panes restored in 88 against 94 ms; 8 against 157 threads; about the same
  memory in use. The address space is larger (130 against 35 MB), which matters only under `ulimit -v`.
- An AVX2 build gains nothing in these measurements, so the generic one costs nothing.

**Good to know:**

1. The first build downloads Blood's `toml` package from GitHub (pinned by `blood/package.lock`). Without a network, run
   `blood pkg fetch` before.
2. The program contains the path of `cli/ctl_shim.c` on the machine that built it, so only builds from the same folder
   are identical byte for byte.
3. On GitHub, `main` is red for other reasons (the jobs app, rust, macOS and Windows fail, and `web-workflows.py` hangs).
   The draft pull request 3 (`fix/ci-checks`) repairs part of it. It merges with this branch without a conflict.

**Not proven:** a run on GitHub itself; a real old processor or kernel (emulated only); the service under real systemd
from a package; the `.AppImage` started through its own mount (the unpacked copy was started).

Next: Phase 8, installing it on this machine. That needs the owner's approval.
