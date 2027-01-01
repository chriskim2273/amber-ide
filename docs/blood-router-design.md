# The router: what it does, and how a port would look

Written for the decision of Phase 5 (`docs/blood-conversion.md`): the router stays on Rust for now. This is the
map to start from if that changes. Nothing here is ported.

Covers `crates/router-core`, `crates/amber-router` and what `amber` does with them. "Seen" means observed on the Rust
build (debug, private sandbox, fake upstreams, made-up keys); the rest is read from source. Names and behaviour are
Rust's unless section 9 says otherwise.

## 1. Command line, start, signals, exit
`amber-router serve [--port 7719] [--root DIR]`, `--help`, `--version` (`amber-router 0.0.2`). Without `--root`, the
platform state root. It binds 127.0.0.1 only; `--port 0` picks a port and logs it.

Start order: log filter; state root; token (load or create); bind; `ensure_ids` (may rewrite the config); count slots;
log "amber-router listening". Seen: port busy, token not 0600, bad TOML: exit 1, `Error: ...` on stderr. No subcommand,
port 70000: exit 2, clap text. No signal handling: TERM, INT, HUP kill it (seen, in-flight client gets EOF). SIGPIPE
ignored.

## 2. Files
`<root>/router-token`: 32 random bytes, base64url, 43 characters, no newline, mode 0600. Read trimmed. An existing file
that is not 0600 stops the start. Minted by `serve` and by `rotate-token`, never by a read. The running router keeps the
token it read at start; rotation needs a restart.

