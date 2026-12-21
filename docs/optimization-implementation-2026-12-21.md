# Amber optimization implementation record

This record covers local branch `perf/amber-optimization`, based on `248401b`.
The branch is local only, uncommitted, and uninstalled.
No live service changed for this record.
No tool profile was enabled. No installed setting was altered.
Do not treat automatic parking as deploy-approved in this record.
The governing plans are the [optimization plan](superpowers/plans/2026-12-20-amber-optimization.md) and the [memory plan](superpowers/plans/2026-12-20-amber-memory.md).

Labels used in the item map have these meanings.
Implemented means code plus focused tests are in this branch.
Partial means code is present. One or more plan gates remain open.
Gated means the item was deliberately not built here.

## Item map

| Item | State | Basis in this branch |
|---|---|---|
| B0 | Implemented | Private bench harness (echo, paste, search, attach, restore, hooks, snapshot). Refusal/cleanup unit tests |
| B1 | Partial | Solicited capability negotiation for capabilities, memory-details only. Missing replies keep legacy behavior |
| R1 | Implemented | Decoded-byte accounting. Shared validation across workspace file, checkpoint, import paths |
| R2 | Implemented | History stamp (epoch plus written counters) binds captures to the current ring incarnation |
| R3 | Implemented | Exclusive temp creation. Scoped cleanup. Per-component persist outcomes (manager, state store) |
| R4 | Implemented | Clean marker only after a successful final capture. Snapshot health in `ctl status`, `ctl doctor` |
| R5 | Implemented | Two-outstanding dump window. Explicit reduced-export choices. Operation-scoped legacy connection |
| A1 | Implemented | Sibling lock file serializes hook installs. Typed outcomes. Malformed configs left intact |
| A2 | Implemented | Capture queue uses a 5 ms collect window, 64-session cap, 256-waiter cap, generation cutoffs |
| A3 | Implemented | Single process index per pass. Wave-scoped display env. Panicked-worker accounting |
| T1 | Implemented | Axis-locked touch handling. One gesture owner. Quiet-interval browser assertions for injected bytes |
| P1 | Implemented | Per-incarnation FIFO. 512 KiB per-pane reservation. Explicit ticket outcomes. No B1 input credit advertised |
| P2 | Implemented | First small frame after idle flushes early. 16 ms bulk window retained for bursts |
| P3 | Implemented | Search captures, scans, releases one ring at a time. Cancellation checked between rings |
| W1 | Implemented | One daemon attachment per (web viewer, session) pair, generation-bound. Bounded initialization |
| W2 | Implemented | Parsed ack cursors (desktop router, web client). Offsets commit only after consumption |
| W3 | Partial | Per-client 8 MiB, global 64 MiB queue budgets. Reconnect backoff present. Two-hour soak open |
| W4 | Implemented | Precompressed sibling assets. Encoding negotiation. Immutable caching for hashed assets |
| D1 | Implemented | Ordered replay queue. Logical frames sliced to 32 KiB. One write callback at a time |
| D2 | Partial | Copy-on-write session maps. Stale-sample drops present. Frame-time comparison open |
| D3 | Partial | Immutable-document checks (editor). Completed-block cache (Pi view). Hidden-capture refusal (browser host). Per-module profiling receipts open |
| D4 | Partial | Expanded router mock-provider tests. Flat ESLint config replaces legacy file. Vite optimizer target pinned. Diagnostics cover snapshot health, hook classification only |
| M0 | Implemented | Bench memory harness present. Accounting unit tests present |
| M0a | Implemented (fixture only) | Tool-launch probe compares wrapper-vs-direct paths on mock helpers. No production launch configuration changed |
| M1 | Implemented | Memory-details module (partial flags). `ctl memory` behind the B1 capability probe |
| M2 | Partial | Checked lean argv builder. Policy gate present (claude module). Native support is not claimed |
| M3 | Gated | No profile creation wiring, persistence, or picker UI in this branch. Standard is the only wired launch profile |
| M4 | Gated | No tool-proxy module present |
| M5 | Gated | Depends on M4. Not built |
| M6 | Partial | Resource manager carries figure kind, partial flag, sample age from memory details. No measured park savings. No trustworthy idle history yet |
| M7 | Partial | Shadow `recommend` only. Never signals. Automatic eligibility narrowed (foreground exclusion, live identity revalidation, fast refusal with outstanding input). No expansion |
| M8 | Partial | Freeze/restart semantics covered by tests. Intermediate restart run below. No heavy-launch admission limit in this branch |
| M9 | Gated | No warm-set eviction present. Lifecycle cleanup sits under D3 |
| M10 | Pending | Threshold decisions open. Fixture numbers below do not establish adoption thresholds |
| X1 | Gated | No portable-archive module present. 16 MiB decoded portable limit remains |
| X2 | Gated | No history-journal module present. Unchanged-capture skips are the only write reduction |
| V1 | Partial (local only) | Local Linux gates passed. See Verified gates. macOS, hardware, physical-device evidence remains open |
| V2 | Gated | No rollout performed or authorized in this record |

