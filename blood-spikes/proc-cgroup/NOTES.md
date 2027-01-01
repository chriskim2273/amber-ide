# Spike (d): /proc, pidfd, cgroup v2 (Blood 0.0.29, Linux 7.0, x86-64)

Verdict: PASS. Run `./check.sh [BINARY]`. It needs python3, ps, unshare and `systemd-run --user`.
It writes cgroups only inside `blood-spike-<random>` units that it starts.

## Used
- std only, no packages. `std.sys.Fs.read/list/exists`, `std.os.open/write_all/pwrite/mkdir/rmdir`,
  `std.sys.spawn_io` (`IoChild.pid/try_wait/abort`), `std.time`, `std.os.args`.
- FFI, one symbol: `syscall` (extern service in sys.blood), only for `pidfd_open` (434) and
  `pidfd_send_signal` (424). Integers only; the fd is adopted with `std.os.from_raw`.
  Std's own libc calls (open, write, mkdir, rmdir, posix_spawn, waitpid) are not listed by us.

## Problems met and what worked
- No compiler bug found; no repro directory.
- No pidfd in std: the `syscall` wrapper above.
- `std.sys.Fs.write` writes a temporary and renames it, so it can't write cgroupfs or procfs.
  Use `std.os.open(path, O_WRONLY)` plus `write_all`. This also gives the raw errno.
- `std.sys.IoError.kind` has no own values for EBUSY or ESRCH (`Other{code}`); `std.os.Errno.code`
  has them all. The program maps it to `NoEntry/Denied/Busy/NoProcess/Other`.
- `IoChild` is linear and `errdefer x.abort()` can't be combined with a later consume. Children go in
  `Vec.new_linear` with one `defer kids.drain_with { move c => c.abort() }`.
- Extern services can't be in `main`'s `needs`; `main` wraps its body in `provide { Raw }`.

## Kernel behaviour the port must know (same in C, not a Blood matter)
- Moving a process does not move its memory charge, nor children it already forked. A process
  must join its leaf before it forks or allocates (the Rust `exec_current_into` does this).
- One OOM can take more than one victim. Seen while a process wrote a file whose page cache was
  charged to the full group: extra kills, with `__GFP_NOFAIL` allocations in the kernel log, even
  after the writer had been moved OUT of the group. Rates: writer inside the group, Blood 5 of 12
  and later 9 of 100; writer moved out, Blood 17 of 150. A static C program with a writer inside:
  8 of 60 double kills. Idle neighbours: C 0 of 100; Blood hog and neighbour under C 0 of 400.
- So check.sh ends the file-writing ticker before the OOM step and keeps idle neighbours. After
  that: 250 of 250 and 60 of 60 (musl) cgroup runs had exactly one kill. Requirement 6 therefore
  holds for idle neighbours only. The daemon must read `oom_kill` counts and report every victim,
  never assume one.
- The unit needs `OOMPolicy=continue` (amber.service has it), or systemd stops it on a kill.
- Enabling a controller: with processes in the group EBUSY, before the parent enables it ENOENT.

## What the real port should do differently
- Parse `/proc/self/mountinfo` for the cgroup2 mount (the spike assumes `/sys/fs/cgroup`).
- Keep the pidfd open from identification to signal, as here.
- Handle `cpu` being absent (the spike requires cpu and memory to be offered).
- Wait for `cgroup.events` `frozen 1` before claiming a pause; it was 10 us to 1.1 ms here.
- Reading `stat` as bytes matters: comm may hold newlines, `)` and invalid UTF-8.
- `describe` shows "-" for files this user may not read (smaps_rollup, io of others).

## Numbers measured (about 1000 processes on a busy machine, `blood build`)
- Full walk of `stat` only: mean 6 ms, worst 11 ms; under churn mean 8.5 ms.
- Walk with `status`, `cmdline`, `smaps_rollup`: mean 360 to 390 ms; under churn 480 to 570 ms.
  Almost all of it is the kernel building smaps_rollup.
- Memory of the walking process: peak RSS about 2.0 MB (VmHWM).
- Churn: 124k short processes, 5k to 9k vanished mid-walk, all skipped, no live one skipped.
- `rmdir` of a leaf holding `sleep 0.3`: EBUSY, then about 29 retries at 10 ms.
- Binary: 404 kB glibc PIE, 440 kB static musl; `--dev` 1.2 MB.
- `blood build --target x86_64-linux-musl` works (musl-gcc present); `file`:
  "ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked, stripped".
  check.sh passed 3 of 3 against it.

## Not covered
- arm64, a kernel older than 7.0, a host without the cpu controller, `memory.oom.group=1`,
  xattrs (`user.oomd_omit`), `/proc/<pid>/net` listening ports, `exe`/`cwd` links.
