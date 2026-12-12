# Amber UI and UX implementation · December 11, 2026

The [December 11 audit and implementation plan](superpowers/plans/2026-12-11-amber-ui-ux-audit-and-implementation-plan.md) covers Pocket and desktop on `/app`, the fixed-grid client on `/` and the shared Electron renderer. The findings below use the audit’s IDs. The performance comparison uses `95ba75b` as the baseline.

## Web release

The web build went live at 22:29 EST on December 11. The release archive matches all 600 files of commit `90aec27d9072efa5b1c553930ac48edc0ae4f0c1`. The release verifier matched the running executable and all nine bundle files on loopback and Tailnet HTTPS. The six embedded assets matched on both routes. The host could not resolve its Tailnet name locally, so the checks used the device’s Tailscale address with the original hostname and TLS certificate verification.

The session count rose from 42 to 43 before the switch. The daemon and authenticated API agreed on all 43 session identities immediately before and after the restart of `amber-web.service`. An open browser tab reconnected and received telemetry. Its first reload check still expected 42 rows and timed out. Both clients passed the repeat check against 43 sessions, with fresh snapshots, magnification available and no page errors. The session daemon and router kept their original PIDs. The rollback copies and checksums are under `~/recovery/amber-ide/amber-web-ux-20261211.E3ppqe4J/` on the release machine.

## Linux desktop release

The AppImage was installed at 01:23 EST on December 12 from the same `90aec27` source as the web release. The packaged smoke test used an isolated home, a private copy of the installed daemon and four synthetic shells. It checked terminal input and output, session tools, search, help, recovery and unsaved editor changes. Escape preserved the scratch text and explicit discard closed the editor. All 19 packaged application files matched their build outputs. The relaunch test passed in an isolated PID namespace.

The first desktop process passed the initial checks but exited after the relaunch command ended. The installed image was started again in a transient systemd user unit at 01:24 EST. The window was visible and the running application archive and both bundled executables matched the verified candidate. All 44 session identities, the active workspace and tab, and the workspace and tab counts were unchanged. The daemon, web service and router retained their process IDs and executables. No permanent startup setting changed.

| Artifact | SHA-256 |
| --- | --- |
| Installed AppImage | `7e9e61740a6f12c313d54b46986ef332617434514fc46298a8e40237116ec1ad` |
| Previous AppImage | `3846b3b7a6f8907776b1d22c03fc263de8e335e1f57425c6b4aab102840ac18f` |

The previous image, checksums and verification logs are in `~/recovery/amber-ide/desktop-ux-20261212.bkR1TaOW/` on the release machine. For an authorized rollback, check the hash of `previous.AppImage`, protect any unsaved work, stage the image beside the installed executable and replace it atomically. Use `scripts/relaunch-app-linux.sh` in the graphical session and confirm the active image and unchanged session inventory after the command exits.

## What changed

