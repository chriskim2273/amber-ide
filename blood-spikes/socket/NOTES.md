# Spike (b): unix-socket server (blood 0.0.29, Linux x86-64)

Verdict: PASS. All 8 requirements, std only, no packages, no `extern service` of our own.

## Run
`./check.sh` (builds `--dev`), or `BIN=<binary> ./check.sh`. Needs python3. Server:
`sockspike <dir>/<name>.sock`; `SPIKE_STALL_MS` is the per-frame write deadline (default 8000,
checks use 2000).

## What was used
- `std.sys.Unix.{listen_with_mode,connect}` (0600 published atomically, independent of umask)
- `std.sys.Net.{accept_nonblocking,recv_upto,send_from,set_nonblocking}` (MSG_NOSIGNAL built in)
- `std.sys.Poll` (epoll) + `Poller.waker` (cross-thread wake); `std.sys.Signals` (signalfd)
- `std.sys.Thread` + `std.sync.Channel`/`Sink` (bounded producer queue)
- `std.sys.Fs` (`create_dir_mode`, `lstat`, `try_lock_path`), `std.json`, `std.time.Timer`

## FFI symbols
Only `std.os.fchmod` (libc `fchmod`), to tighten an existing socket directory; needs
`ffi: Ffi {}` in package.blood. No raw pointers, no unsafe. Everything else is safe std.

## Design
One poll loop owns every descriptor; all sockets non-blocking, so no client can block it.
Per client: input buffer, output queue, absolute deadline on the head frame (partial writes do
not move it). Above 4 MiB queued the client is not read. A subscriber holding 1 MiB stops the
loop draining the channel (32 chunks), which blocks the producer thread. The write deadline
removes a stuck subscriber; until then the healthy ones wait (up to the deadline).
Lengths above 64 MiB are refused from the 4 header bytes; the buffer grows only with bytes
received.

## Problems met (none is a compiler bug; no repro/ saved)
- `Channel` closes for good when the last `Sink` is released. A second producer's send then fails
  at once and silently. Keep one long-lived `Sink` and `Sink.share` it. (Cost one debug round.)
- `std.sys.Env.arg(0)` is the first argument, not the program name.
- Linear `Fd` in a collection: `Vec.new_linear` + take out with `swap_remove`, use, `push_linear`
  (pattern from the skill's `kqueue_server.blood`). Verbose: every `?` between acquiring and
  releasing a linear value needs a `defer`. Finding a client is a linear scan.
- `str` has no `+`; multi-field variants must be matched with braces.
No std gap and no compiler crash or miscompile seen.

## What the real port should do
- Add the daemon's lone-laggard grace: drop a subscriber that stays full while others have room,
  separately from the write deadline. Here a slow but progressing reader throttles all of them.
- A pty reader can be a poll source in the same loop, or a thread feeding a Channel as here.
  Blocking work (snapshots, /proc walks) must go to threads; never run it on the loop.
- Use a map or slab from token to connection instead of the scan.
- Decode `ControlMsg` with real types and keep Rust's rule: unknown variant skipped, known
  variant with bad fields is a hard error. The spike matches names only; byte-exact serde JSON
  is NOT shown here.
- A trap or panic leaves the socket file behind; the stale-socket check covers the next start.
- Not tried: thread-per-connection, macOS, Windows named pipes, peer credentials.

## Measured (shared, loaded desktop; 5 runs each of dev, release, musl: 15/15 all PASS)
Earlier, before the last small edits: dev 7/7, release 5/5.
- write deadline 2.0 s: non-reading and trickle (8 KB / 50 ms) readers both dropped at 2.00 s
- worst reply to another client during that: 0.3 to 12.5 ms (limit 100)
- 500 MiB stream with one stuck subscriber: RSS +2 to 4 MiB; healthy one lossless
- one subscriber, 64 KiB chunks: release about 1.2-1.7 GiB/s, musl about 0.7-1.0 GiB/s,
  dev about 340-385 MiB/s
- round trip: p50 7-55 us, p99 10-240 us
- 2 MiB echo, both directions summed: 0.9-5.0 GiB/s
- 1000 connect/disconnect cycles: 8 fds and 1 thread before and after

## Static build
`blood build --target x86_64-linux-musl -o out` worked with the system `musl-gcc` present.
`file`: "ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked, stripped".
Passes check.sh 5/5. The default `blood build` is glibc dynamic PIE (needs only libc.so.6).
