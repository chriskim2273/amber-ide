# `amber web` in Blood (Phase 4)

The threads, locks and descriptors of the running part are in `docs/blood-web-design.md`.
`daemon/compare-tests.sh` covers the tests (see `cli/PORTED.md`). Beside `blood test`:

- `blood-parity/daemon/web_session.py <rust> <blood> <seed>`: one scripted session against both servers; every
  answer, WebSocket frame, file, mode and log line compared.
- `blood-parity/daemon/rust-tests.sh <binary>`: the Rust tests of `web.rs` and `web_assets.rs` start
  `<binary> web`.

## Tests per module

| Module | Rust tests | Blood | Rust only | Not ported |
|---|---|---|---|---|
| layout_cas | 22 | 22 | 0 | 0 |
| layout_file | 10 | 10 | 0 | 0 |
| mosaic | 21 | 21 | 0 | 0 |
| web | 88 | 88 | 0 | 0 |
| web/upstream | 6 | 6 | 0 | 0 |
| web/viewer | 16 | 16 | 0 | 0 |
| tests/web | 34 | 0 | 32 | 2 |
| tests/web_assets | 7 | 0 | 7 | 0 |

`parses_this_machines_real_sidecar_if_present` reads a sidecar only where there is one, in both builds.

## Not ported

- not ported: `tests/web.concurrent_token_creation_returns_the_single_established_token` Windows only; no Windows build of the Blood port
- not ported: `tests/web.websocket_focus_refreshes_a_live_session` reads the last-use clock inside the daemon

## Deferred branches (Windows and other non-Linux; lines of crates/amber/src)

- layout_file.rs 95, 144
- layout_cas.rs 254 (macOS owner identity), 293 (other systems), 332, 364 (Windows)
- mosaic.rs 205, 207, 229, 234
- web.rs 1119, 1171, 1223

## Known differences from Rust

- The assets come from `host/assets.c` (`.incbin` of `crates/amber/assets`) and are copied on each read.
- A pong goes through the writer thread; Rust writes it from the reader beside the writer.
- Each browser's queue holds its own copy of a broadcast frame; the byte budgets are the same.
- The layout poll and the usage tick share one thread. Which program has the first usage figures sooner after
  start is a race in both.
- Rust's accept loop and main are one thread here (a poll of at most 200 ms, 10 ms while threads come and go).
- A trap does not unwind: the client or viewer is removed and the thread's memory is lost.
- Accepted sockets have `TCP_NODELAY` set, as Blood's std does it.
- A `Content-Length` near the largest number is refused; Rust panics that connection's thread. The log gets
  Rust's empty line and then one line of its own.

## Not checked

- A real phone, macOS and Windows. Chrome was driven by hand, not by a script in this repository.
- The end of the login throttle (60 s), the 30 s read timeout, the limit on waiting replays, memory pause
  events and IPv6.
- Trapped threads at run time: forced by hand during the review, no script repeats it.