| Audit findings | Behavior and implementation |
| --- | --- |
| F01, F16 · Host capabilities | Web hides the native budget editor and file operations and retains Resources. A restored editor position has a desktop explanation. The toolbar, shortcuts, menu, Help and command list use the host capability. `PanelBoundary` contains failures in optional panels so the workspace can stay mounted. |
| F02, F05, F15 · Connection and access | The browser checks access and host defaults before opening a workspace. It distinguishes sign-in, throttling and a host outage, supports bounded retries of bootstrap reads and offers manual Retry. Control and pane links track their own availability. Offline commands and terminal input are discarded. A known upstream outage preserves the last session list and disables writes. On reconnect the Rust web host republishes the first list even if all sessions are unchanged. |
| F03, F04 · Target and focus | `modalScope.ts` makes background controls inert, contains Tab and Shift-Tab, handles dismissal and restores focus. Sheets look up current metadata. Kill defaults to Cancel, validates session identity again before sending and guards repeat submission. Bulk close keeps the desktop checkpoint requirement. Late clipboard operations check the target generation. Neither sibling mounts nor asynchronous port delivery can take the picker’s selected terminal. |
| F06, F11 · Reach and rotation | Pocket has one scrolling list in short landscape, viewport-aware sheets, persistent touch navigation on phone rotation and an explicit Desktop option. Alerts stay out of terminal layout. The key dock reserves room for the last line, then moves with the visual viewport when the keyboard appears. |
| F07–F09 · Finding work | Sessions supports exact `#slot` queries, multiple text terms, branch suffixes, workspace and tab names, attention filtering, result counts and Clear filters. Opening and returning preserves the search and row position. Session identity includes a slot, project, kind and state where available. Searching reads metadata without opening terminals. |
| F10, F18 · Create and recover | Choose an absolute host path and a destination tab. Creation and reopen wait for a matching generated session name. If the result is uncertain, look in Sessions before retrying. Closed panes distinguishes a new shell, a new conversation and a resumable agent. Forget asks for confirmation. A history entry cannot restore a killed process or its scrollback. Desktop browser recovery is labeled separately. |
| F12–F14 · Operating a terminal | The Pocket key bar exposes paging and arrows. Sticky Ctrl handles letters, soft input, arrows, paging, Space and independent hardware modifiers. Composition and focus changes clear the latch. Focus offers Find, bounded text review, Paste, text size and return to latest output. Pi can return to the existing terminal. Mosaic follows the reported host grid locally. A current-tab list, Move to, split choices and keyboard divider controls give alternatives to tiny tiles and dragging. |
| F17, F19 · Desktop and accessibility | The toolbar collapses secondary tools. Tabs have a single navigation stop, arrow and Home/End movement, explicit activation and separate action buttons. The picker keeps its selected option visible and separates Rename. Sessions exposes filtered selection and consequences. Unknown memory measurements stay unknown. Ctrl+Shift+F6 transfers keyboard focus, terminals have individual names and the selected terminal can use xterm screen reader mode. |
| F20 · Two web clients | README, Help and desktop Remote access explain both URLs. The embedded client retains its fixed grid, adds session filtering and clearer access and status messages, and guards late paste. Both clients preserve two-finger scrolling and Page Up/Down without opening a closed keyboard. |
| F21, F22 · Cost and recovery | The web build retains ES2022 and removes a duplicate build target. The optional-panel fallback, empty states, usage sample age, connection notices and host-specific recovery paths give users a way back. Output continues through xterm. An explicit text review reads a bounded excerpt on demand. |

## Verification

The local tests used synthetic terminal data or private daemons, isolated homes, sockets and stores. The work added `app/test/web-workflows.py` to the Web terminal continuity job. The job’s test commands ran locally. Hosted CI and release verification remain separate.