## Verified gates (local Linux)

All results below are from this isolated worktree on Linux.
They support the local-only status in the item map. They are not a release approval.

- Rust workspace ran `cargo test --workspace` with 1243 passed and 4 ignored.
  A separate manual flood benchmark also passed byte-exact with 1 reader, and with 4 readers.
  Excluded items were 2 delegated cgroup tests and live quota checks.
- Clippy ran `cargo clippy --workspace --all-targets -- -D warnings` and was clean.
- App showed 1594 tests passed. One gated real-daemon test separately passed.
- Typecheck passed. Electron build passed. Web build passed.
- Browser showed 26 Playwright 1.56 workflows passed, plus the touch suite, plus the banner suite.
- Web integration passed. Private `--bundle-only` verifier passed.
- Isolated Electron checks passed for production terminal input, dev terminal input, resource details, and sorting.
- Pi 1.4.0 extension check passed.
- `relaunch-app-linux` check passed. `git diff --check` passed.
- Lint (same new ESLint config on both trees) showed BASE source 88 findings and CANDIDATE source 86 findings. No new findings.
- Socket/input isolation showed 33 socket tests and 10 input-isolation tests. Passed on each of three runs.
- Python bench and launcher suites passed with 86 tests in total (73 benchmark tests and 13 launcher tests).
- Private 45-pane live dump proof showed the full-history dump was rejected at request 10, with 2 sockets maximum.
  Recent history was captured, serialized, reparsed, rebuilt byte-exact with 11.25 MiB total.

## Fixture measurements

Figures below come from private Linux fixtures with synthetic workloads.
They are fixture evidence, not whole-machine savings claims.

### Corrected full-history search release check

The corrected release check used 45 panes with full 2 MiB rings.
Each pane generated at least 2,129,627 bytes.
The bench used seed 42 with six samples per query per run.
Runs followed baseline, candidate, candidate, baseline order.
Baseline was commit `248401b`.

| Measure | Run 1 baseline | Run 2 candidate | Run 3 candidate | Run 4 baseline |
|---|---|---|---|---|
| Incremental peak daemon RSS (KiB) | +97,888 | +2,968 | +176 | +96,020 |
| Early-hit median (ms) | 42.466 | 4.015 | 9.494 | 42.317 |
| Absent-query median (ms) | 256.291 | 117.285 | 161.050 | 252.559 |

One earlier private disposable benchmark daemon needed manual cleanup after verified ownership.
Process ownership and exit confirmation were then fixed.
All four corrected runs exited with status 0.
Each corrected run confirmed and removed its own fixture.
No user service was touched.

Baseline hooks recorded 18 late of 180 hooks.

- Mock launch helpers (M0a fixture only) showed median anonymous PSS about 313 MiB through the package launcher and about 76 MiB direct.
  Process count fell from 18 to 6. Mock helpers only with no real-tool claim.
- Restarts showed 100 clean restarts with 8 shell panes and zero lost panes and zero extra panes and zero duplicate panes and zero errors.
  First usable pane p95 was 317.251 ms. Exit confirmed.

