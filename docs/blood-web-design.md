# Blood `amber web`: design of the running part (Phase 4)

Covers `web.rs` from the hub down (hub, daemon link, serve, routes, WebSocket), `web/upstream.rs` and
`web/viewer.rs`. Names and behaviour are Rust's unless this file says otherwise. The thread, trap and
descriptor rules of `blood-daemon-design.md` apply.

## Threads

Every thread starts through `amber.host.spawn`. Main alone joins: a starter sends
`Started{worker, on_trap}` on an unbounded channel that main drains every turn.

| Thread | Started by | Ends when | On trap |
|---|---|---|---|
| main (`run_web`) | host | listener fails, or a signal (default action, as Rust) | the program ends |
| daemon link: connect, subscribe, read, reconnect | main | never | restart, at most 3 times, then exit 101 |
| ticker: 1 s layout and session poll, 60 s usage | main | never | restart, at most 3 times, then stay off |
| upstream writer, one per daemon connection | daemon link | link failed or disconnected | shut its socket, invalidate that generation |
| connection, one per accepted socket (becomes the WebSocket reader) | main | request answered, or socket ends | remove the client it registered, if any |
| WebSocket writer, one per WebSocket | its connection | queue closed, or a send failed | remove the client, shut the socket |
| viewer, one per open pane | a connection | cancelled | close its daemon socket, remove its registry entry |

So a trapped thread costs one browser connection or one viewer. The two central threads come back.
Rust's accept loop and main are one thread here: it polls the listener (200 ms at most, 10 ms for a second after a thread came or went), accepts,
reaps, and checks the hub lock. A thread that can't be started costs that one connection or viewer.
The HTTP upload and other routes run on the connection thread; a trap there closes that request only.

## Locks

Order, taken only downwards: `Hub.inner` > `Link.fd`, upstream queue. `Auth.sessions` and
`Auth.fails` (web parts) are leaves, never held with each other or with the hub. `layout_cache` is a
local of the ticker, not shared. Nothing blocks under `Hub.inner`: only `try_send`, `shutdown(2)`
and queue bookkeeping; threads are started after it is released.

A trap under `Hub.inner` poisons it: main sees it within 200 ms and exits 101, so systemd restarts
the program. A poisoned upstream queue reads as a closed link; poisoned `Link.fd` is left alone.

## Descriptors

| Descriptor | Owner, closes | Others may |
|---|---|---|
| listener | main | |
| browser socket | the connection thread's `Scope`, closed by the thread when done (left to the reap it would stay open up to 200 ms) | |
| writer's dup of it (CLOEXEC) | the writer's `Scope` | |
| main's dup of it, for a trapped writer | main, after joining the writer | `shutdown` only |
| daemon control socket, read side | daemon link thread's `Scope`, closed after each read loop | |
| its write side (dup), in a `Link` | the upstream writer; main if it trapped | `shutdown` under `Link.fd` |
| viewer's daemon socket, in a `Link` | the viewer; main if it trapped | `shutdown` under `Link.fd` |

`Link` is `Mutex<i32>` (-1: none). Only the owner closes it, under the lock, after writing -1; so a
shutdown from another thread never hits a number that has been reused. The owner reads and writes
its socket without the lock.

## Queues

| Queue | Capacity | When full |
|---|---|---|
| per client to its writer (a `Mutex` list and a one-token `Channel`) | 512 frames, 8 MiB (a lone larger frame on an empty queue), 64 MiB over all clients | that client is evicted: borrows, title and task requests, viewer released once |
| pong to the writer | one slot beside the list, the latest wins | replaced |
| upstream writer | 512 frames, 4 MiB, oldest 5 s | link closed, unsent discarded, freshness withdrawn; nothing is resent |
| announcements to main | unbounded | |

A client's budget is reserved before the frame enters its list and released by the writer after
the send. Browser writes are non-blocking with a 10 s bound that restarts with every byte taken (as
Rust's `SO_SNDTIMEO`), so a slow phone gets its 2 MiB replay and one that stopped reading is dropped.
Reads of an HTTP request have 30 s each; a WebSocket read has no limit.

## The two condvars of `upstream.rs`

`ready` is a `Channel<u8>` of capacity 1. After queueing a frame or closing the queue, the sender
`try_send`s a token; full means one is already pending. The writer looks at the queue under its lock
and, finding nothing, waits on the channel (1 s at most). A token put between the look and the wait is
still there, so no wake-up is lost. The test sink's `gate` is a mutex polled every millisecond, with
the Rust limits of 5 s.

The writer body takes `write` and `shutdown` closures; the thread passes the socket, tests pass a
stalling or failing fake. The failure hook is the writer calling `invalidate_upstream` for its own
generation, with no lock held.

## WebSocket

`Link` above is `amber.web.wire.Wire`. `blood/web/ws.blood` is the server side of RFC 6455 as tungstenite 0.30 does it, without sockets:
bytes in, messages or an error out, and an encoder. Limits: frame 16 MiB, message 64 MiB. Unmasked
frames, reserved bits and opcodes, fragmented or long control frames, a continuation without a
start, a start inside a message, bad UTF-8 in text or a close reason and a one-byte close all end
the connection without a close frame from the reader. As in Rust the reader stops on the peer's
close and the writer then sends an empty close frame and shuts the socket down.

## Differences from Rust

- A pong goes through the writer queue. Rust writes it from the reader beside the writer.
- Each client's queue holds its own copy of a broadcast frame (Rust shares one). The byte budgets are
  unchanged, so memory stays within them.
- Layout polling and the usage tick share one thread.
- A trap does not unwind: main does the cleanup above, and the thread's memory is lost.