| Check | Result |
| --- | --- |
| `cargo test --workspace` | 1,025 passed, 3 ignored by the suite. Two require delegated cgroups and one is a live account quota check. |
| `cargo test -p amber --lib web::tests::` and `cargo test -p amber --test web` | 66 unit and 29 integration tests passed. These are also included in the workspace count. |
| `cargo clippy --workspace --all-targets -- -D warnings` | Passed. |
| From `app`, `npm run typecheck`, `npm run build` and `npm run build:web` | Passed. Vite still warns about large chunks. |
| `npm test -- --minWorkers=1 --maxWorkers=3` | 1,382 passed. The single normally skipped real-daemon test also passed separately against a private daemon. |
| `python3 app/test/web-workflows.py -v` | 25 passed. Includes real touch swipes to the final row at 568 × 320, 740 × 360 and 820 × 520, opening it and returning, the 18th picker row receiving the first keystroke, stale target removal and replacement, access retry, offline writes, composition, eight-tile navigation and create/reopen confirmation. |
| `python3 app/test/web-touch-scroll.py` and `python3 app/test/web-banner-layout.py` | Both passed on the built client. The gesture suite covers both URLs, including full-screen application scrolling, closed-keyboard paging and pinch suppression over the terminal. It also checks that pinch magnifies the session lists and the Pocket sheet. |
| Linux native app | Built Electron under Xvfb with an isolated daemon. Opened the palette, Help, Memory, Closed panes, search, recovery and Sessions. Editing a scratch buffer, pressing Escape and choosing Discard preserved the draft until explicit discard. The Linux relaunch harness passed in an isolated PID namespace. |
| Private web service | A real shell returned typed output. At 390 × 844, Focus borrowed a 44 × 40 grid for one of four 80 × 24 sessions. Back restored 80 × 24. Mosaic left all four unchanged. Creation produced a fifth session. An authenticated tab and a second tab joining mid-outage retained four sessions and blocked writes. Both recovered on an unchanged full snapshot and then received the fifth session. |
| Additional browser engines | Linux Playwright WebKit 26.5 and Firefox 153.0 passed Pocket search, Focus, sheet dismissal, return with the query intact and keyboard navigation through the desktop picker. Both engines also focused pane 18 and accepted the first test character. |
| Accessibility | axe-core 4.14.1 reported zero violations on eight sampled Chromium states after the viewport fix. These covered Sessions, Focus, its actions, New, two desktop widths, the picker and the embedded client. Inconclusive symbol-button and terminal check-mark results received a separate accessible-name and color review. Sampled key and size controls had contrast ratios of 13.8 or higher, and sample terminal check marks measured 10.1. Automated results do not establish conformance. |
| Lint | The default ESLint 9 invocation cannot find a flat config on this baseline. With `ESLINT_USE_FLAT_CONFIG=false npm run lint`, 83 errors remain against 87 on the baseline. Comparing file, rule, message and count found no new violations. |

Three socket tests timed out on the first full Rust run under load. All 31 socket tests passed in isolation and the whole workspace passed on rerun. No timeouts or assertions were relaxed.

## Approved follow-up

- **Browser zoom.** Both browser entry points allow magnification on the surrounding interface. The terminal keeps its two-finger scrolling, with wheel and gesture handling scoped to the terminal surface. Magnification no longer looks like the software keyboard to the viewport adjustment code.
- **Upstream state.** The Rust web host includes `upstreamFresh` on HTTP and WebSocket session lists. When the daemon link drops, the server sends `{"t":"upstream","fresh":false}` and keeps the last list visible. Only a complete snapshot from the current link restores freshness. Incremental changes and layout updates cannot establish it. An identical first snapshot still reaches the clients. Both web clients block stale input, and the web host gates forwarding during recovery. No writes are queued for replay. The daemon protocol is unchanged.
- **Cold startup.** The web entry point loads its adapter directly, removing a serial module fetch. After successful access and home validation, the first layout request overlaps renderer loading and the control connection. Later layout reads remain current. The renderer reuses unfiltered rows and delays command construction until the palette opens. Tests check one initial layout read, no layout request for failed access, unchanged-list recovery and the first keystroke after selection.

See the [local deployment and rollback plan](local-ux-deployment-2026-12-11.md) for release sequencing, verification and storage requirements.

### Cold start with 40 sessions

The original browser measurement showed a 28.6 ms median regression. Two new comparisons tested the final build alongside the pre-optimization UX build and `main` at `95ba75b`. Each run rotated build order and used 30 fresh browser contexts per build. The first visible row was timed inside the page from navigation to the first animation frame with a visible session button. All 40 rows had to be present. This used the same short synthetic replay, local server, reduced motion, 390 × 844 viewport and headless Chromium configuration described below.

Each cell shows the median in milliseconds with the 95th percentile in parentheses. Compare columns within each row. Host load and test activity varied across runs.

| Measurement | Main | Previous UX build | Final build |
| --- | ---: | ---: | ---: |
| Cold list, independent repeat | 100.3 (186.3) | 105.5 (223.0) | **83.6 (145.1)** |
| Cold list, full workflow | 154.7 (263.0) | 165.9 (297.1) | **130.5 (227.9)** |
| First tap to visible replay marker | 262.1 (309.2) | 118.7 (174.2) | **111.2 (159.7)** |
| Back and reopen | 263.0 (363.8) | 158.3 (228.1) | **155.0 (196.2)** |

