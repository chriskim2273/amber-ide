# Spike (c): signals, final snapshot, child reaping (Blood 0.0.29)

Verdict: PASS_WITH_WORKAROUND. The one real gap is trap containment (below).

Build: `blood build . --emit staticlib` + `clang shim.c build/libsignals.a -lpthread -lm -ldl`.
`./check.sh` (dev), `./check.sh --release`, `./check.sh <binary>`.

## Used
- std only for signals and processes: `std.os.EpollSys` (signalfd, read), `std.sys.ProcSys`
  (sigprocmask, signal, posix_spawn + attrs, waitpid, pipe, execve), `std.os.Libc` (poll),
  `std.sys.Process.kill`, `std.sys.Fs` (O_EXCL open, write, fsync, rename, dir fsync),
  `std.sys.Thread`, `std.sync.Shared/Mutex`, `std.hot` (thread handle as u64).
- FFI of our own: `signals_run`, `signals_reap` (Blood exports), `shim_reap` (C),
  `blood_last_trap_code` (Blood runtime, library builds only). shim.c is about 45 lines.

## Rust behaviour reproduced (crates/amber/src)
- daemon: SIGTERM and SIGINT -> final snapshot, exit 0 (lib.rs:204-227). SIGHUP, SIGQUIT:
  no handler, default death. SIGPIPE: ignored by the Rust std runtime, writes give EPIPE.
- supervisor: ignores SIGINT/SIGQUIT (supervisor.rs:1143-1152, 1284-1302), child gets them
  back (:517-524); USR1/USR2/URG set flags (:1322-1332); USR1/USR2 ignored before the shell
  exec (:1334-1343). SIGHUP: default death.

## Compiler and library problems
1. A trap on ANY thread of an executable ends the process, exit 101, joined or not
   (repro/trap-kills-exe.blood). std has no catch. Only `--emit staticlib/cdylib` contains it:
   a trapped Blood thread stays trapped, and joining it inside an `@export` called from C
   returns 0 with `blood_last_trap_code()`. Workaround proven: C `main`, Blood as staticlib,
   poll `is_finished`, reap each thread through `shim_reap`. Without the join the 8 MiB
   stack of every trapped thread stays mapped (16 GB VmSize after 2000 in an experiment).
2. Traps do not unwind like Rust panics: no `defer`, descriptors stay open (negative control:
   without the registry close, check 8 fails, the client gets no EOF). Heap owned by frames
   above the trapping one leaks: 65 KiB per connection measured for a 64 KiB Vec (a Vec in
   the trapping frame itself was freed).
3. A trap while holding a Mutex poisons it (Rust's `lock().unwrap()` does too). In the probe the
   next locker trapped, the daemon stayed up but deaf, and SIGTERM ended 101, no snapshot.
4. A trapped long-lived worker (timer, reader) dies silently. Nothing reports it until joined.
5. `std.sys.Signals` has only INT, TERM, HUP, QUIT, USR1, USR2: no URG, no CHLD. Used one own
   signalfd via std.os.EpollSys instead.
6. `std.sys` spawn helpers expose no signal mask/dispositions; used `ProcSys.spawn_attrs`.
7. Minor: `std.Vec.take` means "swap in Default", not remove (`try_remove` removes); a
   concrete layer can be `provide`d only at main/test/export.

## What the port should do differently
- Ship as staticlib + C main from day one; decide this before writing the daemon.
- Every per-connection thread: register its fds and other resources outside the thread, and
  reap through the trap boundary. Keep handler state small; keep locks around code that
  cannot trap (checked arithmetic and indexing are traps), or abort the whole daemon on a
  poisoned lock so systemd restarts it.
- Watch worker threads with `is_finished` and restart or exit.
- Block signals in the main thread before starting any thread.
- Supervisor: one thread; reap first, then drain signalfd, then classify. That makes
  "SIGURG sent before the kill" race-free by construction (Rust uses async flags).
- Deviation to decide on: this supervisor drops a SIGUSR2 that arrives with no suspend
  pending; Rust leaves it latched, so a later SIGUSR1 would park and resume at once.
- The daemon reaps per pid (not `waitpid(-1)`), so std's own spawns are not stolen.

## Measured (this machine, 2026-12-31)
- Final runs: dev 5/5, release 5/5, static musl 5/5 passed all 8 checks.
- SIGTERM to exit 0: max 15-64 ms in most runs, one run 464 ms (4 x 256 KiB files).
- SIGKILL: 150 per run, all mid-snapshot, no torn target; 56-95 `.tmp` leftovers (as Rust).
- Child exit to reaped: median 0.3-2.3 ms, max seen 22.5 ms. 240 children, no zombies.
- 201 trapped connections: threads and fds back to baseline; RSS +13 MB (leak of item 2).
- Static: `--emit staticlib --target x86_64-linux-musl` + `x86_64-linux-musl-gcc -static`:
  "ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked, with debug_info,
  not stripped". A hello executable with `blood build --target x86_64-linux-musl` was
  "statically linked, stripped".

## Not covered
Stack overflow, SIGSEGV, out of memory; pty/controlling-terminal spawn; arm64, macOS;
signals sent before the masks are set; power-loss durability; traps inside `scope`/`fork`.
The Rust binary was not run side by side (behaviour read from source).
