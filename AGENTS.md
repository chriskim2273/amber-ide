# Project: Persistent Terminal Workspace

An Electron terminal workspace app (Warp/iTerm2-style) for **macOS and Linux**
whose defining feature is total session persistence: every pane, tab,
workspace, and running Codex conversation survives app crashes AND
machine reboots, restored exactly as they were.

This file is the project constitution. Keep it in the repo root, keep the
status checklist at the bottom updated, and re-read it at the start of every
session.

> **History (2026-07-13):** the original spine was tmux + tmux-resurrect +
> tmux-continuum. It was replaced by an **owned Rust session daemon** because,
> for a distributable cross-platform product, an external tmux dependency +
> double terminal emulation + the control-mode tax were long-term liabilities,
> and tmux gives almost nothing on the reboot problem (reboot kills processes
> regardless; "restore" is just save-metadata → re-run). Full rationale and
> design: `docs/superpowers/specs/2026-07-12-amber-session-daemon-design.md`.

## Amber Web release baseline

Start new work from current `main`. The tag `deployed-web-2026-12-01` records the source used for the December 1 browser bundle and web backend. When resuming an older branch, integrate current main and run the Web terminal continuity CI job before release.

Keep terminals mounted through transient upstream disconnects, keep activity and memory telemetry on the web control socket, and display banners without resizing the terminal. On this Linux host, systemd starts the dedicated `~/.local/bin/amber-web-bin` for `amber-web.service`. For each web release, verify the intended backend and frontend together with `scripts/verify-web-release.sh <built-amber> <built-web-directory> <server-origin>`. Restart only the web service when its executable changes. Record the release commit and verification result.

## Core architecture (never violate without asking first)

1. **The `amber` daemon is the single source of truth** for session existence,
   naming, cwd, scrollback, and process supervision. It owns the ptys directly
   (`portable-pty`; ConPTY-ready for a future Windows port). One long-lived
   daemon; the app is a **disposable client** holding zero authoritative state.
   Any client (the app, or the `amber attach` CLI) connects over the daemon's
   unix socket.
2. **Every app pane is its own daemon session** — one pty running exactly one
   process (`$SHELL`, or `amber run <name>` which supervises `Codex`). Tabs and
   workspaces are app-level groupings encoded in the **session name**
   (`amber-<ws>-<tab>-<ord>-<id>`), so grouping survives reboot with no app
   persistence.
3. **One-way data flow.** User gestures → socket control messages
   (`Create`/`Attach`/`Kill`/`Rename`/`Resize`/`Input`); daemon events
   (`Output`/`SessionList`/`Exit`/…) are the only thing that mutates
   pane-existence/grouping state in the UI. Never optimistically
   create/destroy/rename locally. Split geometry is the one app-owned bit — a
   small atomic-write sidecar JSON; grouping must still be reconstructable from
   session names alone if the sidecar is missing (geometry falls back to equal
   splits).
4. **Raw bytes, one emulator.** The daemon streams raw pty bytes over the socket
   (length-prefixed frames, no escaping) straight to **xterm.js**. There is no
   second terminal emulator and no control-mode layer. Terminal bytes never
   touch the Electron main process — a dedicated client `utilityProcess` talks
   to the daemon socket and forwards to the renderer via MessagePort; the main
   process does window management only.
5. **Rendering:** xterm.js + `@xterm/addon-webgl` (never the DOM renderer;
   on WebGL context loss dispose the addon and fall back to xterm's built-in
   DOM renderer — xterm 5+ ships no separate canvas addon). xterm instances live
   outside React reconciliation — imperative writes via refs. React renders
   chrome only. Never a React state update per output chunk.
6. **Persistence is the daemon's job, not the app's.** Crash survival: the
   daemon outlives every client. Reboot survival: the daemon snapshots session
   metadata + capped raw-byte scrollback to a state store
   (`$XDG_STATE_HOME/amber-ide/`) on a config-driven timer **and** on `SIGTERM`
   (the pre-reboot final snapshot), and restores every session on start —
   deterministically, with **no send-keys**. There is no tmux, resurrect, or
   continuum.
7. **Codex is supervised, resumed precisely.** A `Codex` session's pty runs
   `amber run <name>`, which loops `Codex --dangerously-skip-permissions
   --resume <recorded-id>` (falling back to a fresh start; on a user quit —
   Ctrl-C / clean exit — or after bounded retries on crashes it drops to a
   shell so a pane never silently dies). The recorded id comes from a
   generated per-session `SessionStart` hook (`amber hook`) that rewrites it on
   every fire (ids rotate on resume/clear/compaction). Codex is resolved via
   the **login shell** and cached in config — never the daemon's own PATH (the
   original bug).
8. **Languages:** **Rust** for the daemon and all infra binaries (one
   dependency-free `amber` binary, static musl on Linux / universal on macOS);
   **TypeScript strict** for the Electron app. No native Node addons.
9. **Pi graphical-view exception:** a supervised `kind:"pi"` pane may replace
   its renderer-side terminal attachment with Amber's optional semantic chat
   view. The existing daemon session, PTY, supervisor, and single Pi TUI process
   remain authoritative and alive; the view uses Amber's public-API Pi extension
   sideband over the authenticated Amber transport. It must never scrape TUI
   bytes, start a second Pi process, expose a Pi-owned network listener, or let
   two processes write one Pi session file. Terminal remains the default and
   must remain available without behavior changes.

## Out of scope — do not build

Windows support (deferred, though `portable-pty` keeps the door open — do not
add a Windows target without asking); floating/overlapping panes; multiplexing
inside a session (every session stays one pty running one process); SSH
connection manager; generic or non-Pi AI chat UI (the narrow Pi graphical-view
exception is core rule 9); themes/settings beyond minimal.

## Stack

- **Daemon/CLI:** Rust, Cargo workspace (`amber-core` lib + `amber` bin),
  `portable-pty`, `clap`, `nix`, `signal-hook`. No external runtime deps.
- **App:** Electron (current stable) + electron-vite, TypeScript strict, React
  (chrome only), xterm.js + webgl addon, vitest.
- **Protocol:** length-prefixed binary frames over a unix socket
  (`amber-core::proto`) — control messages (serde) + raw `Data` frames.

## Repo layout

- `crates/amber-core/` — `ring` (scrollback), `proto` (wire codec), `state`
  (atomic store + config). Pure/testable.
- `crates/amber/` — `pty` (owned child + fan-out), `manager` (save/restore),
  `daemon` (socket server), `attach` (raw-mode client), `Codex` + `supervisor`
  (resume/continue supervision), `main` (CLI).
- `infra/daemon/` — systemd user unit, launchd agent, `install.sh`, reboot
  torture-test doc.
- `scripts/dist.sh` — static/universal release builds.
- `docs/superpowers/specs/` — the design spec.

## Build status
- [x] Amber optimization on main (2026-12-21) — see [optimization implementation record](docs/optimization-implementation-2026-12-21.md). Released from Linux main `febdb0c` (build `f87a568`). The desktop package and router passed local checks. Web passed on loopback and Tailnet HTTPS. The daemon is staged. The independent restart job logs to `~/recovery/amber-ide/optimization-20261221T030653.sZiDK6Nd/restart.log`.