### Latest isolated release retest

- 100 quiet commands showed p95 16.565 ms to 2.551 ms.
- 8 paste List runs showed p95 498.675 ms to 0.186 ms.
- 30 bursts of 45-pane hooks showed p95 108.304 ms with 0 late of 1350.
- A smaller run during parallel heavy verification recorded hook-burst p95 1286 ms and quiet p95 5.12 ms.
  Do not read the retest numbers as a universal latency guarantee.

## Reproduction commands

Run bench commands only with private fixture roots, private output paths, and synthetic workloads.
The `mktemp` call below creates a fresh private evidence directory for each reproduction.

```bash
AMBER_EVIDENCE="$(mktemp -d "$PWD/.verify.XXXXXXXX")" || exit 1
chmod 700 "$AMBER_EVIDENCE"
export AMBER_BIN="$PWD/target/release/amber"

cargo build --release -p amber --bin amber
cargo test -p amber-core proto
cargo test -p amber --lib manager
cargo test -p amber --test socket --test web --test restart --test input_isolation
cargo test -p amber-router --test streaming --test failover
(cd app && npx vitest run src/shared/workspaceFile.test.ts src/renderer/dumps.test.ts src/renderer/replayQueue.test.ts src/client/router.test.ts src/web/amber.test.ts)
(cd app && npm run typecheck)
python3 -m unittest discover -s scripts -p 'test_bench_amber.py'
python3 -m unittest discover -s scripts -p 'test_bench_memory.py'
python3 -m unittest discover -s scripts -p 'test_bench_pressure.py'
python3 -m unittest discover -s scripts -p 'test_tool_launch.py'
python3 scripts/bench-amber.py --case hooks --panes 45 --repeat 30 --seed 42 --amber "$AMBER_BIN" --output "$AMBER_EVIDENCE/hooks.json"
python3 scripts/bench-amber.py --case search --panes 45 --repeat 6 --seed 42 --full-history --amber "$AMBER_BIN" --output "$AMBER_EVIDENCE/search.json"
python3 scripts/bench-amber.py --case restore --panes 8 --repeat 100 --seed 42 --amber "$AMBER_BIN" --output "$AMBER_EVIDENCE/restore.json"
```

`--amber` takes an absolute release binary path in `$AMBER_BIN`.
`--output` stays inside the fresh private evidence directory.
Omitting `--workdir` uses the default short private socket paths.

## Rollback caveats

- Nothing in this branch is installed, so pre-release rollback touches no live service.
- New wire readers must stay in place even when a feature is disabled.
  Omitting a feature from advertised capabilities is the safe disable path.
- Standard Claude argv is unchanged by the lean-builder work. No lean records exist to migrate on rollback.
- Direct-launch work changed no production tool configuration. Real tool configurations remain separate owner decisions.
- Automatic parking rules were not expanded, so existing freeze/protect behavior is the rollback baseline.
- Web binary, bundle must roll back as a pair, while referenced hashed assets remain available.
- Snapshot-health readers accept older files. Rollback must never restore stale state over live work.

## What remains open

- macOS build, test evidence.
- Hardware WebGL evidence remains open while software-rendering evidence exists.
- Physical iOS, Android touch checks.
- Real Claude CLI verification before any lean profile is offered to users.
- Real-tool direct-launch trials, with owner approval, before any configuration change. Mock evidence covers mock helpers only.
- Two-hour slow-consumer soak for web transports. Mixed memory soak for M10.
- Product decisions cover M3 wiring, M4/M5 proxy scope, M9 eviction, X1 archive format, X2 journal format.
- Open plan gates behind Partial rows cover B1 beyond capabilities/memory-details, W3 soak, D2 frame-time comparison, D3 per-module profiling.

## Release decision

This branch is not approved for install or rollout in this record. Keep it local, uncommitted, uninstalled.
A future release needs a separate decision covering commit on current main, Web continuity check, macOS evidence, hardware/physical-device checks where applicable, real-tool trials with owner approval, the V2 verifier sequence.
Nothing here authorizes restarting the live daemon, web service, or desktop app.