Median cold time fell about 21% against the previous UX build and 16–17% against main in both comparisons. Both results meet the local 10% regression budget. They do not predict performance on a phone or a remote connection. The full workflow verified a typed byte and four sockets in every context. Its collector exited with status 143 after printing all 90 samples. The independent list-only repeat completed normally and is the primary cold-start result. The accompanying CSVs contain both series.

## Initial measurements before the follow-up

The comparison alternated the baseline and updated production web builds on the same host. Each profile used 30 new browser contexts per build, local static assets, synthetic sockets, a 390 × 844 viewport, reduced motion and headless Linux Chromium 159.0.8154.6 with WebGL disabled. The harness waited for the first visible row, tapped it, checked the marker at the end of replay, typed one character and verified its bytes, then tapped Back and reopened the same session. The short payload was 106 bytes. The larger payload was 22 bytes under 2 MiB per attached terminal.

Each cell gives the baseline → updated median in milliseconds, with the corresponding 95th percentiles in parentheses. The first two columns of times start at navigation. The last starts at Back and includes reopening the terminal.

| Sessions and replay | First list row | First terminal marker | Back and reopen |
| --- | --- | --- | --- |
| 1, short | 333 → 351 (493 → 520) | 532 → 469 (694 → 666) | 271 → 163.5 (339 → 194) |
| 40, short | 213 → 292 (666 → 624) | 434.5 → 445.5 (884 → 828) | 293 → 161 (408 → 247) |
| 1, near 2 MiB | 224.5 → 227.5 (246 → 269) | 549.5 → 377 (590 → 428) | 230 → 103.5 (292 → 120) |
| 40, near 2 MiB | 322.5 → 347.5 (960 → 979) | 1,082.5 → 811.5 (1,931 → 1,488) | 265.5 → 141 (454 → 274) |

In a separate 30-operation check on 40 records, filtering by slot took 10 ms at the median and 24 ms at the 95th percentile. Returning from Focus to the visible list took 63.5 ms and 100 ms respectively. Both met the proposed local 200 ms target. The 40-session short-replay median for the first list row increased by 79 ms, exceeding the suggested 10% regression budget even though its 95th percentile improved. A second 30-pair run timed the first animation frame with a visible row inside the browser to reduce driver polling effects. It also found slower cold startup with 40 sessions, from 107.0 to 135.6 ms at the median and 413.7 to 434.1 ms at the 95th percentile. See the follow-up measurements above for the new 40-session comparison. The spread between runs is large. These local DOM timings include the test driver and do not predict phone, network or GPU performance.

A separate 100-session Chromium stress check sent 50,000 output lines and 804 activity, memory and pressure messages while rotating eight times. The visible terminal node stayed mounted, all eight scripted inputs arrived, and filtering to slot 100 kept the same four sockets. The fixture has three panes in the active tab and one control connection.

## Compatibility and remaining validation

- **Compatibility.** On an older web server without a freshness marker, clients retain the earlier error-based fallback. A client that has observed an explicit marker requires valid freshness before enabling writes again. The field describes the daemon snapshot for the current link. Per-terminal attachment and individual command completion remain separate concerns. Pair the updated web executable and bundle for rollout.
- **Device and human checks.** Exercise physical iPhone Safari, Android Chrome, installed web apps, tablet split view, macOS Safari and Electron, actual software keyboards, dictation, clipboard prompts, VoiceOver, TalkBack and Orca. Confirm return from background, safe areas and hardware keyboard transitions. Run the audit’s task study with developers before treating usability targets as met.
- **Future releases.** Follow the [deployment and rollback plan](local-ux-deployment-2026-12-11.md). Keep the session daemon running through web updates.