- [x] Freeze tab confirmation (2026-12-21) — Desktop AppImage `0c783804…` and Amber Web deployed from main `ce8936e`. Shared tab bar and Resource Manager confirmation with Cancel focused and immediate unfreeze. 1,402 app tests plus gated real daemon, 27 browser workflows, packaged smoke and typecheck passed. Known unrelated `web-touch-scroll.py:261` fails also on unchanged main. The release verifier passed on loopback and all nine assets matched Tailnet HTTPS. Desktop relaunched and live ASAR and both bundled binaries matched with 44 sessions and active workspace/tab preserved and daemon/web/router not restarted. Backups and checks in `~/recovery/amber-ide/freeze-tab-20261221T011232.GGIcMN4C/`.
- [x] Terminal images — Kitty graphics (2026-12-19) — Codex's file/image click printed "Image preview unavailable in this terminal". Codex 0.179 picks an image protocol from the environment alone (no probe): Kitty graphics needs `KITTY_WINDOW_ID`, and Sixel is only selected when `TERM` contains sixel/mlterm/foot, which amber cannot set without breaking terminfo. The daemon now gives every pane `KITTY_WINDOW_ID=<slot>` and `TERM_PROGRAM=amber` (`manager::terminal_env`); the second keeps Codex from treating the pane as real Kitty for keyboard and copy behaviour. The renderer loads `@xterm/addon-image`. Kitty support exists only in the xterm betas, so the terminal core is pinned to `@xterm/xterm 6.1.0-beta.340` with matching addon betas; upstream calls its Kitty support alpha. The production CSP gained `'wasm-unsafe-eval'` (`main/contentSecurityPolicy.ts`): the image decoders are WebAssembly, and without it the decoder throws inside xterm's write loop and the pane stops rendering for good. A full replay drops a leading half image chunk that the scrollback ring cut (`trimLeadingPartialGraphics`). Gates: Rust 1035 tests + clippy clean, app 1397 tests + typecheck + Electron and web builds. Live on an isolated daemon and production bundle (xvfb, software GL): pane env correct, a byte-exact copy of Codex's chunked `a=T,t=d,f=100,c,r,C=1` transfer drew, `a=d,d=I` removed it, malformed graphics left the pane typing, and the image came back after an app restart. **Known gap (upstream):** the addon frees image data on a lowercase `d=i`, so Codex's move of an on-screen image (`d=i` then `a=p`) makes that image vanish until Codex redraws it. **Not verified:** a real click inside Codex (needs a model turn on the user's account), hardware WebGL, `amber web`, macOS/Windows. Released 2026-12-20 from main `6e7c12c`: static `amber` `161db939…` installed at `~/.local/bin/amber`, AppImage `52a49add…` at `~/Applications/amber-ide.AppImage` (no desktop client was running), and the web bundle copied into `~/.local/state/amber-ide/web/`; `scripts/verify-web-release.sh` passed against the unchanged `amber-web-bin` (PID 3640438), which was not restarted. The web client was also checked in Chrome against a private daemon and `amber web`: the image drew and the pane kept typing. The daemon restart runs from a detached systemd user unit (the releasing agent lived in an amber pane); its result, with pane-env proof and automatic rollback, is in `~/recovery/amber-ide/kitty-graphics-20261220/restart.log`. Backups there: `amber.previous`, `web.previous`. `electron-vite dev` currently fails in vite's dependency optimizer on this install (esbuild refuses to lower destructuring in CodeMirror and marked as well as xterm); verification used the production bundle.

- [x] Mobile key-bar paste + sticky Shift (2026-12-18) — the Pocket key bar gains a Paste button (clipboard read starts in the tap gesture; a denied mobile read falls back to a prompt accepting native long-press paste, mirroring the legacy UI) and a sticky Shift (Shift+Tab/arrows/paging/`/`, Shift+Enter in the pane's negotiated encoding, stacks with sticky Ctrl); the legacy embedded client gains the same sticky Shift. Gates: app 1386 tests + typecheck, Rust `web::` 67 tests, web build. **Deployed to Amber Web only**: static binary `17487f08…` installed as `~/.local/bin/amber-web-bin` and the bundle under `~/.local/state/amber-ide/web/`; only `amber-web.service` restarted (new PID 1151503, daemon PID 2660 and all 43 sessions untouched) and `scripts/verify-web-release.sh` passed on loopback. Backup: `~/recovery/amber-ide/mobile-paste-shift-20261218T235158/`. Physical-phone check pending. **Regression fixed same day:** that first web deploy rebuilt the binary from main and silently dropped the Dec-13 gateway sign-in patch, which had only ever shipped as an uncommitted patch (`851e049e`) — bookmarked `/app` again demanded an Amber link. The patch (gateway sign-in + iOS long-hold paste) is now committed on main as `7f7557f`, the web binary was rebuilt as `5f0d04e0…` and redeployed (only `amber-web.service` restarted), the verifier passed, and live checks confirm the gateway owner identity gets 200 with no Amber cookie while wrong-user/no-key/plain requests get 401 and the public route redirects to sign-in.
- [x] Session recapture + closed-tab label fix (2026-12-16) — periodic snapshots now recapture agents started by hand in a supervised pane's `shell-fallback` shell (not only in shell panes), a different primary agent clears the old `resume_as_*` flag immediately instead of after the absence hysteresis, and restore switches the pane kind to the recaptured agent. The fallback shell now carries `AMBER_SESSION` so the new agent's SessionStart hook records its conversation against the pane. The app prunes sidecar tab/workspace entries with no live pane, so a reused tab number no longer adopts a closed tab's label. Gates: Rust workspace + Clippy, app 1383 tests + typecheck. Staged for the next restart with the snapshot-reliability entry below (main `9a2c436`).
- [x] Snapshot reliability (2026-12-16) — snapshots are now event-driven as well as periodic: a SessionStart hook sends `AgentHook` and waits for the daemon's ack after a per-session capture (`snapshot_session`), supervisor `shell-fallback`/agent-start reports and validated Pi hooks trigger the same capture off the read thread, so a reboot seconds after starting a new agent no longer depends on the 10 s timer. One pane's write failure no longer aborts the snapshot — failures are logged, counted, and reported in aggregate after every other pane persists. Every snapshot writes `snapshot-health.json` (per-session last successful persist + failure count); `amber ctl status` and `amber ctl doctor` flag stale records and counted failures. Gates: Rust workspace (624 lib + all integration incl. a socket-level AgentHook ack test) + Clippy `--all-targets`, app typecheck. Merged to main as `9a2c436` and staged for the next restart (2026-12-16): static binary `9ed9ed5d…` installed at `~/.local/bin/amber` (running daemon PID 2507 still on the old binary until restart; backup `~/recovery/amber-ide/amber.before-recapture-9a2c436`), new AppImage `598b53a7…` installed at `~/Applications/amber-ide.AppImage` with the same bundled binary verified inside it (backup in the same recovery dir), and the rebuilt web bundle installed under the state web dir and verified byte-identical against the running web service (PID 2509, executable unchanged; old bundle backed up in the same recovery dir).

- [x] Amber Web direct gateway sign-in (2026-12-13, 18:55 EST) — deployed the web executable built from `d74b8f3` plus patch SHA-256 `851e049e8f1691ad3a6d20f74658b9c158221b289fdf88f52ce557998959a48b`. The existing mobile bundle matched a clean rebuild. The configured owner can bookmark `/app` and sign in with MFA without an Amber link. A disposable account passed a private browser rehearsal including restart, sign-out and repeat login. The public login page and denial of unauthenticated API and WebSocket requests passed. The release verifier matched on localhost and Tailnet HTTPS. Only the web and local gateway services restarted. All 46 sessions survived. See `~/recovery/amber-ide/web-signin-20261213.5hMdTowg/RELEASE.md` for checks and rollback.

- [x] Amber Web mobile release (2026-12-12, 21:29 EST) — deployed both touch fixes to `/app` from `d74b8f3` plus patch SHA-256 `9f52347adbf461042fa8138da4eb69c5c0b79ca9b35f1d40f3cdfbe5e4eb5b5e`. The web release verifier matched the unchanged backend and new bundle on loopback and Tailnet HTTPS. All 45 sessions survived without service restarts. The isolated Fly gateway and private WireGuard tunnel are active. The public sign-in page passed phone and tablet browser checks. Unauthenticated API and WebSocket requests returned 401. A disposable account passed WebAuthn enrollment and sign-in locally. Physical-device enrollment and Safari testing remain open. See `~/recovery/amber-ide/mobile-web-20261212.rjPZ21Ju/combined.HZtCLyJP/RELEASE.md` for verification and rollback.

- [x] Mobile keyboard recovery in Amber Web (2026-12-12) — a short tap in `/app` focuses the terminal on touch release, including when a dismissed keyboard left the input focused. The keyboard focus check passed in Chromium and Linux WebKit, including composition and terminal focus reporting. Hold, swipe and paging checks passed. All 26 browser workflows, 1,382 app tests, private-daemon integration, typecheck, Pane lint and both builds passed locally. Physical iPhone and iPad verification is still needed. No deployment.

- [x] Touch Paste in Amber Web (2026-12-12) — in `/app`, hold a terminal for half a second, then tap Paste. The held pane receives the clipboard contents. The fixed-grid client at `/` retains its key bar. Phone and tablet checks passed in Chromium and with synthetic holds in Linux WebKit. Local checks passed for touch, banners, 25 browser workflows, 1,382 app tests plus the private daemon test, 95 Rust web tests, typecheck and both builds. Physical Safari testing remains open. No deployment or access changes.

- [x] Linux desktop UX release (2026-12-12, 01:24 EST) — installed the AppImage built from `90aec27`. The packaged terminal, tools and unsaved editor checks passed. After the initial client exited, a transient systemd user unit launched the verified build. The live application archive and both bundled binaries matched. All 44 sessions and the active workspace and tab survived. The daemon, router and web service were unchanged. See `docs/ux-implementation-2026-12-11.md` and `~/recovery/amber-ide/desktop-ux-20261212.bkR1TaOW/` for verification and rollback.

- [x] Amber Web UX release (2026-12-11, 22:29 EST) — deployed the verified web build recorded in `90aec27`. It was built from base `95ba75b9d41f2efac05001154e3ac776fbbe6961` plus the UX patch `9cfe5d7198bc16c2d97453d066278a8a741d8791c21faf8e7fe487b69ac551f1`. Only `amber-web.service` restarted. The dedicated web executable, React bundle and six embedded files matched on loopback and Tailnet HTTPS. The local resolver could not resolve the Tailnet hostname, so verification bound the name to the device’s Tailscale address with certificate validation enabled. Both clients reloaded with 43 fresh sessions. All 43 identities and the daemon and router PIDs survived. The Web terminal continuity job passed locally including the pinned browser tests. Desktop was unchanged. Physical phone checks remain open. Release source, hashes, checks and rollback copies are in `~/recovery/amber-ide/amber-web-ux-20261211.E3ppqe4J/`.

- [x] Local UX follow-up (2026-12-11) — both web clients allow browser zoom outside terminals. The web host reports `upstreamFresh` on the session list and immediately signals link loss. Cached rows remain visible and read-only until a full snapshot arrives on the replacement connection. Startup overlaps layout loading with renderer download. Verified zoom and terminal scrolling on both clients, 25 browser workflows, private two-tab interruption and recovery, and eight automated accessibility scans. See `docs/ux-implementation-2026-12-11.md` and `docs/local-ux-deployment-2026-12-11.md`. No installation or service restart.

- [x] Amber Web, Pocket and desktop UX implementation (2026-12-11) — local branch based on `95ba75b`. Added capability checks, connection and input safeguards, modal focus and target checks, responsive session search, verified creation and recovery, terminal tools, keyboard navigation and fixed-grid client updates. Local checks passed for the app (1,380 tests plus the private-daemon test), both builds, typecheck, 23 browser workflows, touch and banner suites, Linux Electron, private web recovery, Rust (1,025 passed, 3 ignored) and Clippy. The follow-up above covers zoom and explicit upstream freshness. Existing ESLint issues and physical-device validation remain. No deployment. See `docs/ux-implementation-2026-12-11.md`.

- [x] Amber Web two-finger scrolling (2026-12-09) — both clients reserve two-finger drags for terminal scrolling and suppress browser pinch zoom. Fullscreen TUIs that negotiate mouse tracking receive wheel reports. Page Up and Page Down preserve terminal focus, so paging works with the soft keyboard closed. Chromium verifies the Claude and Codex fullscreen paths, pinch suppression, paging focus, and normal scrollback in both clients. Released `8a9f530` on 2026-12-10. The Web terminal continuity CI job passed. The release verifier matched the running web executable and every built bundle file over localhost and Tailnet HTTPS. The embedded legacy assets also matched. Only the web service restarted. The authenticated web API and session daemon agreed on all 40 sessions after the restart. Physical-phone verification is pending. Rollback artifacts and the verification receipt are in `~/recovery/amber-ide/two-finger-web-20261210.jcPDb4/`.

- [x] Claude mobile touch scrolling (2026-12-08) — both Amber Web clients translate one-finger swipes in fullscreen Claude panes into negotiated mouse wheel reports. The mobile key bar offers Page Up and Page Down when mouse reporting is disabled. Chromium smoke coverage checks both directions, two-finger gestures, paging, normal-buffer scrollback, and banner continuity. Web and desktop builds, app typecheck, 1376 Vitest tests, and 95 Rust web tests passed. Released `d4917fb` on 2026-12-09. The release verifier matched the running web executable and every served bundle file over localhost and Tailscale HTTPS. Both embedded legacy assets matched as well. The rebuilt AppImage passed an isolated Electron smoke check, was reinstalled and relaunched, and its live ASAR and bundled binaries matched the release. Only the web service restarted. The session daemon, router, and all 39 sessions stayed up. Physical-phone verification is pending. Rollback artifacts and verification output are in `~/recovery/amber-ide/claude-touch-20261209.GuMfgO/`.

- [x] Web protect daemon-skew fix (2026-12-02) — the Dec 1 web deploy updated the frontend and `amber-web-bin` but left the session daemon on the Nov 15 binary, which predates `SetProtected`: it emitted no `protected` in `SessionInfo` and silently dropped the control message, so every Protect click in the web UI was a no-op (stored records from the Nov 13-era daemon still carried `protected: true`). No source change — HEAD already implements the full path. Installed the static musl HEAD build (`91f401c7…`) as `~/.local/bin/amber` (backup `~/recovery/amber-ide/amber.before-protect-fix-20261202`) and restarted only `amber.service`: all 35 sessions restored, the 4 previously protected sessions report `(protected)` again, and a protect→unprotect cycle over the real web WebSocket (`set-protected` → `sessions` broadcast) plus `amber protect`/`amber ls` agree. The web service/binary was not restarted. Gates: `set_protected_persists_and_broadcasts_authoritative_delta` and all 66 `web::` tests passed on the release build before install.

- [x] Web baseline reconciliation (2026-12-01) — integrated the deployed source with main’s replay, clipboard, and Pocket changes. The Web terminal continuity job tests the web backend and a real Chromium terminal through banner and connection changes. Linux Rust workspace tests, workspace Clippy, app typecheck, Vitest, desktop/web builds, and the browser check passed locally. A clean rebuild of the tagged frontend matched the live assets. The release verifier rejected a different backend and a different bundle.

- [x] Web reconnect deployment (2026-12-01) — restored the integrated web backend that retains the last session list across upstream drops and routes activity and memory telemetry to control sockets. Installed the rebuilt musl binary as `~/.local/bin/amber-web-bin` via a web-only systemd override. All 65 web unit tests and 29 integration tests passed. The Tailscale /app response matched the built page after the web restart, and all 36 sessions and daemon PID 2538 survived. Backup: `~/recovery/amber-ide/web-redraw-0FiLEvKX`.

- [x] Web banner repaint (2026-12-01) — disconnect, error and notice banners share the pressure overlay. Chrome layout check held pane height at 720px across banner changes. Web bundle deployed and verified over HTTP. Remote laptop behavior awaits confirmation.

- [x] Main merge reconciliation (2026-11-10) — integrated the session-recovery branch and scrollable tabs with main's replay, clipboard, and Pocket changes. Replay settlement runs after xterm parses the backlog; a known stopped supervisor gets the branch's alt-screen and mouse reset, while an unknown or future state in an alternate buffer is preserved because it may be a live shell TUI. Limitation: an unreported shell whose TUI died while leaving the alternate screen cannot be safely distinguished from a live one without a daemon foreground-liveness signal, so it is not automatically cleared. Merged-tree gates: Rust workspace 983 passed / 3 ignored; workspace Clippy with warnings denied passed; app 1308 passed / 1 skipped, typecheck and desktop/web builds passed; private two-pane Codex clean/unclean restart proof passed; real-browser legacy replay checks covered unknown shell, future state, live supervisor, and stopped supervisor. The existing dirty checkout was preserved.

- [x] Scrollable tabs (2026-11-10) — the shared desktop/web tab row scrolls horizontally with a mouse wheel, trackpad, or scrollbar, and reveals the selected tab when switching. The scrollbar keeps the row height stable as tabs overflow. Local desktop and web builds passed; app suite 1338 passed / 1 skipped. Typecheck remains blocked by the existing browser-host errors in `electronTabBrowserPage.ts` and `tabBrowserHost.test.ts`. Private packaged-Electron and web-bundle tests each drove 12 fake-daemon tabs, verified wheel scrolling and automatic selection visibility, and reported no renderer errors. **Deployed** the web bundle and a renderer-only AppImage update: only two ASAR renderer assets changed, all web assets matched live HTTP, and all 29 sessions and the daemon/web PIDs (2587/2589) remained unchanged. Reload web to pick up the new bundle. Closing and reopening the desktop window initially reactivated the old resident process; the actual new process PID 3838683 now mounts the hash-verified updated ASAR, and the user confirmed scrolling works and the reported top gap disappeared. Backup and verification receipt: `~/recovery/amber-ide/tab-scroll-deploy-20261110/`.

- [x] Closed pane history (2026-10-10) — killing a session archives kind, folder, title, and the agent resume id (newest 30, no scrollback) before that resume file is deleted. Tools and the command palette open Closed panes. Reopen creates a new pane in the current tab: a shell starts fresh in the same folder, an agent with a recorded id resumes that conversation, an agent without one starts a fresh conversation there, and a closed editor reopens the file from disk. Forget drops the row. A bad history row is skipped and does not empty the layout. The recovery center still lists daemon events and does not resurrect a killed process. App typecheck is clean. Closed-history tests passed for the protocol, the desktop command map, the web wire, the editor sidecar, and the dialog. Installed 2026-10-11 at `~/Applications/amber-ide.AppImage` (sha256 `263ab74a…`) and `~/.local/bin/amber` (sha256 `804d966e…`, the same static binary bundled in that image). systemd `ExecStart=%h/.local/bin/amber daemon`, the launcher, and autostart already exec those paths. The running daemon and app still hold the previous files. **The next daemon restart and the next app launch use this build.** Not restarted in this pass. Backup: `~/recovery/amber-ide/before-closed-history-20261012T035549Z`.

- [x] Pressure banner, freeze durability, tab freeze, layout gate, resource manager (2026-10-10) — memory and host-pressure banners overlay the toolbar (8s show / 20s hide) so a one-sample flash no longer changes pane height. A manual agent freeze is the only `run_state` value restored as suspended; pressure parks stay live-only. The app re-suspends a sidecar freeze that came back running, keeps the frozen map when the session list is empty, flushes a freeze immediately, and refuses to persist a reconciled tree before sessions exist. A tab can be frozen as a group. Tools and the command palette open a resource manager (freeze, unfreeze, kill, freeze tab). The sessions dialog uses that same freeze path. App typecheck is clean. Touched renderer tests passed. Rust `memory_suspend_tracks_pending_until_manual_override_and_resume`, `manual_restore_suspension_is_only_a_recorded_agent_freeze`, and `restore_parks_a_manually_frozen_agent_and_leaves_a_shell_running` passed. A Chrome check of the real stylesheet: an in-flow banner shrunk the pane stage 680→650 and the overlay left it at 680; resource actions are 44px at 390px. **A running daemon must be restarted before it restores a manual freeze.** Not restarted, and the installed AppImage was not rebuilt.

- [x] Codex CLI shell recovery (2026-10-05) — periodic snapshots now flag a
  hand-started primary Codex process independently of Claude/Muse, preserve
  that flag during shutdown, and restore as supervised Codex with its exact
  hook-recorded id and cwd (`-C` included). One transient absence is tolerated;
  a switch to another primary agent clears the flag immediately. Amber's Bash
  and Zsh startup files retain user configuration/alias options and wrap `codex`
  with the existing hook-trust override: recent Codex shared servers otherwise
  inherit the first pane's AMBER_SESSION and misrecord other panes. Regression
  proof: two real private daemon panes with fake Codex, rotated id, same cwd,
  clean + unclean restarts; native Bash verifies alias preservation and flag
  deduplication. Integrated Rust workspace: 974 passed / 3 ignored; library
  Clippy clean; isolated all-target Clippy clean. Integrated all-target Clippy
  remains blocked by the pre-existing duplicated test attribute in browser_ops.
  Static daemon and a surgical AppImage update are installed with backups;
  only resources/bin/amber changed among all 87 package entries. Activation
  awaits a production daemon restart; PID 2521 and all 32 panes remain alive.
  Existing CLI panes without reliable old recordings require a one-time manual
  resume; no latest-in-cwd conversation is guessed. Receipt:
  docs/codex-cli-recovery-verification.md.

- [x] Hover-spam + Pi-pane recovery (2026-09-28) — two linked issues after the
  reboot. (1) Five kind=shell panes (#3 apex-oat, #14 Liquidators, #16 Chicken
  Lovers, #20 finsight, #24 inyeon-voice) were ex-Pi panes with no resumable
  recording, so the reboot restored bare shells; all five were resumed in place
  via `pi --session <most-recent-file-for-cwd>` typed through direct-protocol
  `Input` frames (the v10 hook recorded + promoted each shell→pi live, verified
  by recording + kind flip), and the 3 supervised pi panes were freeze/unfroze
  onto their exact conversations. (2) Hovering those recovered shells sprayed
  `M35;…`/`1;2c` garbage as input. Root cause: the installed AppImage's
  backlog settle is alt-gated (`settleReplayedModes` skips when the buffer is
  `alternate` — uncommitted Sep-11 WIP, absent from every branch), but a dead
  TUI's replay leaves alt-screen entered exactly like a live one (rings show
  3–4 unmatched `?1049h` + `?1003h`), so the reset skipped precisely the stuck
  shells; the nudge reset was already removed. Fix in repo: new tested
  `app/src/shared/terminalModes.ts` — settle (alt-exit + full 9-mode reset incl
  focus-tracking `?1004l`) gated on daemon run_state, skipping only live TUIs
  (`claude`, `suspend-failed`); `Pane.tsx` backlog + workspace-replay use it and
  the nudge's unconditional reset is deleted (code now matches its comment);
  legacy `crates/amber/assets/app.js` mirrors the gated settle. Covers desktop
  + `/app` web (same `Pane`) + legacy mobile UI. A follow-on effect also
  settles on supervision transitions OUT of live (covers agent deaths while
  attached — no replay follows a death). Gates: 7 new tests, app 1294 passed /
  1 skipped, typecheck clean in touched files (18 errors remain, all
  pre-existing browser WIP in `tabBrowserHost.test.ts`/`electronTabBrowserPage.ts`),
  desktop + web builds green with the settle verified in both bundles, Rust
  `web::` 59 passed (no Rust code changed). E2E-proven headless (xvfb + CDP)
  against the real daemon: fresh attach to a `kill -9`'d pi pane (unmatched
  `?1049h` + `?1003h`, runState null — the exact stuck shape) → 25 hover
  sweeps → zero new ring bytes, twice (pre- and post-transition-settle
  builds); a mid-life attach (enable arriving live post-settle) correctly
  floods, confirming the settle is backlog-scoped by design. **Deployed**:
  full rebuild `amber-ide-0.0.2.AppImage` (`0a8a92b3…`, static-pie bundled
  amber with v10 extension) installed to `~/Applications/amber-ide.AppImage`;
  backup + receipt under `~/worktrees/amber-ide/mouse-settle-release/`. The
  previously running app keeps the old inode until relaunch (rollback =
  reinstall the backup). This build bakes the tree's uncommitted browser WIP,
  same as the Sep 16 one did. Follow-ups: identify what rewrote the v10 Pi
  extension with the 592-byte legacy copy at boot 21:18:04 (repaired by hand
  since); DA/DSR queries in replayed backlog still draw one-shot client
  replies (minor, needs a replay-sanitization design decision per core rule
  #4); hand-started TUIs that die after attach can't re-settle app-side
  (needs a daemon liveness signal); new-tab daemon creates don't surface a
  new tab in the app (pre-existing gap found during smoke).


- [x] Pi resume operational repair (2026-10-02) — removed seven obsolete hook
  registrations, reinstated the owned v10 extension, and validated all twelve
  current exact-file bindings. Private installed-artifact restoration passed
  12/12 twice; five hook lifecycle checks passed. This is a sanitized operational
  receipt only, not an application-code merge or binary deployment; unrelated
  implementation work and private backups remain untouched. Receipt:
  `docs/pi-session-resume-repair-2026-10-02.md`.

- [x] Web clipboard consistency — merged all-live-terminal image path paste,
  image-aware menu paste, visible upload errors, stale-upload guards, and
  revision-guarded copy retries. Merged-tree gates: Rust 977 passed / 3 ignored,
  app 1290 passed / 1 skipped, TypeScript, workspace all-target Clippy, desktop
  and web builds, and mounted-Pane 35/35. Removed an orphaned web browserFrame
  callback whose dependency was absent from committed main. Pi `/copy` may
  still write only the host clipboard; physical macOS gestures remain manual.
  Release receipt: `docs/web-clipboard-release.md`. Deployment is next-start
  only for binaries: do not restart the daemon as part of this release.

- [x] Claude usage rate-limit honesty (2026-09-15) — the tracker showed
  "usage response carried no readable windows" whenever Anthropic answered
  anything but 200: curl exits 0 on HTTP errors (no `-f`), the status was never
  captured, and the error JSON (`{"error":…}`, zero windows) went straight to
  the usage parser — whose no-windows error masked the real cause. The 60 s
  poller then kept hitting the limiting endpoint with no backoff. Fix, all in
  `crates/amber/src/usage.rs`: curl appends `-w '\n__amber_http:%{http_code}'`
  and the fetch dispatches on the status BEFORE parsing — 429 → "usage
  rate-limited — backing off for 10 min", 401/403 → needs-auth, other non-200 →
  "usage request failed (HTTP n)" plus the server's truncated, token-redacted
  message. Steady claude cadence drops to 1 per 5 min inside the 60 s tick (a
  5-min-old number is ≤1.6% stale at full burn; 12 req/hour instead of 60),
  a 429 buys 10 min of silence that even a manual RefreshUsage cannot punch
  through (refresh still bypasses the steady gate), and reused rows keep their
  original sample time. Gates: Rust workspace green twice (578 amber lib incl.
  8 new tests), `clippy -p amber --lib` clean (the `--all-targets` failure is
  the pre-existing dirty `browser_ops.rs` duplicated `#[test]`, untouched).
  Live-verified on a private daemon: its first poll caught a REAL 429
  (direct probe confirmed HTTP 429 + `{"error":…}`) and reported the backoff
  instead of "no readable windows"; a forced refresh and a natural 60 s tick
  both reused the claude row (updated frozen) while codex advanced; curl's
  marker placement verified byte-for-byte against a local HTTP server.
  **A running daemon must be restarted to pick this up** — until then it keeps
  polling every 60 s with no backoff, sustaining the limit.
- [ ] Nested-cgroup pane-close fix (2026-09-16) — live exited slot 24 had
  `populated 0` but retained `workload/_daemon`, blocking the fixed three-path
  cleanup with EBUSY. Cleanup now removes descendant directories bottom-up
  within the selected slot, preserving kernel control files and propagating
  removal failures. The normal-filesystem regression failed before the fix;
  standalone cgroup tests pass (19), and an isolated delegated-systemd test
  passes on real cgroupfs. Cargo tests and workspace Clippy are blocked by
  pre-existing misplaced clipboard-image code in committed `web.rs`; the manager
  retry regression was initially blocked. Merged as `fd82a65` into
  `fix/pi-session-recovery`; the integrated checkout's existing web repairs
  unblock validation: 580 Amber library tests passed / 2 ignored, including
  the cleanup-retry regression, and library Clippy passed. Workspace all-target
  Clippy still fails on the pre-existing duplicate test attribute in
  `browser_ops.rs`. Staged for the next service restart: `cargo build --release`
  from the integrated working tree succeeded and all 30 socket integration tests
  passed. Atomically replaced `~/.local/bin/amber` with SHA256 `620ac85e9a4b…`;
  backup `~/recovery/amber-ide/amber.before-cgroup-fd82a65` (`2e0edfe4ec87…`).
  Verified systemd ExecStart uses that path; daemon PID 2523 and its old binary
  hash remained unchanged. Installed-artifact smoke in a private delegated
  systemd service passed: created a shell, added empty `workload/_daemon`,
  killed it through the installed CLI, and verified both session and slot
  cgroup disappeared. Production daemon was not restarted. AppImage unchanged: its older
  bundled binary can overwrite this staged binary if the app's install path
  runs while the daemon is down. Release includes existing uncommitted Rust
  repairs/features from this integrated checkout, not only the cgroup commit.
  With user approval, removed only slot 24's empty `workload/_daemon` cgroup;
  the production daemon reaped the exited pane on its next tick, all other
  26 sessions remained listed, and daemon PID 2523 was unchanged.

- [x] Claude usage rate-limit honesty (2026-09-15) — the tracker showed
  "usage response carried no readable windows" whenever Anthropic answered
  anything but 200: curl exits 0 on HTTP errors (no `-f`), the status was never
  captured, and the error JSON (`{"error":…}`, zero windows) went straight to
  the usage parser — whose no-windows error masked the real cause. The 60 s
  poller then kept hitting the limiting endpoint with no backoff. Fix, all in
  `crates/amber/src/usage.rs`: curl appends `-w '\n__amber_http:%{http_code}'`
  and the fetch dispatches on the status BEFORE parsing — 429 → "usage
  rate-limited — backing off for 10 min", 401/403 → needs-auth, other non-200 →
  "usage request failed (HTTP n)" plus the server's truncated, token-redacted
  message. Steady claude cadence drops to 1 per 5 min inside the 60 s tick (a
  5-min-old number is ≤1.6% stale at full burn; 12 req/hour instead of 60),
  a 429 buys 10 min of silence that even a manual RefreshUsage cannot punch
  through (refresh still bypasses the steady gate), and reused rows keep their
  original sample time. Gates: Rust workspace green twice (578 amber lib incl.
  8 new tests), `clippy -p amber --lib` clean (the `--all-targets` failure is
  the pre-existing dirty `browser_ops.rs` duplicated `#[test]`, untouched).
  Live-verified on a private daemon: its first poll caught a REAL 429
  (direct probe confirmed HTTP 429 + `{"error":…}`) and reported the backoff
  instead of "no readable windows"; a forced refresh and a natural 60 s tick
  both reused the claude row (updated frozen) while codex advanced; curl's
  marker placement verified byte-for-byte against a local HTTP server.
  **A running daemon must be restarted to pick this up** — until then it keeps
  polling every 60 s with no backoff, sustaining the limit.

- [x] Session-kind decode outage (2026-09-14) — the installed AppImage could not
  start: stuck on "connecting to daemon…", then DAEMON_STATE_STALE and exit,
  three launches in a row. Root cause, two layers: (1) the Sep-11 muse ASAR
  patch shipped main-process chunks built from a STALE `shared/proto.ts`
  (verified: installed `isDaemonSessionKind` lacks `muse`, zero `muse` refs in
  the connection chunk) while the renderer got muse — so ANY `kind:"muse"`
  session in the daemon's `Sessions` payload threw in `decodeSessionInfos`;
  (2) the strict decoder threw away the WHOLE session list for one unknown
  entry → drop connection → reconnect into the same payload, a ~10 Hz loop
  (272 errors, daemon-side RST storm) that starved `BrowserDaemonWatcher`
  until `main()` threw before registering any IPC handler (hence the "No
  handler registered" cascade). Dormant Sep 11–13 (no muse session existed
  until Sep 13; first failure ever was this boot's first launch). Fix:
  `decodeSessionInfos` now SKIPS string-typed unknown kinds with a
  once-per-kind warning (deliberate contract reversal of the old
  reject-on-unknown-kind test) and still throws on non-string kinds and
  malformed shapes. Redeploy is a SURGICAL asar swap, not a full rebuild: the
  installed app bundles Sep-11 browser/remote-frame WIP absent from every
  branch, so only the two stale main chunks + 3 import lines changed —
  renderer/preload/web byte-identical (707 asar files compared), daemon and
  `resources/bin/amber` untouched. Gates: app 1270 passed / 1 skipped on
  main+fix, 1288 / 1 in the dirty tree; fixture smoke (shell+muse+futurekind)
  7/7; live headless launch vs the real 25-session daemon 6/6 with 0 new
  daemon resets and a muse pane on screen. Backup:
  `~/Applications/amber-ide.AppImage.pre-kindfix-backup`, receipts +
  smokes under `~/worktrees/amber-ide/kindfix-deploy/`. WARNING: the running
  artifact remains unreproducible from git (Sep-11 WIP in `out/main/index.js`
  matches only the `86b50b5` browser checkpoint, not any branch tip) — commit
  the browser work before the next full rebuild. Daemon was never at fault
  (up throughout, `amber ls` always answered).

- [x] Remote clipboard image paste (2026-09-14) — screenshots copied on another
  machine now reach claude/pi/muse panes over amber web. Root cause: Ctrl-V
  sends `^V` to the pty and the agent reads the HOST clipboard via xclip/
  wl-paste, which holds no image on a remote browser (xterm's own paste reads
  `text/plain` only; Muse on Linux never attempts a clipboard image read at
  all — macOS only). Fix is a file-path bridge with zero daemon change: the
  renderer intercepts Ctrl-V (via `navigator.clipboard.read()`) and paste
  events carrying image files for RUNNING claude/pi/muse panes, POSTs the
  bytes to `amber web` `POST /api/clipboard-image?name=<session>`, which
  validates auth/origin/kind/`Content-Length` from the head BEFORE reading
  the body, checks PNG/JPEG/GIF/WebP magic (never the client MIME), writes a
  0600 `amber-clip-<random>.<ext>` host temp file (24 h sweep + 128-file cap),
  and the renderer pastes the returned absolute path as bracketed text — all
  three agents attach images from pasted paths (Claude's pasted-path handler,
  Pi's own paste which inserts a bare path "attached by path", Muse's "image
  data or paths" composer). Text clipboards paste as text; denied/failed
  reads fall back to a native `^V`; desktop is untouched (`pasteImage` absent
  there, so native `^V` still rules) and suspended/fallback panes keep `^V`
  (no TUI to attach). Gates: Rust 944 passed + clippy clean for touched code
  (one pre-existing `browser_ops` warning in the dirty checkout), app 1285
  passed / 1 skipped, web + desktop builds green; typecheck blocked by the
  pre-existing dirty browser-host errors (none in touched files). Live-verified
  on an isolated private daemon + web with a real Pi session: curl upload →
  200 + byte-identical 0600 PNG, 404 for shell/unknown sessions, 400 for
  non-image bytes, 401 without a cookie; headless-Chrome CDP drove the REAL
  built `/app` bundle's `window.amber.pasteImage` → host path + byte-identical
  file, shell rejected with the server's error. Agent-side attach (the TUI
  turning the pasted path into pixels) verified by code inspection only —
  a real-browser Ctrl-V into a live agent TUI remains a manual check.

- [x] Pi pane recovery after daemon restart (2026-09-10) — a daemon restart left
  **11 panes as plain shells**. Root cause: those were `kind=shell` panes where
  the user had started `pi` by hand, so Pi was only a child of that shell; amber
  restores agent-kind panes only, so nothing re-ran it. The daemon itself lost
  nothing (`restored 28 of 28 sessions; skipped 0`), and every supervised Pi pane
  resumed its exact conversation. The 11 panes were converted to supervised
  `kind=pi` sessions that resume their original Pi conversations: each was
  matched to a conversation from the last screen still present in its scrollback
  ring (winner scores 5–39 with every other conversation at 0), then
  `kill` → write the per-session recording → `create --kind pi` with the same
  name, so pane identity, workspace/tab/split position and order were preserved
  (verified: zero tabs changed their pane list or order). Supervised Pi panes
  went 11 → 22; the session daemon was never restarted. Receipt and reusable
  tooling: `docs/pi-pane-recovery-2026-09-10.md`,
  `scripts/pi-pane-recovery/`. **Follow-up landed same day:** a validated Pi
  hook now promotes its LIVE pane from `shell` to `pi` (`SessionManager`, hook
  path), so the header, `amber ls`, the Chat toggle and the next restore all see
  the Pi kind immediately instead of only after a daemon restart. Covered by the
  `pi_reboot` proof, which fails with
  `AssertionError: live shell pane running Pi was not promoted to the Pi kind`
  when the promotion is reverted. Panes converted by hand before this fix remain
  supervised Pi sessions.

- [x] Pi terminal clipboard repair — copied Pi selections drop literal trailing
  row padding while preserving indentation, interior spacing and blank lines.
  Native and Amber copy/paste actions share one policy; Pi pastes remain
  bracketed after a cold attach/reconnect even when capped backlog has evicted
  the startup mode sequence. Existing negotiated mode is not double-wrapped;
  ordinary shells and daemon-reported Pi shell fallback retain xterm behavior.
  App: 1226 passed / 1 skipped, typecheck and desktop/web builds passed (existing
  web warnings remain). Private real-Electron mounted-Pane clipboard regression:
  11 cases × 5 consecutive passing runs. Rust untouched/not rerun. Merged locally
  into `fix/pi-session-recovery`; deployed to the installed Linux desktop AppImage
  2026-09-10. Renderer-only artifact update preserves the installed newer browser
  work: 707 ASAR files compared, one changed; actual packaged-app private smoke
  passed seven checks. Desktop relaunched onto the hash-verified package; all 24
  sessions and 13 agent supervisors survived, daemon/web PIDs unchanged. Backup:
  `~/worktrees/amber-ide/pi-clipboard-deploy/amber-ide.before.AppImage`. Web assets
  unchanged; real Mac/phone/provider checks remain manual. Combined dirty checkout:
  1250 tests / 1 skipped and all 11 clipboard cases pass, but existing uncommitted
  browser-host type errors block its typecheck. All 39 unrelated dirty/untracked
  files were hash-preserved. Final main integration preserves newer Pocket work:
  clean merged tree passes 1241 app tests / 1 skipped, typecheck, desktop/web
  builds, 11 clipboard cases, Rust 922 passed / 2 ignored and Clippy. The existing
  Pi reboot fixture race failed once before focused/full reruns passed; all logs
  retained. Receipt: `docs/pi-terminal-clipboard-verification.md`.

- [x] Mobile direct chat entry — Pocket session rows offer **Open chat** for
  live Pi sessions; the action selects the saved graphical view and opens/focuses
  that pane full-screen. The focused header exposes **Chat | Terminal** with
  explicit selected state on a separate touch-sized row. Ordinary session
  opening preserves the saved view; other session kinds remain terminal-only.
  App gate: 1218 passed / 1 skipped, typecheck and web build passed (existing
  duplicate-target/chunk-size warnings remain). Mounted tests cover direct-chat
  callback isolation and both view changes. Merged to main and deployed to the
  installed Amber web `/app` bundle; all 11 built files were byte-verified over
  live HTTP. Existing hashed assets were retained for open clients; neither web
  nor session daemon required a restart. Deployment receipts and the prior bundle
  are under `~/worktrees/amber-ide/mobile-chat-release/`. Real-phone layout,
  keyboard focus, and live chat round-trip remain unverified.

- [x] Browser native-input follow-up (2026-09-07) — preserves the Pi GUI
  integration while fixing Retina cursor placement, macOS editing-command
  dispatch and failed semantic-drag cleanup. Combined gates: app 1144 passed/
  1 skipped, Rust 902 passed/2 ignored, Clippy, typecheck, Pi 0.85.1 verifier
  and AppImage build passed. Linux: 40 native cases ×20 runs plus a run on
  the real display. Public Pi tools typed `potatoes` into real Google and
  submitted successfully in a private packaged profile, with an actual
  approval dialog and zero input retries. Mac tests reproduced and verified
  the editing/Retina fixes; final full Mac matrix remains blocked by SSH
  availability. Hardware IME and human approval gestures are not certified.
  Receipt: `.reports/browser-interaction-rollout.md`.

- [x] Slice 0 — daemon spine: pty ownership, ring, proto, state, save/restore,
  socket daemon + `attach`/`ls`/`create`. Proven: restart → sessions restored.
- [x] Slice 1 — full control protocol + multi-client fan-out (folded into 0).
- [x] Slice 2 — Codex supervision (`amber run`/`hook`, resume/continue,
  login-shell resolution).
- [x] Slice 3 — snapshot timer + SIGTERM final snapshot + systemd/launchd boot
  units + `install.sh` + reboot torture doc.
- [x] Slice 4 — subscriber backpressure (flat memory under fast producers);
  static musl / universal release builds. (True ~16 ms output batching landed
  in the gap-fix pass below.)
- [x] Slice 5 — `amber ctl doctor`/`status`/`install`/`snapshot-now`; old tmux
  infra deleted; this constitution rewritten.
- [x] Hardening pass (2026-07-13) — attach SIGWINCH + socket-close/Exit
  teardown (poll loop); per-subscriber backpressure isolation; child-exit
  lifecycle (Exit frames, subscriber close, session reaping); subscription
  release on client disconnect + `Detach`; live-socket steal guard; frame
  length cap; session-name validation; spawn-error child cleanup. `Rename`
  returns an explicit error (unsupported until supervisor rebind exists).
- [x] App Slice 1 — daemon protocol extension: `SessionInfo`,
  `WatchSessions`/`ListSessionsDetailed`/`Sessions`/`SessionsChanged`, watcher
  registry + create/kill/reap broadcast. Spec:
  `docs/superpowers/specs/2026-07-13-amber-ide-app-design.md`.
- [x] App Slices 2–3 — Electron walking skeleton: electron-vite + TS strict +
  React scaffold, byte-compatible `proto.ts`, self-healing daemon boot,
  multiplexed utilityProcess (`connection`/`router`), per-pane MessagePort
  brokered main→preload→renderer, `Pane.tsx` xterm+webgl. **Proven end-to-end on
  a live GUI**: real daemon → utilityProcess → MessagePort → xterm render, and
  keystrokes → daemon → pty, 1× each direction. Plan:
  `docs/superpowers/plans/2026-07-13-amber-ide-app-slices-1-3.md`. (Headless
  proof: `app/test/realDaemon.test.ts`. Env note: kernel 6.17 needs
  `AMBER_NO_SANDBOX=1 AMBER_SOFTWARE_GL=1` — see the design spec / env memory.)
- [x] App Slice 4 — reducer (`store`) + `names`; tabbed multi-pane UI; create/kill.
- [x] App Slice 5 — binary split tree (`layout`) + geometry sidecar
  (`layoutFile`, atomic IO); interactive split/resize/close; persist + restore.
- [x] App Slice 6 — workspace switcher; Codex panes (`kind=Codex`); reconnect
  (auto-backoff, re-subscribe + reattach, banner). **Full IDE surface working on
  a live GUI** (kernel-6.17 box needs `AMBER_SOFTWARE_GL=1 AMBER_NO_SANDBOX=1`).
  Fixes shipped: Codex fresh-start for new sessions; deferred split placement;
  per-pane ResizeObserver; DOM renderer under software GL; layout-load gate.
- [x] App Slice 7 — packaging: electron-builder (AppImage/dmg), bundled `amber`
  resolver. App packaging (`npm run dist` → `app/scripts/dist.sh`) obtains the
  distributable binary by invoking repo-root `scripts/dist.sh` (static-musl on
  Linux / universal on macOS) and bundles THAT artifact — not a host glibc build
  (the Linux path asserts the staged binary is statically linked before
  bundling). **AppImage built with amber bundled.** Packaged
  first-run does a cargo-free install (copies amber to `~/.local/bin/amber` +
  writes the boot unit directly — systemd user unit on Linux, launchd agent on
  macOS — since the ephemeral AppImage mount can't back a boot unit). Running
  the installed app end-to-end on a real Mac (needs the user's normal-hardware
  machine; this box's kernel 6.17 forces the software-GL flags) remains to
  verify.
- [x] Gap-fix pass (2026-07-13) — closed the review gaps: spec §5 raw-attach
  semantics (`raw_client` Attach flag, terminal reset, Codex backlog skip +
  repaint nudge); ~16 ms pty output batching (spec §9); packaged-macOS launchd
  install; app menu "Quit amber daemon" (the only app path that stops it); CLI
  `kill`/`rename` + `amber ctl uninstall` (spec §2/§10; rename still surfaces
  the daemon's unsupported error); `Codex.rs` warns-and-skips wrong-shaped
  user JSON instead of clobbering/panicking; supervisor resume-ladder helpers
  extracted + unit-tested. Still open: renderer component tests (Pane/SplitView
  — deferred with Playwright E2E), aarch64 static build (needs musl-cross
  linker), real-Mac + reboot-torture verification (manual).
- [x] UX pass (2026-07-14) — draggable panels: a grip in each pane's control
  strip drags the whole pane; the cursor is hit-tested against `paneRects`
  (window-listener, mirroring the divider drag), a highlight overlay marks the
  drop zone, edge zones re-split the target (`layout::moveLeaf`) and the center
  zone swaps two panes; `Pane` memoized so drag re-renders don't reconcile
  terminals. Codex user-quit now drops to a shell: a clean exit, exit code 130
  (Codex's raw-mode ^C path), OR death by SIGINT all classify as a user quit in
  `supervisor.rs`, falling through to the shell fallback instead of closing the
  pane (only genuine crashes retry).
  `moveLeaf` + SIGINT classification unit-tested; renderer typechecks and the
  bundle builds. Still open: the live drag gesture + Codex ^C→shell need
  manual verification in the running GUI (renderer-component UI still deferred).
- [x] Attach detach hotkey (2026-07-14) — `amber attach` gains tmux-style
  `Ctrl-b d` detach: a prefix state machine in `run_client` (`Ctrl-b d`
  detaches via the existing `Detach` frame; `Ctrl-b Ctrl-b` sends a literal
  prefix; `Ctrl-b <other>` is dropped), armed state crossing reads.
  `AMBER_PREFIX=C-a` remaps, `--no-prefix` disables (pure-raw escape hatch,
  keeps core rule #4). `amber attach` with no name attaches the newest live
  session — adds a serde-default `SessionInfo.updated` ordering key populated
  by the daemon (app-facing `proto.ts` updated, decode-only). tty-only attach
  banner names the detach key. Pure `resolve_prefix`/`pick_newest`/`scan_prefix`
  unit-tested; verified end-to-end against a live daemon (attach-newest, detach,
  prefix remap, bad-env fallback, `--no-prefix` passthrough, sessions survive).
  Spec: `docs/superpowers/specs/2026-07-14-attach-detach-hotkey-design.md`.
- [x] Attach session indicator + nesting refusal (2026-07-14) — `amber attach`
  gains an OSC 2 terminal title (`amber: <name>`, XTPUSHTITLE/POP; always on
  for a tty, survives alt-screen, no pty-size impact) and a **best-effort**
  bottom status bar: reserves the last row by sizing the child `rows-1` +
  DECSTBM, with an `AltScreenTracker` (bounded CSI state machine, NOT an
  emulator) so the bar never paints over a full-screen TUI; self-heal redraw
  only on init/SIGWINCH/alt-exit (never per-batch — a mid-stream redraw could
  inject into a child's split escape sequence); shown only for `kind==shell`
  sessions (a Codex session is a full-screen TUI already on the alt screen the
  raw client can't observe — drawing there would corrupt it); `--no-status`
  opt-out; teardown runs on all exit paths incl. errors. **Accepted tradeoff:**
  a pty has one shared winsize, so the reserved row shrinks the child for every
  client incl. the GUI, and can flap when both attach (tension with core rules
  #1/#3 — surfaced to the user, who accepted). Also refuses attaching inside an
  amber pane (`AMBER_SESSION`) unless `--force`/`AMBER_ALLOW_NEST=1`. Pure
  `render_status_line`/`AltScreenTracker`/`nest_refusal` unit-tested; real-pty
  verified: bar drawn on shell, **zero draws during alt-screen** (no TUI
  corruption), redraw + scroll-region reset on exit, clean detach, nesting
  refused. `run_client` refactored to break-with-`ClientEnd` + one cleanup
  block. Spec: `docs/superpowers/specs/2026-07-14-attach-status-nesting-design.md`.
- [x] Backlog head-of-line fix (2026-07-15) — **the app's "nothing works" bug**:
  every control gesture (close pane / new tab / split / new pane) silently did
  nothing while terminals still rendered. `Attach` wrote the up-to-2 MiB
  scrollback backlog **inline on the connection's read thread**; since the app
  multiplexes control + all pane data on ONE socket (rule #4), a client slow to
  render a large backlog froze that read thread, so every `Create`/`Kill`/
  `Resize` queued behind the `Attach` went unread (output kept flowing — it
  rides per-attach forwarder threads — which is why panes looked alive). Worsened
  as scrollback grew; intermittent because it depends on socket-buffer
  autotuning + client drain speed. Fix: the forwarder thread replays the backlog,
  so the read thread never blocks on it. Sent as ONE frame (chunking would fire
  `Pane.tsx`'s post-first-message `MOUSE_RESET` mid-replay). Regression test
  `crates/amber/tests/backlog_hol.rs` (asserts daemon state, not a reply — a
  reply would have to be written back to the stuck socket). Verified live: with a
  2 MiB-backlog pane attached, +Pane/+Tab/close all take effect (all three were
  no-ops before). **A running daemon keeps the old code — it must be restarted
  for this fix to take effect.**
- [x] Audit-fix pass (2026-07-16) — full-repo audit, findings fixed. Daemon:
  watcher `SessionsChanged` broadcast made non-blocking (bounded per-watcher
  queue + forwarder thread + 1 s `SO_SNDTIMEO` on the shared writer, laggard
  eviction — same HOL class as the backlog fix; previously one wedged GUI
  client stalled other clients' Create/Kill AND the snapshot timer);
  `restore()` log-and-skips an unrestorable session instead of aborting the
  whole daemon start; `atomic_write` tmp names unique per call (was per-pid);
  stale-session write/resize failures logged. App: utilityProcess crash
  supervision (disconnected banner + capped-backoff relaunch + `childEpoch`
  pane-port re-acquisition); frame-decode errors can no longer kill the
  utilityProcess (destroy socket → reconnect); daemon `Error` frames surface
  in a dismissible banner; pane close no longer optimistically edits the
  layout (one-way flow restored; daemon `Kill`/reap broadcasts prune the
  leaf); `keys.ts` chord parser unit-tested. Infra: GitHub Actions CI
  (clippy `-D warnings` + cargo test + app typecheck + vitest; lint omitted —
  pre-existing ESLint-v9 flat-config gap); `app/scripts/dist.sh` now bundles
  the static-musl (Linux) / universal (macOS) amber with a static-linkage
  assertion (was silently shipping the host glibc build); spec status headers
  corrected; app version synced to 0.0.1. Rust 155 tests + app 79 tests green,
  clippy clean. Still open: live-GUI verification of child-crash recovery;
  first real CI run; untimed `write_all` in `write_frame`/Output forwarders on
  a wedged client (pre-existing, ticket-worthy — apply the watcher-style
  timeout discipline).
- [x] UI/UX pass (2026-07-17) — 10 reviewed tasks (subagent-driven; plan:
  `docs/superpowers/plans/2026-07-17-ui-ux-improvements-plan.md`). App:
  actionable empty/loading states + dead-overlay close; keyboard pane
  navigation (Cmd/Ctrl+Shift+arrows), `CHORD_TABLE` single source + help
  overlay (`?`), aria/focus-ring pass; drag threshold + Escape cancel +
  tokenized drop zones; tab/workspace rename + tab close/drag-reorder
  (sidecar `label`/`tabOrder`); live OSC pane titles + font-size chords
  (sidecar `fontSize`); per-pane scrollback search (`@xterm/addon-search`,
  Cmd/Ctrl+Shift+F); pane zoom (Cmd/Ctrl+Shift+M, zoom keyed `ws:tab`) +
  header context menu (kind-override split, copy cwd); freeze/park a pane
  with a note (sidecar `frozen` map — input blocked + blurred, activity
  suppressed; superseded for Codex panes by the freeze grace below, which
  suspends the child after 30 s). Daemon: `ReportRunState`
  (supervisor fire-and-forget) + `SessionInfo.run_state` → Codex panes show
  Codex/retrying/shell-fallback dots; rate-limited (500 ms) `Activity`
  events on pty output → background-tab activity dots — both ride the
  existing bounded watcher broadcast. Gates: Rust 164 tests + clippy clean,
  app 140 tests + typecheck + bundle green. Still open: live-GUI gesture
  verification (renderer components still test-deferred); running daemon
  needs restart for run-state/activity events.
- [x] Workspace save/load (2026-07-17) — manual save/restore of workspaces to
  portable `.amberws` JSON (structure + scrollback). Spec:
  `docs/superpowers/specs/2026-07-17-workspace-save-load-design.md`. Daemon:
  `DumpBacklog`/`Backlog` control msgs — ring snapshot sent as ONE frame off
  the read thread (Attach-forwarder discipline; ring ≤2 MiB ≪ 64 MiB frame
  cap). App: `workspaceFile.ts` (versioned parse/serialize, placeholder tree
  rewrites — write-clean, shape-guarded), toolbar 💾/📂 + native dialogs
  (atomic write), scope dialog (current/all ws), load dialog (new ws /
  replace current w/ confirm; multi-ws replace = first→current, rest at free
  numbers), name-keyed dump correlation (5 s timeout → empty + straggler
  banner), fresh sessions via `createSession` only (one-way flow; sidecar
  commits after daemon confirms — pending-placement pattern), saved
  scrollback replayed once into xterm at mount via staged ref-map (no Pane
  prop churn). Codex panes load as fresh Codex (no resume; history under
  alt screen). Gates: Rust 167 + clippy clean, app 181 tests + typecheck +
  bundle green. Daemon restart required for DumpBacklog; live-GUI dialog/
  replay verification manual (renderer components test-deferred).

- [x] Desktop install (2026-07-17) — Linux AppImage launcher integration: app
  menu "Install desktop shortcut" (shown only when `$APPIMAGE` set) copies the
  AppImage to stable `~/Applications/amber-ide.AppImage` (self-copy guard),
  installs icon + `.desktop` (`StartupWMClass` for taskbar pin grouping),
  best-effort cache refresh; idempotent = repair/upgrade path. Custom amber
  prompt-glyph icon at `app/build/icon.png` (electron-builder embed) +
  `resources/icon.png` (extraResources, copied at install without extracting
  the AppImage). Pure `desktopInstall.ts` unit-tested (serviceManager split).
  Spec: `docs/superpowers/specs/2026-07-17-desktop-install-button-design.md`.
  Live launcher/pin verification manual (needs packaged AppImage run).

- [x] Browser pane (2026-07-18) — a web-viewer pane kind (`kind:'browser'`):
  an Electron `<webview>` leaf owned entirely by the app-local sidecar, with
  **zero daemon/Rust/protocol changes**. A browser pane has no daemon session
  (spec §2 accepted tradeoff: sidecar-owned only, outside "grouping from names
  alone" — sidecar loss loses it, same class as geometry). Id grammar
  `browser-<ws>-<tab>-<ord>-<id>` (`shared/browserName.ts`); sidecar `browsers`
  map (grouping + URL) on `LayoutFile`; `mergeBrowsers` injects them into
  `groupSessions` output and feeds their ids to `reconcile` as always-live so
  they're never pruned; `SplitView` renders `<Browser>` (webview + URL bar) for
  `kind==='browser'`, hiding terminal-only affordances. Popups + navigation
  policy live in the MAIN process (`setWindowOpenHandler` → system browser via
  `shell.openExternal`; `will-navigate` restricts to http/https/about — Electron
  43 removed the renderer `<webview>` `new-window` event). URL persists on nav
  (debounced sidecar save); reboot survival free via the sidecar; `.amberws`
  save/load routes browser panes to `LoadPlan.browsers` (never `creates`, no
  daemon session). Pure parts TDD'd (browserName/layoutFile/store/workspaceFile
  — 230 app tests + typecheck + bundle green). **Live-verified end-to-end** on
  this box against an isolated private daemon (create → navigate example.com →
  webview renders full-height → app restart → pane restored with its URL → close
  → no phantom). Spec: `docs/superpowers/specs/2026-07-18-browser-pane-design.md`,
  plan: `docs/superpowers/plans/2026-07-18-browser-pane.md`. Renderer components
  (`Browser`/`SplitView`) stay test-deferred (repo pattern).

- [x] Split kind picker + cross-tab/ws pane move (2026-07-19) — **split**: the
  pane header's ⬌/⬍ now open a shell/Codex/browser picker (reuses the ctx-menu
  state, so dismissal/clamping/pruning are shared) instead of silently using the
  toolbar dropdown; the ctx-menu's "Split right…/down…" open the same picker.
  **Move**: drag a pane's ⠿ grip onto a tab header, workspace pill, `+ Tab`, or
  `+ ws` to move it there. Grouping is name-encoded (rule #2), so a daemon pane
  moves by a REAL daemon `Rename` — implemented per
  `docs/superpowers/specs/2026-07-18-cross-tab-move-design.md`:
  `StateStore::rename_session` (moves sessions/Codex/settings/scrollback
  artifacts, rewrites the embedded name, ordered so a crash never leaves a
  half-session), `SessionManager::rename` (re-key under the sessions lock, shell
  renamed IN PLACE keeping its child + scrollback, Codex respawned via
  `restore_one` so its env-bound supervisor `--resume`s the same conversation),
  daemon handler broadcasting `SessionsChanged{added:[to],removed:[from]}` with
  `Created{name}` as the ack (no proto change — the app's decoder throws on
  unknown keys). Spec §3.1 was wrong about the settings file (the hook command is
  `<exe> hook`, no name inside) — it moves unchanged. App: `retargetPane`
  (pure, tested), preload `renameSession` + client router + `proto.ts` `Rename`,
  DOM-hit-tested drop targets with an imperative `.drop-target` highlight (a
  React round-trip per mousemove would reconcile every terminal). Browser panes
  have no daemon session, so they move by a sidecar entry edit (id kept); the
  per-tab `reconcile` prunes the source leaf and appends the target one. Also
  fixed a PRE-EXISTING `claude_supervise` flake (~50%/run: a fork from one test
  thread inherits another's write fd to its fake-Codex script → `ETXTBSY` on
  exec; serialized with a test-file mutex). Gates: Rust 195 tests + clippy clean,
  app 235 tests + typecheck + bundle green. **Live-verified** on an isolated
  private daemon: picker splits each kind, Codex pane moved tab→ws (name
  `amber-1-1-2-…` → `amber-1-2-0-…` → `amber-2-1-0-…`) staying alive, shell moved
  keeping scrollback + accepting input, browser pane moved across tabs; a renamed session survives a daemon restart (restored from the store under the new name).

- [x] `amber web` — phone browser access (2026-07-19) — a mobile web UI for live
  sessions: list → tap → full-screen xterm → type (drives Codex too). Spec:
  `docs/superpowers/specs/2026-07-19-amber-web-mobile-design.md`. It is a daemon
  **client** (rule #1 intact; the daemon still never binds a network interface),
  binding `127.0.0.1` in exactly one place — no flag reaches another interface —
  and fronted by `tailscale serve` for TLS + tailnet-only reach (no in-process
  TLS, no relay, no accounts; that stack stays the collab spec's job). Auth: 32
  random bytes in `<state>/web-token` (0600), carried in the URL **fragment**
  (never sent to the server / logs), POSTed for an `HttpOnly; SameSite=Strict`
  cookie, constant-time compared, failed attempts throttled → 429. Browser
  protocol is its own whitelist — `open`/`close` + raw binary input — mapping
  ONLY onto `Attach`/`Detach`/`Input`; **no browser message can reach
  Create/Kill/Rename/Suspend/Resume/DumpBacklog/Snapshot, and none can reach
  `Resize`** (a pty's winsize is shared with the desktop panes, so a phone-sized
  resize would reflow live work and corrupt a Codex TUI — the front end has no
  fit addon and scales/pans in CSS instead). **As of this writing (2026-07-19)**
  — `Create`/`Kill`/`Rename`/`Suspend`/`Resume`/`DumpBacklog` were widened onto
  this same whitelist by the 2026-07-31 "Remote mosaic" entry below, and
  `Resize` by the 2026-08-01 "Browser pty resize" entry below (bounded, not
  unconditional); `Snapshot`/`ReportRunState` remain unreachable to this day.
  `SessionInfo` gained `cols`/`rows`
  (serde-default, additive) so the phone renders at the session's REAL grid and
  follows it live; `/api/sessions` polls the daemon at 1 s rather than making the
  daemon broadcast on every `Resize` (a divider drag would flood the bounded
  watcher queue and risk evicting the app). Front end is vendored xterm UMD +
  hand-written HTML/CSS/JS embedded with `include_bytes!` (offline, no CDN, no
  bundler) with an on-screen key bar (Esc/Tab/sticky Ctrl/arrows honoring
  `applicationCursorKeysMode`/^C) and touch scrolling (xterm ships none: a
  one-finger vertical drag scrolls the scrollback with flick momentum, and on
  the ALT screen it sends arrow keys instead — a TUI owns its own paging —
  while horizontal drags keep panning the zoomed view). Deviation from spec §8: `/` + assets serve
  WITHOUT a cookie — a fragment token is only readable by JS on the served page,
  so the page must bootstrap first; the boundary is `/api/sessions` + `/ws`.
  Gates: Rust 214 tests ×2 + clippy clean + musl check + no openssl/tokio in the
  tree. **Live-verified** end-to-end on a private daemon: 401 unauth / 401 forged
  cookie / 429 throttle (a good token is refused while throttled), 101 upgrade,
  backlog as exactly ONE binary frame, typing from a 390×844 browser reaching the
  real pty, forbidden control JSON ignored (session alive, geometry untouched),
  key-bar ^C interrupting a `sleep`, and a daemon-side resize to 120×40 followed
  by the phone client without it ever sending a resize. Open: real-phone touch
  behavior over a tailnet (needs the user's device); no server→browser ping, so a
  vanished phone's subscription lingers until the next write times out (10 s);
  behind `tailscale serve` every peer IP is 127.0.0.1, so the auth throttle
  buckets all clients together (a 256-bit token makes brute force moot).

- [x] Editor pane (2026-07-19) — a CodeMirror 6 file editor as a pane kind
  (`kind:'editor'`), with JSON and Markdown specializations. Spec:
  `docs/superpowers/specs/2026-07-19-editor-pane-design.md`. **Zero daemon/Rust/
  protocol change**: like a browser pane it is app-local and sidecar-owned
  (`editors` map + `recentFiles`, id grammar `editor-<ws>-<tab>-<ord>-<id>`), so
  every site that special-cases `browser` had to learn `editor` too — TypeScript
  does NOT catch those (they are runtime `isBrowserName`/`kind==='browser'`
  checks): `newPane`, `+ ws` (its own inline branch — the one that was missed
  first time), `onSplit`, `closePane`, `applyLoad`, `moveTo`, `doSave`'s dump
  filter (now an allowlist), `commitLoad`'s `liveForFix`. Unsaved work is the
  correctness-critical part: dirty dot, debounced draft to
  `<state>/drafts/<paneId>.txt`, draft-restore bar after a restart, a close guard
  (save/discard/cancel, cancel ABORTS), and mtime-conflict detection on save
  (overwrite/reload/save-as, never a silent clobber). All disk access lives in
  main (`editorFiles.ts`: atomic tmp+rename, 8 MiB cap, NUL-byte binary sniff,
  regular-file check, and paneId grammar validation + a drafts-dir containment
  assert — an unvalidated id would be a path-traversal write primitive). JSON:
  lint with real line/col, format/minify/sort-keys, folding, tree panel with
  JSONPath copy + cursor jump. Markdown: outline, editing helpers (bold/italic/
  code/link/list/checkbox/table), and a preview rendered into a **`sandbox=""`
  srcdoc iframe** — markdown can carry scripts and this renderer holds the
  file-write bridge, so the frame is the security boundary (local images are
  inlined as data: URIs by main; remote images are never fetched; split-mode
  scroll sync is therefore NOT possible and was dropped rather than relaxing the
  sandbox). Gates: app 352 tests + typecheck + bundle green (Rust untouched).
  **Live-verified**: create via `+ Pane`/split-picker/`+ ws`, restore-from-sidecar,
  JSON format/sort/tree/lint, dirty→draft→restart→restore→discard, save-to-disk,
  close guard (cancel aborts, discard closes + clears the draft), cross-tab drag
  keeping the paneId (so the draft follows), markdown preview + live update +
  bold + the link input. Three live-only bugs fixed in the pass: app-local panes
  were pruned from the `titles` map on every `Sessions` event (pre-existing for
  browser panes — their OSC title never stuck); an iframe given `srcdoc` while it
  has no layout box is PERMANENTLY inert (later assignments never retry — the
  preview now waits for a non-zero box via ResizeObserver); and a Discard close
  had its draft recreated by the pane's unmount flush (the guard now calls the
  pane's `discardDraft()` first). Still manual: the native open/save-as dialogs
  and the `.amberws` round-trip (unit-tested; a native modal can't be driven
  headlessly). NOTE: `npm install` is required after pulling this — it adds the
  CodeMirror 6 packages + `marked`.

- [x] Wedged-client freeze fix (2026-07-20) — **the daemon froze while idle**,
  twice, taking every session AND the CLI with it; only a manual restart
  recovered it. Root cause (the ticket AGENTS.md had left open since the
  2026-07-16 audit): `write_frame` did an UNTIMED `write_all` to a client. The
  app is the sole subscriber of every pane, so one app connection that stopped
  draining its socket permanently backpressured EVERY pty — and a fresh
  `amber attach` hung too, because the pty reader sits in `deliver_chunk`'s
  all-saturated retry over a pre-join subscriber snapshot and never picks up the
  new subscriber. Fix: `CLIENT_WRITE_TIMEOUT` (8 s — the watcher path's 1 s is
  right for control frames but this socket also carries a multi-MiB backlog
  replay to a renderer) + `set_write_timeout` on the accepted stream + a new
  `write_bounded`. **`SO_SNDTIMEO` alone is NOT enough and `write_all` is the
  trap**: a timed-out unix write that queued part of its buffer returns a SHORT
  COUNT, not an error, so `write_all` loops and restarts the kernel's clock
  (measured: 8.97 s blocked on one 184 KB frame, then success). `write_bounded`
  adds a wall-clock deadline so the bound is exactly one timeout. On timeout the
  client is logged, `shutdown(Both)`, and dropped; the existing cleanup releases
  its subscriptions, which is what un-sticks the pty (the reader's next
  `try_send` sees `Disconnected` and prunes it). Also fixed a LATENT clobber:
  `watchers.rs` reset `set_write_timeout(None)` after every broadcast, which
  would have wiped the connection-level timeout on the first `SessionsChanged`
  and silently defeated the whole fix — it now saves/restores the previous
  value. Lock audit found NO daemon-wide lock-held blocking write (`broadcast`
  is `try_send`-only; `manager` holds `sessions` across disk IO but never socket
  IO; `pty` fan-out writes with both locks released) — the only lock-held client
  write is the per-connection `SharedWriter`, now bounded. Gates: Rust 225 tests
  ×2 + clippy clean. Regression test `crates/amber/tests/wedged_client.rs`
  (verified to FAIL with the fix reverted): a victim that attaches and never
  reads gets dropped, a healthy client keeps getting replies throughout, and a
  third client then sees output produced AFTER the wedge — proving the pty
  resumed.

- [x] Dangling global-hook GC (2026-07-19) — `ensure_global_claude_hook` dedupes
  by exact command string, so every distinct amber binary path installed its OWN
  `SessionStart` entry in `~/.Codex/settings.json`. Dev builds run out of git
  worktrees therefore accumulated entries, and deleting a worktree left Codex
  failing that hook on EVERY session start ("hook error … not found") until the
  user hand-edited the file. Installing now first prunes `<path> hook` entries
  whose `<path>` is an amber binary no longer on disk (narrow match: exactly two
  words, second is `hook`, first basename is `amber`, and the path is missing),
  drops a group emptied by that sweep, and leaves every non-amber hook and every
  still-existing amber binary strictly alone. TDD'd both ways (prunes the
  dangling one + keeps a live one). Rust 223 tests, clippy clean.

- [x] Stable session slots (2026-07-19) — replaces the positional index shipped
  hours earlier: killing a session no longer renumbers the others. Spec:
  `docs/superpowers/specs/2026-07-19-stable-session-slots-design.md`. The daemon
  owns a `slot: u32` per session (`SessionMeta` + `SessionInfo`, both
  `#[serde(default)]` so the wire stays additive), assigned **lowest-free**,
  persisted, surviving a daemon restart and a `Rename`. `amber ls` prints the
  slot and `amber attach <n>` resolves by it (`pick_by_slot`, deliberately with
  NO positional fallback — a fallback would resurrect the ambiguity). The app no
  longer computes a number at all (`sessionIndex` deleted): the slot rides
  `SessionInfo` → `PaneModel` → the header, and a pane whose daemon reports slot
  0/absent shows NO prefix rather than a wrong one. **Allocation dedupes against
  every session the daemon still lists, dead-but-unreaped included** — `ls`, the
  app and `attach` all keep listing a dead session until reap (that's the
  "exited · close pane" overlay), so allocating against live-only would hand its
  number to a new session and print two `#2`s. A slot frees on REMOVAL, not on
  death. Gates: Rust 221 tests ×2 + clippy clean, app 357 tests + typecheck.
  **Live-verified**: headers matched `ls`; killing the middle of three left the
  others at #1/#3 in both CLI and app; a pane left dead-but-listed did NOT have
  its number taken by the next create (it got #3, not the dead #2); slots
  survived a daemon restart; `amber attach 3` typed into the pane whose header
  read `#3`; an unknown slot errors with "no session with slot 9 (see `amber
  ls`)". **A running daemon must be restarted to emit `slot`** — until then the
  app sees 0 and shows no prefix.

- [x] Pane `#index` in the header (2026-07-19) — each daemon pane's title leads
  with its `amber ls` index (`#3 ~/proj · shell`) so a pane can be reached from
  any terminal with `amber attach 3`. The index is derived by mirroring the
  daemon's contract EXACTLY — by-name sort, 1-based, no alive filter (`run_ls`
  in main.rs and `attach::pick_by_index` both sort by name for this reason) — so
  it is positional and renumbers on create/kill just like `ls`. Pure
  `sessionIndex` in `store.ts` (TDD'd) feeds `deriveTab`; app-local panes
  (browser/editor) have no daemon session and so no index. Gates: app 359 tests
  + typecheck. **Live-verified** against a private daemon: headers showed #1/#2/#3
  matching `amber ls`, killing session 1 renumbered both the CLI and the headers
  identically, and `amber attach 2` typed into the pane whose header read `#2`.

- [x] Freeze grace — suspend/resume Codex (2026-07-19, commit 49c3d8c) —
  freezing a **Codex** pane frees its RAM: the app sends `Suspend`
  immediately (the original 30 s `SUSPEND_GRACE_MS` timer was removed
  2026-07-22 at the user's request — freeze means killed now, not eventually,
  which also deleted the restart-inside-the-grace gap);
  `manager.signal_suspend` SIGUSR1s the pane's `amber run`
  supervisor, which kills Codex, reports `run_state:"suspended"` (amber pane
  dot → "suspended (RAM freed)") and idles holding the pty — session record,
  pty and attachments all stay alive. Unfreeze sends `Resume` (SIGUSR2); the
  supervisor resets `escalation`/`prev_id` so the resume ladder re-reads the
  hook-recorded id and relaunches `Codex --resume <id>` — the SAME
  conversation, not a fresh one. The kill is NOT counted against the crash
  budget. Non-Codex/unknown sessions reply `Error`; shell panes freeze
  display-only as before. (2026-07-22) unfreeze after an APP RESTART also
  resumes: the in-memory `suspendedRef` is empty then, so `unfreezePane` falls
  back to the daemon's `run_state === 'suspended'` (rule #1) instead of
  leaving the pane parked forever. Gates: Rust 4 supervisor tests (the
  suspend one now asserts the relaunch argv carries `--resume <recorded-id>` —
  mutation-checked: it fails if the ladder escalates to Fresh) + clippy clean,
  app 389 tests + typecheck. Live Codex round-trip (freeze → real Codex
  killed → unfreeze → same conversation) still manual.

- [x] Adopt + bare `amber` (2026-07-23) — a CLI session and a pane are now the
  same thing from both ends. **Adopt**: the 🧹 Sessions dialog already listed
  sessions no pane can show (a name the grammar rejects belongs to no
  workspace); rows tagged `no pane` gained an **Adopt** button that renames the
  session into the current ws/tab at the next free ord. The rename IS the
  adoption — grouping is name-encoded (rule #2), so the pane lands via
  `SessionsChanged` → `groupSessions` → reconcile, the same path a
  reboot-restored session takes; no sidecar write, no optimistic tree edit, no
  daemon change. **Bare `amber`**: typing `amber` with no subcommand printed
  clap's help; it now does what typing `tmux` does — create a shell session in
  the CURRENT directory and attach to it (`command: Option<Command>` →
  `run_new`). Deliberately not "attach the newest" (that is `amber attach` with
  no name). Named `s<n>`, lowest free, holes reused: the `s` prefix keeps it out
  of `amber attach <n>`'s way, where a bare integer means a SLOT — a session
  literally named `3` would be unreachable by name. `s<n>` is outside the pane
  grammar on purpose, so a CLI session stays a CLI session until the user adopts
  it. Reuses attach's nesting refusal (`AMBER_SESSION` → refuse unless
  `AMBER_ALLOW_NEST=1`), and `create_session`/`connect_daemon` were split out of
  `run_create`/`resolve_target` so the bare path creates silently (a "created"
  line would be scribbled over by the attach decoration) and gets the friendly
  "is the daemon running?" error. Gates: Rust 226 tests + clippy clean, app 389
  tests + typecheck. **Live-verified** on a private daemon: `work` showed `no
  pane` + Adopt → click → daemon renamed it to `amber-1-1-1-<id>` (slot kept),
  pane appeared, and `echo $$` gave a pid 50 s OLDER than the adopt — the child
  was preserved, not respawned; bare `amber` created + attached `s2` in `/tmp`
  with the status bar, `Ctrl-b d` detached clean, killing `s1` made the next
  bare `amber` reuse `s1`, and running it inside a pane was refused by name.
  Codex adoption rides the already-proven cross-tab rename path (not re-tested).
  Also closed a PRE-EXISTING daemon hole the new naming made reachable:
  `SessionManager::create` inserted unconditionally, so a `Create` on a live
  name dropped that session's `Arc` out of the table and orphaned its child —
  two racing bare `amber`s can pick the same `s<n>` off the same listing. Now
  checked under the sessions lock (the loser's freshly spawned child is killed).
  **Known non-parity with tmux:** bare `tmux` starts its server; bare `amber`
  errors when the daemon is down (it is boot-managed, rule #6, so this only
  bites a stopped daemon).

- [x] Grok session kind (2026-07-26) — a second supervised agent: `kind:"grok"`
  is a pane whose pty runs `amber run <name> --kind grok`. Spec:
  `docs/superpowers/specs/2026-07-26-grok-session-kind-design.md`. Much smaller
  than Codex support because grok's id does NOT rotate and amber can ASSIGN it:
  `grok --session-id <uuid>` names a NEW conversation, so there is no
  `SessionStart` hook, no per-session settings file, no global hook, nothing to
  GC. The id is recorded in the SAME `Codex/<name>.json` (rename/kill/adopt
  already move that file — a `grok/` dir would have meant touching both).
  Ladder rules that are not optional: a fresh start ALWAYS mints a new uuid
  (grok errors "Session ID … is already in use", so re-passing the recorded one
  fails instantly and burns the whole retry budget), and `--resume` is only
  handed a UUID-shaped id (its value is OPTIONAL — a blank one silently resumes
  the most recent conversation in the cwd, the hijack `--continue` was avoided
  for). Resume gets **2 attempts** before minting a new conversation, unlike
  Codex's one: measured, a just-killed pane can 404 ("not found locally,
  restoring from remote") on the 200 ms relaunch and resume fine right after.
  The agent is passed on argv, NOT read from the store: `create` spawns the pty
  before persisting metadata, so a supervisor that read `sessions/<name>.json`
  races it — observed live launching **Codex** for a grok pane. Kind-gated
  sites now ask `SessionKind::is_agent()` / `isAgentKind()`: raw-client backlog
  suppression, run-state reporting, suspend/resume, rename respawn, pane/tab
  dots, `.amberws` dump filter (TypeScript catches none of the app ones — same
  runtime-string class as the editor pass). run_state strings stay spelled
  `Codex*` for both agents (they name the phase, not the binary). Scope cuts:
  no global grok hook, no hand-started-grok detection (`resume_as_claude` is
  still Codex-only), and the cleanup dialog's conversation labels read Codex
  transcripts only (a grok row falls back to its cwd). Gates: Rust 245 tests +
  clippy clean, app 393 tests + typecheck + bundle. **Live-verified** on a
  private daemon: minted `--session-id` launch, real turn, `kill -9` → `--resume
  <same id>` with the conversation intact, daemon restart → restored as grok and
  still intact, SIGUSR1/USR2 freeze→unfreeze, `amber rename` respawn; and in the
  **live GUI** (xvfb+CDP): picker → pane with its own blue dot and header
  `#1 grok · grok`, grok TUI rendered, typed prompt answered, OSC title live.
  NOTE: a running daemon must be restarted before it accepts `kind:"grok"`.

- [x] Compat-mode false positive (2026-07-26) — **the "app gets laggy after a
  while" bug**. Measured on the live box: the GPU process was burning **471 %
  CPU while idle** (10 d 11 h of CPU in 22.9 h of wall clock, ~11 cores) with an
  idle RTX 3070 in the machine; the renderer was at 17 % — so it was never a
  React/xterm leak. The app was running SwiftShader. Why: at 03:55:38 an
  X-server/NVIDIA glitch took out all 16 Firefox processes, hung Discord's web
  contents, and killed amber's GPU process (`GPU process exited unexpectedly:
  exit_code=512`). The compat detector's `child-process-gone`/`render-process-gone`
  listeners were registered for the WHOLE session, so it read an unrelated
  desktop-wide event as "this machine has no GPU", wrote the sticky
  `<state>/render-compat` marker and relaunched itself into software GL —
  marker mtime 03:55:39, relaunched pid started 03:55:41, and it stayed there for
  the next 23 hours. The 2026-07-13 signature-expiry fix did NOT cover this: the
  marker was written under the CURRENT kernel+Electron, so it was honoured. Fix:
  the crash listeners are disarmed after `DETECT_WINDOW_MS` (20 s) — the failure
  they exist for (the kernel-6.17 GPU-shm trap) manifests at startup, never at
  hour 20 — and `compatWorthyReason` additionally ignores `oom`/`killed`, which
  say nothing about GL. Verified with an isolated instance (private
  `XDG_STATE_HOME` + `--user-data-dir`, real X11 — xvfb cannot answer this, it has
  no GPU): hardware GL came up, no marker was written, GPU process idled at
  **28 %** vs the stuck app's 471 %. App 397 tests + typecheck green.
  **Trigger identified (not amber's bug):** `systemd-oomd`. At 03:53:56 it killed
  processes in `amber.service` (18.6 G, memory-pressure Avg10 35.05 %); the
  cascade then took Codex Desktop (03:54:43, `Killed`), Firefox's whole scope
  and amber's GPU process (03:55:38). A first pass blamed the user's nightly
  `~/lowpower/night-mode.sh` for arming PCI runtime PM on the GPUs — **wrong**:
  `sudo` logged that script starting at 03:58:55, three minutes AFTER the crash,
  and the RTX 3070's `power/runtime_suspended_time` is `0 ms` over 25.6 h of
  uptime, so it never runtime-suspends at all (X drives it). Amber's job is only
  to not condemn itself when the GPU process dies for reasons of its own.
  **Recovery for an already-stuck machine: `rm $XDG_STATE_HOME/amber-ide/render-compat`
  (default `~/.local/state/amber-ide/render-compat`) and restart the app** — the
  code fix prevents re-entry but cannot un-write an existing marker.

- [x] Pane display env (2026-07-29) — **image paste into a Codex pane did
  nothing**. Codex reads the clipboard ITSELF: on Linux it shells out to
  `xclip -selection clipboard -t TARGETS -o … || wl-paste -l …`, then extracts
  with `xclip -t image/png -o > <tmp>`. Those run inside the pane, so they
  inherit the DAEMON's env — and the daemon is boot-started (`WantedBy=
  default.target` + linger) BEFORE the graphical session imports `DISPLAY` into
  the systemd user manager, so it has no `DISPLAY`/`WAYLAND_DISPLAY`/
  `XAUTHORITY` at all (measured on the live box: every pane child had zero
  display vars). `xclip` then dies with `Can't open display: (null)` into
  Codex's own `2>/dev/null` — a silent no-op, no error anywhere. **Why it
  "sometimes" worked:** the systemd user manager DOES have `DISPLAY=:1` after
  login, so a daemon (re)started during a graphical session — the app's
  "Restart amber daemon", or a hand-started dev daemon — spawns panes that CAN
  reach the clipboard; only the boot-started daemon can't. Fix: `spawn()` sets
  an allowlist (`DISPLAY`/`WAYLAND_DISPLAY`/`XAUTHORITY`) read from
  `systemctl --user show-environment` — same choke point and same class as the
  existing `login_path()`/`TERM` fixes (the daemon's minimal systemd env is not
  the env a pane needs). Read PER SPAWN, never cached: at boot restore the
  manager env is still empty and a cache would freeze that for the daemon's
  life; per-spawn also self-heals after an X restart for later panes. A missing
  key is left UNSET (never `DISPLAY=`, which fails differently and worse); no
  systemd / non-zero exit degrades to today's behaviour; `cfg(target_os =
  "linux")` only (macOS `pbpaste` needs no env from the Aqua-domain launchd
  agent). Shelling out to `systemctl` is deliberate — rule #8 is about linking,
  not invoking, and `login_path()` already shells out to the login shell.
  Gates: Rust 254 tests + clippy clean. **Live-verified** against a private
  daemon started with `env -u DISPLAY -u WAYLAND_DISPLAY -u XAUTHORITY` (the
  boot condition): in-pane `xclip -t TARGETS -o` succeeds with the fix and
  prints `Can't open display: (null)` with it reverted (`$DISPLAY` empty).
  **A running daemon must be restarted to pick this up** — a live pane's env is
  frozen, so `systemctl --user restart amber` (or the app menu item) is the
  immediate mitigation on an already-running machine. Ctrl-Shift-V (amber's own
  paste chord) still pastes TEXT only — an image clipboard is a no-op there;
  plain Ctrl-V is the gesture that works (it forwards `^V` to Codex, which does
  its own clipboard read). Not fixed, upstream: Codex's probe accepts
  jpeg/gif/webp but extraction only tries png then bmp, so a JPEG-only clipboard
  still silently fails.

- [x] Memory audit (2026-07-31) — full-repo leak + allocation audit across the
  daemon/CLI and the app (main, client utilityProcess, renderer). Report:
  `docs/superpowers/specs/2026-07-31-memory-audit.md` (every finding classified
  unbounded-growth / bounded-overshoot / churn, with what was deliberately NOT
  changed and why). Baseline measured on the live box: daemon 106 MB RSS at 19
  sessions, cgroup `memory.current` 15.65 GB — of which ~7 GB is Codex children,
  so **the child processes remain the uncontrolled memory**, as the 2026-07-17
  monitor design said. **Two real leaks, both app-side:** `Router.detach()` had
  ZERO callers, so the client's port map grew for the app's whole life (session
  names are never reused), every entry pinned a live `MessagePortMain`, and
  `reattachAll()` re-`Attach`ed long-dead names on every reconnect — each drawing
  a daemon `Error: no such session` into the red banner — while the daemon kept
  streaming closed panes into portless channels. Wired the close path (Pane
  unmount → preload → main → client → `detach`, which now closes the port);
  `attach` also closes a port it supersedes (one leaked per re-acquire). **Ring
  was not a ring:** a `Vec` + `drain(..overflow)`, so every push at cap memmoved
  the whole ~2 MiB — a cost fixed at ~cap regardless of push size, so worst for
  the trickling panes the daemon spends its life on (measured 256 B pushes:
  49 µs → 0.035 µs, **1498×**; 256 KiB: 11×). It also retained exactly **2.00×**
  cap, which is ~2 MB/session of heap ADDRESS SPACE (`VmData` 148→125 MB at 12
  full rings) — **not** RSS, which moved only ~130 KB/session; an early draft
  claimed RSS and was wrong, and the end-to-end measurement is what caught it.
  Now a true circular buffer (geometric growth `reserve_exact`-clamped to cap, so
  an idle pane still costs nothing, then in-place wrapping). **The snapshot timer
  rewrote every scrollback file every 10 s regardless of change** — 36 MiB cloned
  + 36 MiB written per tick (~3.6 MB/s forever) for idle panes; `Ring::written()`
  now gates it (bytes on disk byte-identical, so reboot survival untouched;
  counter recorded only on a successful write, so a failure retries). Verified
  live: 12/12 files rewritten per idle tick → **0/12**. **App frame decoding was
  O(n²):** `Decoder.feed` reallocated the whole buffer per socket chunk —
  instrumented at **36.70 MB copied to receive one 2.00 MB frame (17.5×)**, on
  the path every pane's output takes; a read cursor + compaction gives 5.94 MB
  (2.97×). Tests pin the two ways that fix could become a different bug (consumed
  bytes must really be reclaimed; the payload must still be COPIED out, never a
  view onto a buffer compaction rewrites). Gates: Rust **264** tests ×3 + clippy
  clean, app **410** tests + typecheck + bundle. **Live-verified** headless
  (xvfb+CDP) against an isolated private daemon — the detach wiring is the risky
  part, so: workspace switch away/back (the gesture that unmounts panes and fires
  `Detach`) restored panes with scrollback and input intact, pane kill pruned
  cleanly, and a daemon restart under the running app reconnected with **no error
  banner**. Deliberately NOT changed (see the report for the reasoning):
  `deliver_chunk`'s per-subscriber copy (the common case is ONE subscriber, and
  it sits on the backpressure invariants); `session_infos()`'s ~2 file reads per
  session under the sessions lock, on every control gesture; the memory monitor's
  full `/proc` walk every 3 s; and **xterm scrollback depth /
  background-terminal eviction — the user's explicit call to leave alone**, since
  no reading was ever taken of the real running app and they trade the defining
  keep-alive behaviour for RSS. Also newly recorded (pre-existing, not a regression): every
  reconnect replays a full backlog into a terminal that already has it, so a
  flappy daemon inflates renderer memory in 2 MiB steps per pane.
  **A running daemon must be restarted to pick up the ring + snapshot changes.**
  **Follow-ups the user then asked for (same pass):** (a) `Activity`/`MemoryStat`
  are buffered and flushed on a 250 ms timer — React 18 batches the dispatches
  inside the timeout, so N events cost ONE render instead of N (lifecycle/Exit/
  Error stay immediate); (b) a re-attach backlog now RESETS the terminal first,
  killing the duplicate-history growth — **the first attempt at this was wrong
  and live-testing caught it**: reusing the `rearmRef` "next message after a
  reconnect" heuristic made the reset land on a LATER frame and blank the pane
  (marker count 2 → 0) because the replay arrives on its own IPC task and beats
  React's reconnect effect. A reset is not safe to fire on a guess the way
  `MOUSE_RESET` was. Fixed by putting the decision where the fact lives: the
  CLIENT sends the Attach, so it tags the first following `Data` frame
  (`{data, backlog:true}`); `Pane` resets only on a tagged frame, and only after
  it has consumed one backlog (so a `.amberws` staged replay is never wiped).
  `rearmRef` deleted. (c) `DumpBacklog` replies on a new BINARY frame tag 2
  instead of `ControlMsg::Backlog`, whose serde form is a JSON numeric array
  (~8 MB of decimal text per 2 MiB ring, both ends, per pane per save);
  `ControlMsg::Backlog` kept as a decode-only path so a new client still reads an
  older daemon. Two tests caught real things here and were fixed, not worked
  around: the connection test used tag 2 as its "unknown tag", and the TS decoder
  lacked Rust's truncated-frame bounds checks — with the new reused read buffer a
  corrupt length prefix would have read past the frame into a garbage session
  name. **Live-verified**: marker count across a daemon restart 2 → 2 (was 2 → 4
  before, 2 → 0 with the broken attempt), `dumpBacklog` returned a real
  `Uint8Array`, MB labels still live, input still reaches the pty, no banner.

- [x] Remote mosaic (2026-07-31) — `amber web` is no longer terminal-only: it
  renders the workspace/tab/split tree, not just a flat session list. Spec:
  `docs/superpowers/specs/2026-07-31-remote-mosaic-web-design.md` (status
  header updated to match this entry). The editor-pane spec's §1 "the phone UI
  stays terminal-only" narrows to "renders no editor/browser panes" — those
  leaves are pruned and their parent split collapses onto the surviving
  sibling, same as a killed session. **No new route**: `GET /api/sessions`
  changed shape from a bare array to `{sessions, layout}`, and `session_json`
  gained `slot` (`SessionInfo.slot`, the same number `amber attach <n>`
  resolves) — one payload, one auth boundary, one poll, both the initial paint
  and every `{t:"sessions"}` push. A second reader of `<state>/ui-layout.json`
  now exists in Rust, read-only (`crates/amber/src/mosaic.rs`): parsed with
  serde (`Node` as an internally-tagged `kind`/`paneId` enum through
  `Box<Node>`), pruned and collapsed server-side so the front end (hand-written
  JS, no bundler, no test runner) only ever draws an already-correct tree —
  `LayoutFile::default()` on a missing/malformed sidecar, matching the
  desktop's own equal-splits fallback (core rule #3). **The prune rule is a
  property of the daemon's session list — "drop any leaf that is not a live
  daemon session" — never a list of known id prefixes ( `browser-*`/
  `editor-*` are pruned by construction, not by name-checking).** So a fourth
  app-local pane kind needs **zero** Rust change here — the one place this
  feature is immune to the runtime-string bug class that bit the editor pass
  (`isBrowserName`/`kind==='browser'` checks TypeScript can't catch). Only a
  new `WsLayout`/`TabLayout` field the mosaic must display, or a change to the
  `Node` shape, would need a matching Rust change; neither has happened in the
  sidecar's history. §3.1's trap: `Hub::on_frame` returns early when the
  session set is unchanged, but a divider drag/tab rename/workspace switch on
  the desktop changes only the sidecar with the session set byte-identical —
  so `HubInner` now caches both the parsed sidecar and the serialized mosaic
  JSON behind a two-field comparison (`layout_dirty`), and the push fires when
  *either* changed. Sidecar IO runs on the 1 s poll thread, never the daemon
  read thread (same discipline as the backlog/watcher fixes). Full parity from
  the browser — Create/Kill/Rename/Suspend/Resume — with **no sidecar write,
  ever**: every gesture is name-encoded (rule #2) and fire-and-forget, routing
  through the daemon so the desktop app's own reconcile draws the result; a
  pending tile covers the gap until the next 1 s push or 3 s, whichever first.
  The browser whitelist now reaches those five message types and **still**
  never reaches `Snapshot`, `DumpBacklog` or `ReportRunState` (superseded
  2026-08-01 for `Resize` — see the "browser pty resize" entry below: it is
  now reachable, validated and bounded, not forbidden). `Suspend`/`Resume` are
  gated to agent sessions both
  client-side (menu doesn't offer them for a shell) and server-side
  (`is_agent`, the real boundary). Behaviour change worth recording:
  `Open`/`Close` now validate against the daemon's **full** listed set
  including dead-but-unreaped sessions, where they previously used an
  alive-only filter — matches the desktop's "exited · close pane" overlay.
  Gates: Rust 289 tests + clippy clean (`--workspace --all-targets -D
  warnings`); **the app's TypeScript suite was NOT run — this pass touches
  zero TypeScript.** **Live-verified** on an isolated private daemon + private
  `amber web` (playwright): a stale editor leaf pruned with its split
  collapsing onto the survivor, a sidecar-unrecorded session appended at the
  documented `dir:"h"`/`ratio:0.66`, `tabOrder` honoured, ws/tab labels
  rendered, no `recentFiles`/`editors` leak into the payload, the real split
  ratio in the DOM (0.65/0.35 from 465px/248px), a **sidecar-only** change
  (label edit, session set untouched) propagating in 0.46 s (the §3.1 trap,
  proven fixed), tap-to-zoom attaching and showing real pty output, `+ pane`
  creating a real session the daemon confirms (`amber ls`), the tile menu's
  close killing it and pruning the tree, "move to tab" renaming a session on
  the real daemon with its id preserved, all four forbidden control messages
  (`resize`/`snapshot`/`dumpbacklog`/`reportrunstate`) forged down the live
  socket refused — geometry unchanged at 80×24, session alive — and the
  sidecar **deleted** outright still producing a name-derived mosaic rather
  than `null` (core rule #3 holding under total sidecar loss). **Not
  verified live:** the agent freeze/unfreeze round trip — no agent binary was
  available in the private instance; Rust-tested only (the suspend/resume
  control-message construction and the `is_agent` gate). **A running `amber
  web` must be restarted to serve the mosaic** (old code still returns the
  bare array). **Still open (two, both cosmetic):** `activeTab` is emitted as
  `0` for a workspace absent from the sidecar even though tabs are 1-based
  (observed live: the front end falls through to the first tab rather than a
  real active one); and sidecar-unknown panes append in lexicographic rather
  than numeric ord order, so `ord>=10` sorts wrong. **Closed by the
  whole-branch review's fix wave** (the review caught what the per-task ones
  structurally could not): `frozen` was parsed, tested and then never emitted
  or rendered, leaving spec §4.1/§6.1 asserting a state dot that did not
  exist — `render()` now emits `frozen` as **names only** (a note is arbitrary
  user text, same argument as `recentFiles`) and a frozen tile carries a
  marker while staying tappable; `parse_pane_name` accepted a leading `+` on
  numeric fields (`str::parse::<u32>` strips it) where the JS
  `^amber-(\d+)-…` regex does not — reachable not just via `amber create
  "amber-+1-2-3-ab"` on the CLI but from the browser via `{"t":"create"}`,
  the actual security-boundary path this function guards
  (`Create.name`/`Rename.to` validation in `web.rs`), now rejected by a
  digits-only `num()` helper; `append_leaf`'s `dir:"h"`/`ratio:0.66` and
  `node_json`'s `dir`/`ratio` keys were asserted only against the
  deserialized `Node`, never the emitted JSON, so deleting them left every
  test green while the mosaic silently degraded to `app.js`'s fallback
  (`n.dir === 'v' ? 'v' : 'h'`, `n.ratio || 0.5` — always-horizontal 50/50, a
  geometry divergence from the desktop, not a renderer break); `on_frame`'s
  `Sessions` arm pushed a layout rendered against the PREVIOUS session set,
  so the phone showed the flat list for ~1 s at every connect; `inner.layout`
  survived daemon loss, so a page loaded in that window got a stale mosaic
  against an empty session list; and a "move to tab N" while already on tab N
  passed server validation and made `manager::rename` kill and respawn a live
  agent for zero layout change.

- [x] Browser pty resize (2026-08-01) — reverses the web-renderer pivot's
  "the browser can never resize a pty" rule (spec
  `docs/superpowers/specs/2026-08-01-amber-ide-as-a-webapp-design.md` §4), on
  the user's explicit decision: their use case is working from the laptop
  *instead of* the desktop, not peeking at a desktop someone is using, so a
  desktop reflow while they're away is an accepted cost — the desktop re-fits
  its own panes on return and a running TUI repaints on the SIGWINCH the
  desktop already triggers on every divider drag. Deletes the workaround the
  old rule forced (`.reports/fix-geometry.md`): the web build no longer pins
  its xterm grid to the pty's cols/rows and shrinks the font to fit
  (`fitFont`, `serverGeomRef`, the `{geom}` port relay, `MIN_FONT_SIZE`, the
  letterboxing container styles) — all deleted rather than layered on.
  **`app/src/renderer/Pane.tsx` is now byte-identical to its pre-workaround
  version**: zero web-specific branching, confirmed with a diff against the
  commit before the workaround landed. The web build takes the exact same
  `FitAddon` path as Electron. `crates/amber/src/web.rs` gains
  `BrowserMsg::Resize` and a `map_browser_msg` arm that constructs
  `ControlMsg::Resize` only for a session the daemon currently lists and only
  for `cols`/`rows` inside `RESIZE_MIN_COLS..=RESIZE_MAX_COLS` /
  `RESIZE_MIN_ROWS..=RESIZE_MAX_ROWS` (10..=1000 / 4..=300 — the floor is
  comfortably below any real split but well above the 1x1 a crushed/
  backgrounded browser window could otherwise send, which would SIGWINCH a
  full-screen program into repainting garbage and corrupt the desktop's
  layout on return; the ceiling only rejects a broken/hostile client).
  `app/src/web/amber.ts`'s `PaneLink` forwards `Pane.tsx`'s
  `{resize:{cols,rows}}` port message as `{"t":"resize",...}` on the pane's
  own socket, debounced 300 ms to match `main.tsx`'s existing layout-write
  debounce ("only the settled size matters" — reused rather than a second
  policy) so a divider drag doesn't fire one over the wire per animation
  frame. The tests that used to assert `Resize` was categorically
  unreachable were converted, not deleted, to assert the new guarantee
  (reachable only via the validated arm, only within bounds; `Snapshot`/
  `ReportRunState` still categorically unreachable). Gates: Rust 315 tests +
  clippy clean, app 449 tests + typecheck + `build:web` green. **Live-verified**
  full report: `.reports/web-resize.md`.

- [x] Codex session kind (2026-08-10) — a third supervised agent: `kind:"codex"`
  is a pane whose pty runs `amber run <name> --kind codex`. Spec:
  `docs/superpowers/specs/2026-08-10-codex-session-kind-design.md`. Codex-shaped
  (not Grok-shaped): Codex cannot assign a session id on create, so amber
  installs a global SessionStart hook in `$CODEX_HOME/hooks.json` (default
  `~/.codex/hooks.json`) that runs `amber hook` and records into the SAME
  `Codex/<name>.json` store. Fresh: `codex --dangerously-bypass-approvals-and-sandbox
  --dangerously-bypass-hook-trust`; resume: `codex resume <id> …`. Never
  `resume --last`. Kind-gated sites use `SessionKind::is_agent()` /
  `isAgentKind()` (codex included). Run-state vocabulary stays `Codex*`.
  Doctor records optional `codex_path`. App picker/dots/web create kinds extended.
  Scope cuts: no hand-started-codex detection, no filesystem session scan, no
  permission UI. Gates: Rust unit + clippy clean, app tests + typecheck green.
  **A running daemon must be restarted to accept `kind:"codex"`.** Fake-Codex
  integration covers fresh launch → real `amber hook` ID capture → crash →
  exact-ID resume, including both bypass flags and the never-`--last` invariant.
  Renderer tests cover exact string IDs, shell quoting, control-byte rejection,
  and the interactive picker. `$Codex-handoff <id>` is installed as a
  user-level Codex skill; fake-Codex tests cover its safe, non-persistent
  handoff command and installer ownership guards. Full Rust/app gates are green.
  A real installed-Codex create/kill/resume smoke remains manual because
  isolated Amber state does not isolate Codex authentication and conversation
  storage.

- [x] Memory containment + guardian (2026-08-13) — Linux implementation,
  review, soak, and production rollout are complete. Linux uses delegated
  cgroup-v2 slot leaves to isolate the daemon, supervisors, workloads, and
  descendants;
  `MemoryHigh=50%` and per-session `memory.high` are soft boundaries with no
  default `MemoryMax`. The daemon snapshots before parking only old recorded
  agent sessions, preserves manual suspension, and resumes memory-origin panes
  on real terminal focus/input. macOS keeps RSS-based guardian parking without
  cgroup throttling. Automated evidence: Rust 486 tests passed twice; app 481
  passed with one intentional skip; warnings-as-errors clippy,
  typecheck, bundle, systemd-unit, and lockfile gates passed. Rustfmt 1.9 still
  reports repository-wide pre-existing formatting differences, so the full
  automatic gate is not green. Private Linux proof under a 512 MiB transient
  service confirmed slot placement, reclaim without OOM, exact-id resume,
  manual-focus protection, rename/kill/restart persistence, and usable
  nondelegated fallback. A 1,820-second pressure soak completed 180/180 live
  service and CLI samples with stable tasks and zero OOM events. Production Linux
  rollout restored all six sessions, placed daemon/supervisor/workload processes
  in their delegated leaves, launched the new AppImage, and reduced Amber from a
  10.7 GiB pre-upgrade peak to about 1.4 GiB with zero cgroup OOM events. This
  host keeps a dual-mode memory split on the 32 GiB box: Codex-off default
  is Amber `MemoryHigh=20G` inside `app.slice` 24G/26G; when ChatGPT/Codex
  desktop is running, `amber-codex-mem-balance` live-lowers Amber to 10G
  (4G `MemoryLow`) and `app.slice` to 12G/14G so highs stay ≈ RAM
  (Codex 14 + app 12 + session 5) and Codex keeps its 8G protected floor.
  **Still open:**
  real-Mac verification, live mobile/banner gestures, and repository-wide
  formatting cleanup.

- [x] Optional Pi graphical pane (2026-09-02) — approved narrow exception to
  the generic AI-chat exclusion. A persisted per-session `Terminal | Chat`
  presentation toggle keeps the existing supervised Pi process and PTY alive,
  while Amber's owned Pi extension emits bounded semantic snapshots/events over
  the local daemon socket using only public Pi APIs. New controls are explicitly
  capability-gated (`WatchPiEvents`), daemon/web/client queues remain bounded,
  desktop uses dedicated MessagePorts, and authenticated `amber web` exposes a
  semantic-only mobile WebSocket mode that never attaches or resizes the PTY.
  The React view safely renders text/Markdown structure, thinking and tool
  details, streaming replacement, model/thinking/context status, prompt
  delivery, Stop, reconnect snapshots, and a terminal handoff for extension UI
  prompts. Terminal remains the absent/default sidecar value. Design and plan:
  `docs/superpowers/specs/2026-09-02-pi-gui-pane-design.md` and
  `docs/superpowers/plans/2026-09-02-pi-gui-pane.md`. Release gates verified
  2026-09-03: workspace Rust tests 823 passed / 0 failed / 1 ignored, clippy
  warnings-as-errors passed, and the app suite 760 passed / 1 skipped across
  61 passed / 1 skipped files with typecheck, desktop build, and web build
  green. The generated hook was typechecked against Pi API 0.84.4; private
  `/tmp/amber-pi-gui-live` semantic smoke proved registration, snapshot,
  safe thinking command, reconnect snapshot, no binary PTY delivery in GUI
  mode, and terminal fallback bytes, with one supervised Pi child. No
  production daemon/state was touched. Remaining manual checks are real-device
  phone touch behavior and a user-facing installed-Pi prompt/toggle smoke;
  repository-wide rustfmt remains pre-existing drift.

- [x] Final Pi attachment lifecycle repairs (2026-09-08) — bounded P2 follow-up
  for the reviewed whole-feature scope (mobile Chat/Terminal toggle, bounded
  uploads/image paste, subagent controls with read-only child details, tool
  snapshots/drafts, and browser fit/mobile/rotation behavior). At the mounted
  `PiPane`/`PiComposer` seam: picker, drop, and paste additions
  are rejected while an upload is active, including same-turn events guarded by
  the live operation controller; completed-upload cache keys are pruned when
  files are removed or replaced, with no server-side artifact deletion. The
  focused mounted regressions and cache unit test pass; the full app gate is
  1199 passed / 1 skipped, typecheck and desktop/web builds pass. No Rust was
  changed or rerun here; the last full Rust gate remains 906 passed / 2 ignored
  with clippy clean. Evidence receipt:
  `docs/superpowers/specs/2026-09-08-pi-chat-upgrades-verification.md`.
  This is tested worktree state only: unmerged and not deployed, with no
  production-complete claim. Private fixture limitations and inherited coarse
  mobile, file-hash/image, semantic-socket-loss, and viewport evidence are
  listed in the receipt; live provider/package, real-device, IME, macOS, and
  production-state checks remain uncertified.

- [x] Live Pi promotion on a validated hook (2026-09-10) — **the "I start Pi
  in an Amber pane and it still says shell" bug**. The shell→`kind:"pi"`
  detector existed only in `normalize_restored_meta`, which runs at daemon
  STARTUP, so a hand-started `pi` in a shell pane stayed `shell` in the header,
  `amber ls` and the Chat toggle until the daemon next restarted even though the
  hook had recorded a valid, source-tagged Pi conversation.
  `SessionManager::record_pi_hook`'s `start` branch now promotes the LIVE
  `Shell` session to `SessionKind::Pi` and persists it (clearing a stale
  `resume_as_claude`); the daemon's existing post-hook `SessionsChanged`
  broadcast updates every client. No new validation was added: the hook already
  passed primary-process, start-time, cwd, session-file and id checks before
  this point, so a nested/unrelated Pi still cannot reach it. Reproduced first
  (the fixture assertion failed pre-fix), then `cargo test --workspace` all
  green, `cargo clippy -p amber --lib --bins -- -D warnings` clean, and a live
  private daemon with the REAL `pi` binary turned a `shell` pane into `pi` with
  no restart. Release binary built from the working tree (preserving the
  in-progress browser-host work) and installed to `~/.local/bin/amber`;
  fixture re-run against the installed artifact passes. **Not restarted** — the
  running daemon (MainPID 4026874) keeps its old deleted inode; the next restart
  uses the new binary. Backup sha256 `f4666f12…` at
  `~/recovery/amber-ide/amber.before-pi-live-promotion-20260910T225853`;
  installed sha256 `6b710df7…`. Caveat: a packaged AppImage installs its OWN
  bundled (older) amber over `~/.local/bin/amber` when it launches while the
  daemon is DOWN; the AppImage has not been rebuilt, so that path would revert
  this fix. Legacy untagged id-only Pi recordings (no `session_file`) are
  deliberately still not migrated.

- [x] Prompt enhancement via the model router (2026-09-11) — toolbar
  "enhance" button + command-palette entry open a modal: rough prompt in,
  rewrite out through the router's `auto` alias, editable output, Enhance-again
  iteration, Copy, and Insert into a live Pi composer draft. New `amber ctl
  router complete` subcommand POSTs to `/v1/chat/completions` after reading the
  0600 router token itself, so the Bearer token never enters Node or an IPC
  trace; the `router:enhance` IPC + preload bridge mirror the slot-editing
  posture (fail-fast shared validation, parse-never-throw). Insert writes the
  draft store and broadcasts `amber:pi-draft-set`, which a mounted PiPane
  applies; unmounted panes pick it up on mount. The browser build answers a
  clear needs-desktop error (no new web endpoint, no token exposure). Gates:
  app 1261 passed / 1 skipped (full suite), Rust `router_ops` 6/6 + `amber`
  binary build green, clippy clean except a pre-existing doubled `#[test]` in
  untouched `browser_ops.rs`; typecheck clean except the two pre-existing
  browser-host files. A full-workspace Rust run is currently blocked by a
  concurrent in-tree `SessionKind::Muse` addition (amber-core E0063, unrelated
  files). Live router round-trip still manual (needs provider keys + a running
  router). Follow-up if Muse panes gain a composer: they are not insert targets
  today (targets are `kind === 'pi'`). Deployed 2026-09-11 (commits `2b0e77b`
  + `0c2cb7e`): `~/.local/bin/amber` → `ae0cc1e8…` (backup under
  `~/recovery/amber-ide/`) and `~/Applications/amber-ide.AppImage` →
  `81e04d0c…` (backup + full receipts in
  `~/worktrees/amber-ide/enhance-deploy/`), nothing restarted — the daemon
  and the app pick it up on their next restarts. The AppImage carries a
  surgical 4-file ASAR patch (707 files compared, rest identical) plus a
  refreshed static bundled `amber` (the packaged app shells to the bundle,
  so that refresh is what makes the feature work); the tree's newer
  attach-replay/Muse-kind/browser-host deltas were deliberately excluded.
  Private packaged smoke 5/5 incl. the modal's honest router-down error,
  which proves the full bridge→main→bundled-CLI chain. Receipt:
  `docs/prompt-enhance-deployment.md`. Still manual: a live provider
  round-trip, the actual restart, and the stale `/app` web bundle.

- [x] Muse session kind (2026-09-11) — a seventh supervised agent:
  `kind:"muse"` panes run `amber run <name>`, which supervises `muse --yolo`
  fresh and `muse resume <uuid> --yolo` on relaunch (the exact resume form the
  request asked for). Muse is Claude-shaped, not Grok-shaped: the TUI rejects
  `--session-id` and offers no hook, so the id is DISCOVERED from Muse's own
  session store (`muse.rs`: pid-set × cwd binding against the pane's Muse
  descendants — no newest-for-cwd fallback, which would steal a sibling pane's
  conversation; recordings reuse `claude/<name>.json` tagged `agent_kind:
  "muse"`). Process detection is prefix-based (`muse` launcher + versioned
  `muse-bin-*`) via a predicate procinfo walk. Hand-started `muse` promotes
  across reboots exactly like claude (`resume_as_muse` + hysteresis on its own
  streak map + restore-time Shell→Muse normalization; direct normalize unit
  tests, no-spawn). Spec:
  `docs/superpowers/specs/2026-09-11-muse-session-kind-design.md`. Gates: Rust
  563 lib + full workspace green (clippy clean except the pre-existing doubled
  `#[test]` in untracked `browser_ops.rs`), app 1270 passed / 1 skipped +
  typecheck. Live-verified on an isolated private daemon: fresh pane → UUID
  recorded; `kill -9` → `resume <same-id>` with the session log continuing
  under that id (3 pids, 1 conversation, across a daemon restart too);
  hand-started muse in a shell → flag + recording → restart promotes to muse
  resuming that id; rename moves the recording; doctor resolves muse. KNOWN
  LIMITATION (measured, upstream muse 1.1.1 behavior, tmux behaves the same):
  a detached TUI whose terminal never answers its DA/CPR queries exits 0 after
  ~6 s, so a muse pane with nobody attached falls back to shell (id retained,
  next supervised start resumes) instead of staying warm — not worked around
  daemon-side (that would be a second emulator, core rule #4). Live GUI
  picker→pane gesture remains manual. (Note: the 2026-09-11 prompt-enhancement
  entry's "concurrent SessionKind::Muse" blockage is this work, now complete —
  no competing variant exists in the tree.)

- [x] Manual suspension protection (2026-11-07) — a per-pane **Protect** toggle
  next to Freeze: the daemon persists `protected` in the session record
  (`SessionMeta`/`SessionInfo`, serde-defaulted), the memory + host-pressure
  guardians skip protected sessions (candidates carry the flag; the automatic
  `suspend_for_*` path refuses with "protected"), and a manual `Suspend`
  still parks a protected pane. Surfaces: pane context-menu Protect/Unprotect
  + header `Protected` badge, resource-manager Protect/Unprotect + tag,
  sessions-dialog Protect/Unprotect, `amber protect`/`unprotect` (ls shows
  `(protected)`), web `set-protected` (same whitelist class as suspend).
  Protection survives rename and daemon restart. Gates: Rust lib 614 passed,
  socket 31, core 138; app 1335 passed / 1 skipped; typecheck clean except the
  pre-existing browser-host WIP errors. Live-verified on an isolated private
  daemon (protect → `(protected)` → rename keeps it → restart keeps it;
  missing name errors). **Deployed 2026-11-07**: static musl daemon installed
  to `~/.local/bin/amber` + daemon restarted (all 30 sessions restored),
  fresh AppImage installed to `~/Applications/amber-ide.AppImage` (relaunch
  the app to pick it up), fresh `/app` web bundle installed to
  `~/.local/state/amber-ide/web/` (hard-refresh the page — the old bundle has
  no Protect button). Root cause of the first deploy attempt failing: the
  deploy script ran in the pane tree, so `systemctl stop` SIGTERMed the script
  itself before `start` — daemon sat inactive until a manual start. The
  follow-ups ran fully detached (`setsid`), and a `pipefail` + `grep -q`
  SIGPIPE trap in the script's preflight was fixed (sink to file, then grep).
  **Follow-up same night (web gap)**: the production web UI is served by
  `amber-web.service`, which ran the pre-protect `amber-web-bin` (Oct 19)
  whose session payload hand-builds fields WITHOUT `protected` — so the new
  buttons rendered but every row read unprotected. Fixed `session_json` to
  emit `protected` (unit-tested), rebuilt the static binary, repointed the
  unit at `%h/.local/bin/amber web --port 7717` (same port, token, daemon
  socket — tailscale/LAN proxy untouched), and restarted only that service:
  production `/api/sessions` now carries `protected`. Verified end-to-end on
  an isolated stack with headless Chrome: resource manager shows
  Protect/Unprotect + PROTECTED tag, a real UI Protect click flips the daemon
  to `(protected)`, 60fps with zero jank. The AppImage is being rebuilt again
  so its bundled `resources/bin/amber` also carries the fix (desktop itself
  reads full SessionInfo over the socket and never needed it).

- portable-pty: drop the local `slave` after `spawn_command` so the reader sees
  EOF on child exit; keep `master` alive; the reader is a **blocking**
  `std::io::Read` (dedicated thread); `take_writer()` is one-shot;
  `clone_killer()` for out-of-band kill.
- A TUI (Codex) respawned **detached at boot** must get a real pty size (never
  0×0) and the reader must drain even with zero subscribers — else it can exit.
  This is the failure mode that plausibly broke the old tmux relaunch.
- Subscriber queues are **bounded** — when ALL subscribers are saturated the
  pty is backpressured (flat memory); a lone laggard among healthy subscribers
  is disconnected after a bounded grace instead of freezing the session. Bytes
  are never skipped for a live subscriber.
- Restored pane cwds fall back to `$HOME` if the dir no longer exists — keep
  torture dirs out of `/tmp` (wiped at boot).
- The per-connection **read thread must never do an unbounded blocking write to
  the client**. Control and pane data share one socket, so anything it blocks on
  stalls every control frame behind it — the client goes on rendering while every
  gesture dies silently. Big writes (backlog) belong on the forwarder thread.
  Symptom shape to recognise: output fine, control dead, worse over time.
- Socket-buffer autotuning makes this class of bug **intermittent** — the same
  2 MiB write blocks or doesn't depending on the host and the client's drain
  speed. Never conclude "not reproducible" from one green run; assert on daemon
  state, and force the block (undrained client + a ring filled to its cap).
- `PtySession` must stay `Send + Sync` (all fields mutex/atomic-guarded) — the
  daemon shares it across connection threads.

## Working agreements

- **TDD**: write the failing test first, watch it fail, then minimal code.
  Unit-test the pure parts (ring, proto, state, Codex argv/hook); integration
  tests for the daemon/supervisor use fake stubs, not mocks.
- Work in a git worktree; conventional commits at each milestone; keep
  `cargo clippy --workspace --all-targets` clean.
- If anything conflicts with these core rules, **stop and ask** instead of
  deviating.
