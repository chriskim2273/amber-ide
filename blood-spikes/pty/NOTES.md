# Spike (a): pseudo-terminals in Blood 0.0.29

Verdict: PASS_WITH_WORKAROUND (Linux x86_64 only).

## Used
- Official `pkg pty` 0.1.0 (`allow_ffi: true`; ships `pty.c`, symbols `blood_pty_*`): spawn
  (size, cwd, env overlay and unset, setsid + TIOCSCTTY before exec), resize, write_all,
  try_wait (exact exit code or signal), signal/kill_and_close (every pgrp of the session).
- `std`: `std.tasks.PoolTasks` (fork), `std.sys.read_fd_within`, `std.os.write_raw_all`,
  `std.os.Libc.fcntl`, `std.sys.Fs`, `std.sys.SleepSys`.
- FFI symbols declared by this spike: none (`ffi: Ffi {}` is only for `std.os.Libc`).

## Gaps and workarounds (both proven by check.sh)
1. The child does not close inherited fds that lack close-on-exec: 50/50 children saw the
   driver's fd 9. portable-pty closes them. Fix: at startup set FD_CLOEXEC on every fd > 2
   (`/proc/self/fd` + fcntl). Not atomic with later foreign fds; std's own opens did not leak
   here. `close_range(2)` works on glibc but is not in the installed musl (static link fails).
2. A blocking `std.os` read keeps its PoolTasks token. With `Bytes.read_from_fd`, only 28 of
   50 readers of idle ptys had run on 20 CPUs (no error, they just queue). Fix:
   `std.sys.read_fd_within` (waits in the runtime's blocking bracket): 50/50, 52 OS threads,
   also with BLOOD_THREADS=1.

## Limits the port must design around
- PoolTasks carrier ceiling: with one blocked reader per pty, 200 and 300 ran, but at 600
  only 317 ran while children were idle (silently queued; ~254 expected on <= 16 CPUs).
  The port should not spend a pool task per pty plus per client: use one `std.sys.Poll`
  thread for all masters (not tried here).
- No blocking wait in `pkg pty`, only `try_wait`: the waiter polls (1 ms here) or needs a
  pidfd in the poller. Exit status must not depend on EOF (a grandchild may hold the slave).
- `Pty` is linear and read/write/try_wait/signal take `mut`. Reader and writers here use the
  raw fd from `wait_handle()`; resize borrows the Pty. A daemon needs `Mutex<Pty>` (not tried)
  and its own fd lifetime rule: closing while a reader holds the raw number risks fd reuse.
  portable-pty gives the reader a dup; do the same.
- `Pty.close` sends SIGHUP after 50 ms and SIGKILL after 2 s; drain to EOF and wait first.
- `Signal` is only HUP/INT/QUIT/TERM/KILL. Amber also sends USR1/USR2/URG/STOP/CONT: use
  std or libc kill. argv[0] is always the program name (no `-bash` login form).
- Session kill finds members through /proc; a child that calls setsid() escapes, as with killpg.
- Linear cleanup: every `?` after spawn needs `errdefer` or the compiler refuses the function.

## Compiler and library problems
- No compiler bug seen. No repro directory.
- The pool starvation above is silent; nothing at check time or run time points to it.

## For the real port
- Keep `pkg pty` or vendor `pty.c` and add: close fds in the child, a dup'd reader fd,
  more signals, a blocking or pollable wait.

## Measured (20-CPU Linux 7.0, glibc)
- 50 MB of random bytes: sha256 equal, 325-625 MB/s including the file write; process
  peak RSS about 2.2 MB.
- 50 ptys: fds 5 -> 55 -> 4 (own file closed), 52 OS threads. 600 ptys: peak RSS 9.9 MB.
- 20 MB each way with 4 writers and concurrent resizes: all bytes counted.
- Concurrent writers can interleave within a line; Amber's single input queue stays needed.

## Builds and runs
- check.sh: 6/6 dev builds 8/8; 5/5 runs of the `blood build --release` binary 8/8.
- Static: `blood build --release --target x86_64-linux-musl` works; `file`: "ELF 64-bit LSB
  executable, x86-64, version 1 (SYSV), statically linked, stripped" (571064 bytes).
  That binary also passed check.sh 8/8 (one run; peak RSS 620 kB).
  Default release binary is a dynamically linked PIE (506 KB).
- No `blood test` tests: check.sh is the test.
- Not checked: macOS, Windows/ConPTY, aarch64.