`<root>/router.toml`: `[server]` (`bind`, `max_body_bytes`, `queue_capacity`, always the defaults), one `[[provider]]`
per slot (`name`, `id`, `base_url`, `keys`, `max_inflight_per_key` 4, `drop_params` [], `connect_timeout_ms` 3000,
`first_byte_timeout_ms` 20000, `total_timeout_ms` 300000, `default_cooldown_ms` 30000, `max_cooldown_ms` 21600000),
`[[alias]]` `auto` (enabled slots in order; left out when none) and one alias per slot, disabled ones too (this is where
a disabled slot's model lives). An empty list is written `provider = []`, `alias = []`.

- Written: validate, mint missing ids (9 random bytes, base64url), TOML, 0600 temp `router.toml.<pid>.tmp`, rename. Mode
  0600 seen. No fsync.
- Read: missing or blank file is an empty list. Only `name`, `id`, `base_url`, first key, the model of the same-named
  alias and membership in `auto` are used. **Timeouts, `drop_params`, `[server]`, extra keys and `${VAR}` are ignored**
  and lost at the next save (seen: `${HOME}` stays literal). So the running router always has the default limits.
  `Config::load_str` (interpolation, validation) is used by tests only.
- `ensure_ids` at start saves once if any slot has no id.
- Validation, in list order per slot: name not blank; not `auto`; ASCII letters, digits, `-`, `_`; unique; URL starts
  with lowercase `http://` or `https://`; model not blank; key not empty (disabled too).
- Hot reload: only `PUT /admin/slots` and `POST /admin/reload`. No file watching. The file is read on every `GET
  /admin/slots`, `/admin/status` and key reveal, so a hand edit shows there before it routes.

## 3. Routes
Common: any path not listed, trailing slash, `//health`, `%61` in a fixed segment: 404, no body. Wrong method: 405 with
`allow` (`GET,HEAD`, `POST`, `GET,HEAD,PUT`), no body, before any auth. `HEAD` runs the `GET` handler and drops the
body. `OPTIONS` is 405. Query strings are ignored. No CORS.

Auth: the first `Authorization` header is visible ASCII, starts with exactly `Bearer `, rest equals the token. Else 401
`{"error":{"message":"invalid or missing bearer token"}}`.

| Route | Checks in order | Answer |
|---|---|---|
| GET /health | none | 200 `{"status":"ok"}` |
| GET /v1/models | auth | `{"object":"list","data":[{"id","object":"model","owned_by":"token-router"}]}`, names sorted |
| GET /stats | auth | `queue_available`, `aliases`, `keys[]`: `label` (`name#0`), `state` live/cooling/dead, `cooling_secs_remaining`, `in_flight`, `requests`, `errors`, `last_error` |
| POST /v1/chat/completions | body read and capped (413); auth; JSON (422); alias | section 4 |
| GET /admin/slots | auth; editable (404) | `{"slots":[{id,name,base_url,model,enabled,has_key,key_hint}],"alias":"auto"}`; hint is four bullets + last 4 characters |
| PUT /admin/slots | cap 413; Content-Type 415; JSON 400; shape 422; **then** auth; editable | replaces the list; blank key with a known id keeps the stored key; answers as GET; invalid: 400 `{"error":{"message"}}` |
| GET /admin/slots/:name/key | auth; editable | `{"name","api_key"}`; 404 ``no slot named `x` ``; name is percent-decoded, empty matches, bad UTF-8 400 text |
| POST /admin/reload | auth; editable | `{"ok":true}`; load error 400. Body ignored |
| GET /admin/status | auth | `port, uptime_secs, editable, alias, slots, queue_available, keys`; unreadable config gives empty `slots` |

Extractor errors are `text/plain; charset=utf-8` (seen): `Failed to buffer the request body: length limit exceeded`;
``Expected request with `Content-Type: application/json` `` (`application/json` or `+json`); `Failed to parse the
request body as JSON: <serde text>`; `Failed to deserialize the JSON body into the target type: <serde text>`. So an
unauthenticated PUT with a bad body learns 415/400/422, not 401 (seen). Serde details: unknown fields ignored; `id`,
`api_key`, `enabled` default; a slot may also be a JSON array in field order. All JSON the router builds has object keys
sorted by bytes.

Chat errors, `application/json`, always with `x-router-attempts` (empty when there were none):

| Case | Status, body |
|---|---|
| body not JSON (also BOM, nesting over 127, `1e400`) | 422 `invalid JSON body` / `invalid_request_error`, no attempts header |
| `model` missing, not a string, or unknown | 404 ``unknown model `x` `` / `invalid_request_error` |
| admission queue full (256) | 503 `router queue is full` / `overloaded` |
| every key dead | 502 `every credential in the chain is dead` / `router_error` |
| deadline passed before any attempt | 504 `router deadline exceeded` / `router_error` |
| chain exhausted | chosen upstream status; its body if JSON (re-serialised), else `{"error":{"message":<lossy text>,"type":"upstream_error"}}` |
| exhausted, no upstream answer | 502, message `router: all endpoints exhausted` |

## 4. Headers and bodies
Upstream request (seen, this order): `authorization: Bearer <slot key>`, `content-type: application/json`, `accept:
*/*`, `host`, `content-length`. **Nothing of the client's headers is passed on**: no user-agent, accept, organisation or
tracing header. URL: base without trailing `/`, plus `/chat/completions` (appended after a `?query` too, seen).

Body: the client's JSON parsed and written again: keys sorted, last duplicate wins, whitespace gone, `1E2` becomes
`100.0`, integers above u64 become floats, non-ASCII unescaped. `model` is replaced, `drop_params` removed. A non-object
is forwarded nowhere: it has no `model`, so 404.

Downstream, success, not streaming: upstream status; upstream `content-type` or `application/json`; `x-router-attempts`;
`content-length`; `date`. Every other upstream header is dropped (`set-cookie`, `retry-after`, **`content-encoding`**:
seen, a gzip answer reaches the client as raw gzip bytes). Streaming: 200, `content-type: text/event-stream`,
`cache-control: no-cache`, attempts, chunked. `x-router-attempts` is `label:outcome:status` joined by `,`; status `-`
without one. Outcomes: `success`, `cooldown`, `dead_key`, `fatal`, `timeout`, `transport`, `sse_error`, `empty_stream`.

## 5. Selection, failover, health
- `auto` is the enabled slots in order, one key each. A slot's own name is a one-entry chain, even disabled.
- Admission: one of 256 permits, tried once. Held until the handler returns: for a stream, until commit.
- Deadline: now + the largest `total_timeout_ms` of the chain (300 s).
- Acquire among the endpoints not yet tried on this request, in order: skip dead; skip cooling; take the first live one
  with a free permit (4 per key). None free: wake on release or every 50 ms. All cooling: **sleep until the earliest
  ends** or the deadline. So one slot under `retry-after: 3600` makes the next request hang up to 300 s and then 504
  (seen waiting). All dead: 502.
- Verdict by status: 2xx success; 400/422 fatal; 401/403 dead key; 429 cool, honouring an integer `retry-after`
  (seconds, not capped; a date is ignored); anything else, 3xx left over too, cool.
- Fatal: key not cooled, counted as success; try the next. Three fatals in a row (other results reset the run) return
  the first of them. Chain used up right after a run of fatals: also its first one.
- Stop after as many attempts as the chain is long. Report the first attempt whose status exists and is not 429; if it
  has none stored, the last stored answer; else the 502 text.
- Cooldown without `retry-after`: 30 s x 2^min(failures-1, 6), at most 6 h; success resets the count. Dead lasts until
  reload or restart. Reload resets all health, permits, queue and upstream pool (seen: new connection); requests in
  flight finish on the old state.
- `last_error`: `HTTP 429`, `timeout waiting for headers`, `sse_error`, or reqwest's error text.

## 6. Timeouts, streams, departures
| Limit | Value | Covers |
|---|---|---|
| connect | 3 s, split over the resolved addresses | TCP only; TLS handshake falls under first byte |
| first byte | 20 s, and what is left of the total | response headers; for a stream also the first frame |
| body | min(left of total, total since attempt start) | non-streaming body, success or error |
| none | | error body on the streaming path; a committed stream; reading the client's request; writing to the client |

A 2xx whose body breaks or times out fails over. Gate: parse SSE until the first event with non-blank `data`. Data that
is JSON with a top-level `error` key (also `null`) is `sse_error`; end or parse error is `empty_stream` (a 200 JSON
answer too, seen); time is `timeout`. Comments and empty events do not extend the budget. All three cool the key, count
as status 200 in the header and 502 in the report (`stream ended`, `no first token`, or the frame's data).

**The stream is re-framed, not copied** (seen): each event becomes `data: <data>\n\n`. `event:`, `id:`, `retry:` and
comments are lost; `data:x` becomes `data: x`; CR and CRLF accepted; an unterminated last event is dropped; multi-line
data comes out as `data: one\ntwo\n\n`, so the client loses the second line.

After commit: no retry, no health penalty, later error frames pass through. Upstream breaks or sends bad UTF-8: the
client gets a chunked body without its last chunk and a close (seen). Client leaves, before headers or mid-stream: the
upstream connection closes, the permit is released, nothing is recorded, no next attempt (seen). A silent committed
stream stays until one side closes. A slow client stalls the upstream read.

## 7. What the libraries do (reqwest 0.12.28, hyper-util 0.1.20, hyper 1.11.1, axum 0.7.9)
Upstream side:
- **Redirects followed, 10.** 307/308 re-post the body; 301/302/303 become GET (seen). Another host or port drops
  `authorization` but **still gets the body on 307**; `referer` is added (seen). A loop ends as `transport` (502 in
  three of three reruns; one earlier run left the client waiting, not explained).
- **Proxies from the environment:** `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lower case), `NO_PROXY`; proxy
  credentials sent; loopback is **not** excluded; upper-case `HTTP_PROXY` ignored when `REQUEST_METHOD` is set. Seen for
  HTTP; HTTPS would be CONNECT.
- Pool: one client per connect timeout; idle 90 s, no limit per host; nodelay; TCP keep-alive 15 s x3. A pooled
  connection the server closed while idle is replaced. One that dies after taking a second request is **not** retried:
  `transport`, cooldown (seen).
- HTTP/1.1 only (no `http2` feature). TLS: rustls with ring, TLS 1.2 and 1.3, **roots built in** (webpki-roots 1.0.9),
  so no system store and no `SSL_CERT_FILE`.
- No decompression, no user-agent. Chunked, content-length and close-delimited bodies work; short content-length is
  `transport`; 100 and 103 skipped; trailers dropped (all seen). No response size limit.
- URL (`url` crate): dot segments resolved, spaces percent-encoded, `127.1` is 127.0.0.1, IDNA. Bad port or empty host
  passes validation and fails per request as `transport`. **`user:pw@` adds `authorization: Basic` in addition to the
  Bearer header** (seen, two headers).
- DNS by `getaddrinfo`; happy eyeballs after 300 ms.

Server side (all seen unless marked):
- Body cap 4,000,000 bytes on extracted bodies, checked before auth. A declared 5e9 length is not refused early; the
  router waits. `POST /admin/reload` reads no body, so no cap.
- Keep-alive, pipelining answered in order, HTTP/1.0, missing `Host` and absolute-form URIs accepted.
- `100 Continue` only when a handler reads the body. Chunked requests accepted.
- 101 headers or about 400 KB of head: 431. Very long URI: 414. Garbage: 400. All with no body.
- **No header or idle timeout** (no timer set): a half head was still open after 35 s.
- HTTP/2 preface: closed without a reply; `Upgrade: h2c` ignored. No graceful shutdown.
- `date` on every answer; `connection: close` echoed.

Process: a panic ends one request and unlocks nothing it did not drop. `toml` errors quote the offending line, which can
hold a key, into stderr and admin error bodies.

## 8. Logging
JSON lines on stdout: `{"timestamp","level","fields":{"message",...},"target"}`. `RUST_LOG` filters, default `info`
(libraries included). Messages of ours: `amber-router listening` (port, slots, root), `request complete` (alias,
attempts, status; non-streaming only), `request failed` (WARN). A committed stream logs nothing.

## 9. Faults of the Rust router (the owner decides: copy, or fix in both)
1. Fixed 2027-01-01: `retry-after: 18446744073709551615` on a 429 panics under the health lock: that request, then every chat and
  `/stats`, get a closed connection until reload; the same answer poisons it again (seen).
2. A UTF-8 BOM at the start of a stream panics in `eventsource-stream`: no failover, connection closed (seen).
3. Also: multi-line SSE data corrupted, compressed answers lose their header, admin PUT answers body errors before auth,
no stream idle timeout, hand-set limits ignored.

## 10. Blood module plan
Already in Blood: `routerctl*`, `router_ops`, `router_pi` (pi registration, status, keys, enhance), so the callers do
not change. Reuse: `web_auth` secret files, `daemon/json.blood` (serde_json's output rules, depth 127),
`host.spawn`/`Scope`, atomic write, base64url, argument parser, the web accept loop as a pattern. Not reusable as is:
`web_http.blood` (32 KiB request limit, closes after one answer).

| Module (`amber.router.*`) | Content | Lines, estimate |
|---|---|---|
| config, slots, store | TOML read, fixed-shape writer like `to_string_pretty`, validation, ids | 550 |
| health, taxonomy, registry, selector | pure, with an injected clock | 500 |
| proxy | one failover loop for both paths, with their listed differences | 750 |
| sse | parser as `eventsource-stream`, gate, re-framing | 300 |
| upstream | HTTP/1.1 client over fd or `tls.io.Stream`: URL, chunked, 1xx, redirects, proxy, pool | 900 |
| server | head and body to 4 MB, chunked, keep-alive, 100-continue, 404/405/413/415/431 | 600 |
| routes, admin, live | | 550 |
| main, host glue, log | | 350 |

About 4,500 lines of source (Rust: 2,380 without tests; `core/` came out 2.4 times its Rust), 2,500 of tests, 800 of
comparison script. Redirects, proxy and pool could be left out only as stated differences.

Client choice: the package `http` client has redirects and retry as optional layers, refuses plain HTTP and private
addresses unless `ClientFetch` allows them, caps answers at 8 MiB by default, reads no proxy variables in the source
searched, and `Client.open` hides the descriptor, so a departed caller could only be noticed between chunks. Hence an
own client above. The TLS test of Phase 5 drove `tls.awslc` directly from a blocking client (connect, handshake, read,
write, time limits: 236 lines), which worked. `tls.io` and the `http` client were not tried with it.

## 11. Threads and traps
| Thread | Started by | Ends | On trap |
|---|---|---|---|
| main: listen, accept, reap | host | listener fails | program ends; systemd restarts it |
| connection, one per client: parses, routes, dials, relays | main | client or request ends | close its descriptors, release its lease |
| resolver, one per lookup (if DNS needs a time limit) | connection | lookup returns | lookup failed |

One thread does both directions: it polls the client and upstream descriptors, so EOF from the client closes the
upstream and `write` can be bounded. A limit on connection threads is needed (Rust has none).

Shared: `Live` (lock around a shared state pointer); per state a lock over health and in-flight counts, and the pool. No
condvar needed: poll 50 ms as Rust does while waiting. **A trap skips `defer`**, so leases and admission permits are not
plain counters: each connection records what it holds in a table keyed by worker, and main clears it when it reaps. A
trap under a lock poisons it: main notices and exits 101 (as `amber web`), which is better than fault 1 but drops every
stream. All arithmetic on upstream numbers must saturate: in Blood an overflow is a trap.

## 12. One binary or two
Recommended: **stay its own binary**, `amber-router`, a second package beside `blood/`.

- Keeps AWS-LC, its FFI permission and its build out of the daemon, which holds every session.
- Unit file, plist, `sibling_binary`, `amber ctl router`, `dist.sh`, AppImage and CI assertions stay as they are.
- Cost: a second C `main` and `host.blood` (`Work` is a closed set), a second `build.sh`; shared modules must be
  importable without the daemon's FFI (not checked).

Merged (`amber router serve`, or by `argv[0]`): one build and host, smaller install; but `ExecStart`, plist arguments,
`render_*`, `enable` and packaging change, installed units break until rewritten, and `amber` cannot be built without
AWS-LC.

## 13. How to compare
A script in `blood-parity` starts fake upstreams on loopback (scripted by path, as the probe here), then both programs
in the sandbox, each with its own root and made-up keys. Per case compare: status, headers without `date`, body bytes,
what each upstream received (request line, headers, body, connection number), `router.toml` after (ids normalised),
`/stats`, log lines without time, exit code and stderr. Cases: every row of sections 3 to 7, and seeded random chains
and status scripts. Because limits cannot be set in the file, timeout cases take real 20 to 30 s and the total 300 s
(run a few). Reqwest and TOML error texts are compared by class only. Run Rust against itself first. HTTPS is not
covered by this: it needs its own test with a private CA, which the Rust build (built-in roots) cannot join.

## 14. Not established
System against built-in roots; DNS in a static musl binary; any HTTPS or real provider; HTTPS proxy CONNECT; the `toml` package against `toml`
0.8 on odd input and escaping; serde error texts in Blood; macOS, Windows, systemd units; load, memory, speed.
