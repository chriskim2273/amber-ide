# Project: Persistent Terminal Workspace

An Electron terminal workspace app (Warp/iTerm2-style) for **macOS, Linux, and Windows**
whose defining feature is total session persistence: every pane, tab,
workspace, and running Claude Code conversation survives app crashes AND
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
   (`portable-pty`, using ConPTY on Windows). One long-lived
   daemon; the app is a **disposable client** holding zero authoritative state.
   Any client (the app, or the `amber attach` CLI) connects over the daemon's
   platform-local transport: a Unix socket on macOS/Linux and a current-user
   named pipe on Windows.
2. **Every app pane is its own daemon session** — one pty running exactly one
   process (`$SHELL`, or `amber run <name>` which supervises `claude`). Tabs and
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
7. **Claude is supervised, resumed precisely.** A `claude` session's pty runs
   `amber run <name>`, which loops `claude --dangerously-skip-permissions
   --resume <recorded-id>` (falling back to a fresh start; on a user quit —
   Ctrl-C / clean exit — or after bounded retries on crashes it drops to a
   shell so a pane never silently dies). An agent killed for lack of memory
   resumes the same conversation; that doesn't count as a crash. The recorded id comes from a
   generated per-session `SessionStart` hook (`amber hook`) that rewrites it on
   every fire (ids rotate on resume/clear/compaction). Claude is resolved via
   the **login shell** and cached in config — never the daemon's own PATH (the
   original bug).
8. **Languages:** **Rust** for the daemon and all infra binaries (one
   dependency-free `amber` binary, static musl on Linux / universal on macOS /
   native MSVC on Windows);
   **TypeScript strict** for the Electron app. No native Node addons.

## Out of scope — do not build

Floating/overlapping panes; multiplexing inside a session (every session stays
one pty running one process); SSH
connection manager; AI chat UI; themes/settings beyond minimal.

## Stack

- **Daemon/CLI:** Rust, Cargo workspace (`amber-core` lib + `amber` bin),
  `portable-pty`, `clap`, `nix`, `signal-hook`. No external runtime deps.
- **App:** Electron (current stable) + electron-vite, TypeScript strict, React
  (chrome only), xterm.js + webgl addon, vitest.
- **Protocol:** length-prefixed binary frames over platform-local IPC (Unix
  sockets / Windows named pipes; `amber-core::proto`) — control messages
  (serde) + raw `Data` frames.

## Repo layout

- `crates/amber-core/` — `ring` (scrollback), `proto` (wire codec), `state`
  (atomic store + config). Pure/testable.
- `crates/amber/` — `pty` (owned child + fan-out), `manager` (save/restore),
  `daemon` (socket server), `attach` (raw-mode client), `claude` + `supervisor`
  (resume/continue supervision), `main` (CLI).
- `infra/daemon/` — systemd user unit, launchd agent, `install.sh`, reboot
  torture-test doc.
- `scripts/dist.sh` — static/universal release builds.
- `docs/superpowers/specs/` — the design spec.

## Build status

- [x] Leftovers of eleven old worktrees (2027-01-02, in place on Linux, active after the next restart) — three faults that only those worktrees had noted. **An agent started by the pane's agent** in the same folder (`codex exec`, `claude -p`) fires the same global hook and replaced the pane's conversation id, so after a restart the pane resumed the wrong conversation or none. `amber hook` now looks at its parents and refuses when a second agent stands between it and the pane (`pty::started_by_another_agent`; the pane ends at the first process named `amber`). An agent directly below one of the same kind still counts as one, because a launcher looks the same. **OpenCode started by hand** in a shell pane came back as a bare shell; `resume_as_opencode` now restores it like Claude and Codex. A hand-started Grok still does: it records no id. **Without `XDG_RUNTIME_DIR`** (SSH, agent shells) the CLI and the app looked in the state folder and got "Connection refused" although the daemon ran. They now also try `/run/user/<uid>`, **only for the account's own state folder**: a test run with its own `HOME` or `XDG_STATE_HOME` must never reach the live daemon. The rule exists twice, in `platform::login_socket` and `resolveSocketPath`. Everything else in the worktrees was already in main, mostly in a later form. Built from `3756c3e` and put in place without a restart: static `amber` `48cd0455…`, AppImage `8825276f…`. The hook and the CLI use it already; **OpenCode is restored only once the daemon has restarted**, and the app changes with its next start. This daemon also brings the agent settings fix below. `amber-web-bin` and `amber-router` are unchanged, so the router's `retry-after` fix is still not installed. Rehearsed in a sandbox: new panes, hooks and freezing work with the old daemon and the new file, and both versions restore a copy of all 56 panes identically. Backups and undo: `~/recovery/amber-ide/next-restart-20270102T064705Z/`.

- [x] Two ways past the web login closed; a huge `retry-after` no longer breaks the router (2027-01-01; web part released on Linux 2027-01-02, router part not) — **Anyone on the local network could open terminals without logging in** when `amber-web-lan-proxy` runs (port 7718): it drops Tailscale's headers by name, but `amber web` trimmed Unicode spaces off header names, so `U+0085` in front of a name hid it from the proxy and not from the login. Both now refuse a header name that isn't a plain RFC 9110 one; **never repair a header name**, and either fix alone is enough. The second way: `amber web` treats a loopback request with Tailscale's headers as logged in. It never looked at `Host`, so a web page whose own name was pointed at 127.0.0.1 could send those headers and read sessions, the layout and the router's provider keys (terminals stayed closed). `serve_identity_ok` now also needs `Host` to be the same `*.ts.net` name as `X-Forwarded-Host`; **`Host` is the only one of these headers that a page can't set**. Tailscale Serve passes on the browser's `Host` (read in its source: 1.80, 1.90 and the installed 1.104.5), **except to a `unix:` target**. In the router, a 429 whose `retry-after` no clock can hold crashed the request under the health lock, and every chat and `/stats` after it, until a reload; it now counts as a missing one (`KeyHealth::cool_down`). Live in a sandbox, installed version against this one: terminals opened through the proxy with disguised names, now the connection is closed, and a phone with its link still gets in; in real Chrome the page got 200, now 401. Gates: Rust 1463 tests, clippy, the LAN proxy tests. Released 2027-01-02 from `f5f3ddf`: `amber-web-bin` `66b7c3e8…` and `amber-web-lan-proxy.py` `34b45b31…`; the daemon, the router and the web bundle are unchanged. Only those two services were restarted. Both ways in answered 200 before and are refused since; the login through the real Tailscale Serve still works, `verify-web-release.sh` passed. Backups and `restart.log`: `~/recovery/amber-ide/web-login-fix-20270102T110143Z/` and `web-lan-proxy-fix-20270102T104941Z/`. **A web release from a commit without this fix opens both again.** **Not verified:** the DNS step of such an attack, macOS and Windows. **Known, not fixed:** a stream that starts with a byte order mark ends without a try at the next provider.

- [x] Agent settings files are never lost (2027-01-01, not released) — Amber adds its hook to `~/.claude/settings.json` and marks folders as trusted in `~/.claude.json` and `~/.codex/config.toml`. A Claude settings file that wasn't valid JSON (a comment or a trailing comma is enough) was replaced by one that held only Amber's hook, and a Codex config that wasn't UTF-8 by one that held only the trusted folder. Rewriting also widened a private file to the umask and turned a symlink into a regular file. Now only a missing file counts as empty (for Claude settings also a blank one); anything else that can't be read is left alone with a message. `codex::replace_user_config` keeps the mode and the symlink; **use it for every file that belongs to the user**. Gates: Rust 1457 tests, clippy. Live in a sandbox with fake agents: the old build showed all three faults, the new one none, and ordinary files still get the hook and the trust entry. **Not verified:** macOS and Windows.

- [x] Task manager for panes and processes (2026-12-24, released on Linux) — replaces the resource manager in the app, `amber web` and the phone, and adds `amber top` and a task list on the simple web page. It shows CPU, memory, a five-minute history and the processes of each pane (tree, ports, folder, age, "left behind"), with search, filters, sorting and grouping by tab. A process, or it and everything it started, can be interrupted, paused, continued, ended or force-ended; panes keep freeze, protect, limit and close. The daemon answers `GetTasks` and `TaskAction` only when a client asks (`tasks` capability), never broadcasts them, and accepts an action only for a process that is in that pane now with the same start time (`pidfd`). Program and script names only, never arguments. An agent that is ended on purpose resumes the same conversation: the daemon announces it to `amber run` with `SIGURG`, otherwise it would count as a crash. **Three copies of the question wording** (`taskManager.ts`, `top.rs`, `assets/app.js`) must stay the same; `simplePage.test.ts` compares the page with the app. On a phone every dialog is one step of the Back gesture, owned by `backLevels.ts`; **don't push a history entry inside `popstate`**, Chrome skips entries that were added without a tap. Spec: `docs/superpowers/specs/2026-12-24-task-manager-design.md`. Evidence and gates: `.reports/task-manager/report.md`. Found on the way: the released memory guard skips a job whose name is cut in the middle of a character (fixed here); on phones, Back left Amber from the memory limit, close and title dialogs (fixed here); the accept loop ended the daemon, and with it every session, when no thread could be started (fixed here). A shell takes the terminal back when its command is paused, so after Continue the daemon's answer may say "Type fg in the pane". **A running daemon must be restarted to show CPU and processes**; until then the window says so and shows the old figures. Released 2026-12-24 from `34e9e26`: static `amber` `fabbf56d…` (daemon, CLI and `amber-web-bin`), AppImage `b0aeff4a…`, web bundle; the router binary is unchanged. The detached runner was rehearsed first, both passing and rolling back; it, the backups and `restart.log` are in `~/recovery/amber-ide/task-manager-20261224T184619Z/`. All 48 panes came back with the same conversations, `verify-web-release.sh` passed, and 38 hours later the daemon had neither crashed nor restarted. The live phone view and the simple page listed all 50 panes without resizing one. **Load-sensitive tests:** three lib tests (`collect_cached_*`, `suspend_refuses_while_input_queued…`) and `resume_attach` fail now and then while something else compiles, on older builds of main as well; rerun them alone before suspecting a change. **Fixed afterwards (2026-12-26, not released):** `amber-web` kept one dead child per start of the desktop app (147 after five hours), because `spawn_registered` never waited for it. Text printed by shell startup files ended up in the saved agent paths and in every pane's `PATH`; ask a login shell only through `platform::ask_shell`, which reads the line after its own marker. **Not verified:** a real phone, macOS and Windows beyond compiling (Windows still needs the known fix in `layout_cas.rs`).

- [x] Pane memory limits and emergency pause (2026-12-24, released on Linux) — a runaway job in one pane froze the machine twice on December 24, and `systemd-oomd` then killed the amber window and GNOME Shell. The soft limits (`MemoryHigh=50%`, `session_high_mb`) only slowed the job down and stalled everything. On Linux every pane now has a hard limit (`memory.max` on its workload, a quarter of RAM, one eighth of that as swap; `amber limit`, "Memory limit…"). The daemon raises `oom_score_adj` on a pane's jobs so Linux stops a job and not the agent, and says which one. An agent that is killed anyway resumes the same conversation, and that isn't counted as a crash. Below 8% free memory the fastest-growing pane is paused with `cgroup.freeze` and offers Continue, Stop biggest job and, for agents, Freeze, on the desktop and the phone; it resumes by itself above 25%. `amber ctl thaw-all` works without the daemon. Since 2026-12-31 a protected pane is never paused, and protecting a paused pane resumes it; only its hard limit still stops it (daemon and CLI release, outcome in `~/recovery/amber-ide/protect-memory-pause-20270101T022053Z/restart.log`). Memory use per pane is recorded for two weeks in `<state>/memory-history`, program names only. The service file has `MemoryMax=85%` and no `MemoryHigh`. New wire messages go only to clients that asked (`memory-guard` capability). Spec: `docs/superpowers/specs/2026-12-24-amber-memory-ownership-design.md`. Evidence: `scripts/memory-replay.py` replays the crash in a 6 GB box with `systemd-oomd` played by the script. Main fails both shapes (the other app and the desktop are killed before the guilty pane); this branch passed both three times, and twice more after the review fixes (desktop gap at most 69 ms, paused within 225 ms). The real 8 GB limit was measured once: 69 ms. Reports: `.reports/memory-containment/`. Gates: Rust 1366 tests twice, 8 delegated cgroup tests, clippy, app 1631 tests, typecheck, both builds. `pi_reboot` sometimes fails with "manual Pi start", on main as well (9 of 36 there, 12 of 36 here, with six copies at once). Live on private daemons: every pause button, the kill notice, raising a limit, the limit dialog, a 390×844 touch browser, the simple web page, old app with new daemon and the reverse. Released 2026-12-24 from code commit `12397bd`: static `amber` `3fd4a261…` (daemon, CLI and `amber-web-bin`), AppImage `9bb71e2d…`, web bundle; the router binary is unchanged. The restart ran from a detached systemd unit because the releasing agent lived in an amber pane; that runner was rehearsed on a private unit first, both passing and rolling back. Its outcome, backups and the state from just before the restart are in `~/recovery/amber-ide/memory-containment-20261224T134859Z/` (`restart.log`). All 47 panes came back with the same conversations, each capped at 8 GiB. This host's soft limits and its `amber-codex-mem-balance` caller were retired in the same pass. **`systemctl set-property` alone did not stick:** it writes `50-*.conf`, and hand-written drop-ins that sort later (`90-memory-calibration.conf`, `memory-cap.conf`) win at the next `daemon-reload`, so those files were edited themselves. **Not verified:** a real phone, the real agents running out of memory (a stand-in was used), Docker and `systemd-run` jobs (outside the limits by design), macOS. Windows does not compile, on main either (`layout_cas.rs:271`).

- [x] Links open in the default browser (2026-12-20) — clicking a terminal hyperlink opened a bare Electron window instead of the user's browser. The main window had no `setWindowOpenHandler`, and xterm's default OSC 8 handler calls `window.open()`, so Electron answered with a new BrowserWindow that inherited the preload: an arbitrary website loaded with the amber bridge exposed. `openWindow` now denies every popup and hands http/https urls to `shell.openExternal` (`shared/externalLink.ts`, unit-tested; `file:`, `about:`, `javascript:` and custom schemes are dropped). xterm's default opens a BLANK window and navigates it afterwards, so the handler would only ever see `about:blank`; `Pane` therefore sets its own `linkHandler` that opens with the url, keeping xterm's confirm prompt. The web build takes the same path and gets a normal browser tab. Gates: app 1400 tests + typecheck + Electron and web builds; Rust untouched. Live on an isolated daemon and production bundle (xvfb, fake `xdg-open` on PATH): an OSC 8 click prompted, the url reached `xdg-open`, no second window appeared, and `file:`/`about:`/`javascript:` opens were refused. Released from main `9168882`: AppImage `1a850609…` at `~/Applications/amber-ide.AppImage`, web bundle copied into `~/.local/state/amber-ide/web/`, `scripts/verify-web-release.sh` passed against the unchanged `amber-web-bin` (PID 2608, not restarted). `~/.local/bin/amber` and the daemon were left alone (no Rust change; the rebuilt static binary differs only by build non-reproducibility). Backups: `~/recovery/amber-ide/link-default-browser-20261220`. **`scripts/relaunch-app-linux.sh` does not reproduce the user's launcher**: run from a pane it started the client on X11 without `AMBER_TAB_BROWSER_HOST=1 AMBER_TAB_BROWSER_V2_READER_DEPLOYED=1` (the `.desktop` `Exec` sets both) and inherited the pane's env. This release relaunched through a wrapper that passes the systemd user manager's environment plus those two flags, inside its own `app.slice` scope; the client came back on Wayland with the hardware render node. The script itself is not fixed. **Not verified:** a real click in the relaunched desktop client, macOS/Windows, a phone.

- [x] Terminal images — Kitty graphics (2026-12-19) — Codex's file/image click printed "Image preview unavailable in this terminal". Codex 0.179 picks an image protocol from the environment alone (no probe): Kitty graphics needs `KITTY_WINDOW_ID`, and Sixel is only selected when `TERM` contains sixel/mlterm/foot, which amber cannot set without breaking terminfo. The daemon now gives every pane `KITTY_WINDOW_ID=<slot>` and `TERM_PROGRAM=amber` (`manager::terminal_env`); the second keeps Codex from treating the pane as real Kitty for keyboard and copy behaviour. The renderer loads `@xterm/addon-image`. Kitty support exists only in the xterm betas, so the terminal core is pinned to `@xterm/xterm 6.1.0-beta.340` with matching addon betas; upstream calls its Kitty support alpha. The production CSP gained `'wasm-unsafe-eval'` (`main/contentSecurityPolicy.ts`): the image decoders are WebAssembly, and without it the decoder throws inside xterm's write loop and the pane stops rendering for good. A full replay drops a leading half image chunk that the scrollback ring cut (`trimLeadingPartialGraphics`). Gates: Rust 1035 tests + clippy clean, app 1397 tests + typecheck + Electron and web builds. Live on an isolated daemon and production bundle (xvfb, software GL): pane env correct, a byte-exact copy of Codex's chunked `a=T,t=d,f=100,c,r,C=1` transfer drew, `a=d,d=I` removed it, malformed graphics left the pane typing, and the image came back after an app restart. **Known gap (upstream):** the addon frees image data on a lowercase `d=i`, so Codex's move of an on-screen image (`d=i` then `a=p`) makes that image vanish until Codex redraws it. **Not verified:** a real click inside Codex (needs a model turn on the user's account), hardware WebGL, `amber web`, macOS/Windows. Released 2026-12-20 from main `6e7c12c`: static `amber` `161db939…` installed at `~/.local/bin/amber`, AppImage `52a49add…` at `~/Applications/amber-ide.AppImage` (no desktop client was running), and the web bundle copied into `~/.local/state/amber-ide/web/`; `scripts/verify-web-release.sh` passed against the unchanged `amber-web-bin` (PID 3640438), which was not restarted. The web client was also checked in Chrome against a private daemon and `amber web`: the image drew and the pane kept typing. The daemon restart runs from a detached systemd user unit (the releasing agent lived in an amber pane); its result, with pane-env proof and automatic rollback, is in `~/recovery/amber-ide/kitty-graphics-20261220/restart.log`. Backups there: `amber.previous`, `web.previous`. `electron-vite dev` currently fails in vite's dependency optimizer on this install (esbuild refuses to lower destructuring in CodeMirror and marked as well as xterm); verification used the production bundle.

- [x] Closed pane history (2026-10-10) — killing a session archives kind, folder, title, and the agent resume id (newest 30, no scrollback) before that resume file is deleted. Tools and the command palette open Closed panes. Reopen creates a new pane in the current tab: a shell starts fresh in the same folder, an agent with a recorded id resumes that conversation, an agent without one starts a fresh conversation there, and a closed editor reopens the file from disk. Forget drops the row. A bad history row is skipped and does not empty the layout. The recovery center still lists daemon events and does not resurrect a killed process. App typecheck is clean. Closed-history tests passed for the protocol, the desktop command map, the web wire, the editor sidecar, and the dialog. Installed 2026-10-11 at `~/Applications/amber-ide.AppImage` (sha256 `263ab74a…`) and `~/.local/bin/amber` (sha256 `804d966e…`, the same static binary bundled in that image). systemd `ExecStart=%h/.local/bin/amber daemon`, the launcher, and autostart already exec those paths. The running daemon and app still hold the previous files. **The next daemon restart and the next app launch use this build.** Not restarted in this pass. Backup: `~/recovery/amber-ide/before-closed-history-20261012T035549Z`.

- [x] Pressure banner, freeze durability, tab freeze, layout gate, resource manager (2026-10-10) — memory and host-pressure banners overlay the toolbar (8s show / 20s hide) so a one-sample flash no longer changes pane height. A manual agent freeze is the only `run_state` value restored as suspended; pressure parks stay live-only. The app re-suspends a sidecar freeze that came back running, keeps the frozen map when the session list is empty, flushes a freeze immediately, and refuses to persist a reconciled tree before sessions exist. A tab can be frozen as a group. Tools and the command palette open a resource manager (freeze, unfreeze, kill, freeze tab). The sessions dialog uses that same freeze path. App typecheck is clean. Touched renderer tests passed. Rust `memory_suspend_tracks_pending_until_manual_override_and_resume`, `manual_restore_suspension_is_only_a_recorded_agent_freeze`, and `restore_parks_a_manually_frozen_agent_and_leaves_a_shell_running` passed. A Chrome check of the real stylesheet: an in-flow banner shrunk the pane stage 680→650 and the overlay left it at 680; resource actions are 44px at 390px. **A running daemon must be restarted before it restores a manual freeze.** Not restarted, and the installed AppImage was not rebuilt.

- [x] Grounded browser interaction (2026-09-06, isolated branch) — native target
  matching, bounded scroll/stability preparation and document fences; expiring
  controller-bound screenshot coordinates; approve-once mouse click/drag plus
  hover/wheel; browser-local cursor; focused Unicode typing and editing chords;
  Pi extension v9 with 31 browser tools. Full app: 1126 passed/1 skip; Rust:
  893 passed/2 ignored; typecheck, Clippy, builds, Pi verifier and static-musl
  AppImage passed. Real Electron matrix: 740/740 checks across 20 runs. Private
  packaged broker/approval/focused-typing/resident/Quit smoke passed. Report:
  `.reports/browser-interaction.md`. Not merged or deployed; installed Google
  typing and physical Linux/macOS/IME checks remain separate acceptance gates.

- [x] Slice 0 — daemon spine: pty ownership, ring, proto, state, save/restore,
  socket daemon + `attach`/`ls`/`create`. Proven: restart → sessions restored.
- [x] Slice 1 — full control protocol + multi-client fan-out (folded into 0).
- [x] Slice 2 — claude supervision (`amber run`/`hook`, resume/continue,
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
- [x] App Slice 6 — workspace switcher; claude panes (`kind=claude`); reconnect
  (auto-backoff, re-subscribe + reattach, banner). **Full IDE surface working on
  a live GUI** (kernel-6.17 box needs `AMBER_SOFTWARE_GL=1 AMBER_NO_SANDBOX=1`).
  Fixes shipped: claude fresh-start for new sessions; deferred split placement;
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
  semantics (`raw_client` Attach flag, terminal reset, claude backlog skip +
  repaint nudge); ~16 ms pty output batching (spec §9); packaged-macOS launchd
  install; app menu "Quit amber daemon" (the only app path that stops it); CLI
  `kill`/`rename` + `amber ctl uninstall` (spec §2/§10; rename still surfaces
  the daemon's unsupported error); `claude.rs` warns-and-skips wrong-shaped
  user JSON instead of clobbering/panicking; supervisor resume-ladder helpers
  extracted + unit-tested. Still open: renderer component tests (Pane/SplitView
  — deferred with Playwright E2E), aarch64 static build (needs musl-cross
  linker), real-Mac + reboot-torture verification (manual).
- [x] UX pass (2026-07-14) — draggable panels: a grip in each pane's control
  strip drags the whole pane; the cursor is hit-tested against `paneRects`
  (window-listener, mirroring the divider drag), a highlight overlay marks the
  drop zone, edge zones re-split the target (`layout::moveLeaf`) and the center
  zone swaps two panes; `Pane` memoized so drag re-renders don't reconcile
  terminals. Claude user-quit now drops to a shell: a clean exit, exit code 130
  (claude's raw-mode ^C path), OR death by SIGINT all classify as a user quit in
  `supervisor.rs`, falling through to the shell fallback instead of closing the
  pane (only genuine crashes retry).
  `moveLeaf` + SIGINT classification unit-tested; renderer typechecks and the
  bundle builds. Still open: the live drag gesture + claude ^C→shell need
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
  sessions (a claude session is a full-screen TUI already on the alt screen the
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
  suppressed; superseded for claude panes by the freeze grace below, which
  suspends the child after 30 s). Daemon: `ReportRunState`
  (supervisor fire-and-forget) + `SessionInfo.run_state` → claude panes show
  claude/retrying/shell-fallback dots; rate-limited (500 ms) `Activity`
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
  prop churn). Claude panes load as fresh claude (no resume; history under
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
  pane header's ⬌/⬍ now open a shell/claude/browser picker (reuses the ctx-menu
  state, so dismissal/clamping/pruning are shared) instead of silently using the
  toolbar dropdown; the ctx-menu's "Split right…/down…" open the same picker.
  **Move**: drag a pane's ⠿ grip onto a tab header, workspace pill, `+ Tab`, or
  `+ ws` to move it there. Grouping is name-encoded (rule #2), so a daemon pane
  moves by a REAL daemon `Rename` — implemented per
  `docs/superpowers/specs/2026-07-18-cross-tab-move-design.md`:
  `StateStore::rename_session` (moves sessions/claude/settings/scrollback
  artifacts, rewrites the embedded name, ordered so a crash never leaves a
  half-session), `SessionManager::rename` (re-key under the sessions lock, shell
  renamed IN PLACE keeping its child + scrollback, claude respawned via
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
  thread inherits another's write fd to its fake-claude script → `ETXTBSY` on
  exec; serialized with a test-file mutex). Gates: Rust 195 tests + clippy clean,
  app 235 tests + typecheck + bundle green. **Live-verified** on an isolated
  private daemon: picker splits each kind, claude pane moved tab→ws (name
  `amber-1-1-2-…` → `amber-1-2-0-…` → `amber-2-1-0-…`) staying alive, shell moved
  keeping scrollback + accepting input, browser pane moved across tabs; a renamed session survives a daemon restart (restored from the store under the new name).

- [x] `amber web` — phone browser access (2026-07-19) — a mobile web UI for live
  sessions: list → tap → full-screen xterm → type (drives claude too). Spec:
  `docs/superpowers/specs/2026-07-19-amber-web-mobile-design.md`. It is a daemon
  **client** (rule #1 intact; the daemon still never binds a network interface),
  binding `127.0.0.1` in exactly one place — no flag reaches another interface —
  and fronted by `tailscale serve` for TLS + tailnet-only reach (no in-process
  TLS, no relay, no accounts; that stack stays the collab spec's job). Auth: 32
  random bytes in `<state>/web-token` (0600), carried in the URL **fragment**
  (never sent to the server / logs), POSTed for an `HttpOnly; SameSite=Strict`
  cookie, constant-time compared, failed attempts throttled → 429. Serve hop
  (2026-09-01): loopback + `Tailscale-User-Login` + `X-Forwarded-Proto: https`
  + `Host` and `X-Forwarded-Host` both the same `*.ts.net` name is logged in
  without the fragment (`Host` since 2027-01-01, see above); Funnel and
  tagged nodes still need the token. The LAN proxy on :7718 strips those
  headers so Wi-Fi cannot spoof Serve. Browser
  protocol is its own whitelist — `open`/`close` + raw binary input — mapping
  ONLY onto `Attach`/`Detach`/`Input`; **no browser message can reach
  Create/Kill/Rename/Suspend/Resume/DumpBacklog/Snapshot, and none can reach
  `Resize`** (a pty's winsize is shared with the desktop panes, so a phone-sized
  resize would reflow live work and corrupt a claude TUI — the front end has no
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
  recovered it. Root cause (the ticket CLAUDE.md had left open since the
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
  `SessionStart` entry in `~/.claude/settings.json`. Dev builds run out of git
  worktrees therefore accumulated entries, and deleting a worktree left claude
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

- [x] Freeze grace — suspend/resume claude (2026-07-19, commit 49c3d8c) —
  freezing a **claude** pane frees its RAM: the app sends `Suspend`
  immediately (the original 30 s `SUSPEND_GRACE_MS` timer was removed
  2026-07-22 at the user's request — freeze means killed now, not eventually,
  which also deleted the restart-inside-the-grace gap);
  `manager.signal_suspend` SIGUSR1s the pane's `amber run`
  supervisor, which kills claude, reports `run_state:"suspended"` (amber pane
  dot → "suspended (RAM freed)") and idles holding the pty — session record,
  pty and attachments all stay alive. Unfreeze sends `Resume` (SIGUSR2); the
  supervisor resets `escalation`/`prev_id` so the resume ladder re-reads the
  hook-recorded id and relaunches `claude --resume <id>` — the SAME
  conversation, not a fresh one. The kill is NOT counted against the crash
  budget. Non-claude/unknown sessions reply `Error`; shell panes freeze
  display-only as before. (2026-07-22) unfreeze after an APP RESTART also
  resumes: the in-memory `suspendedRef` is empty then, so `unfreezePane` falls
  back to the daemon's `run_state === 'suspended'` (rule #1) instead of
  leaving the pane parked forever. Gates: Rust 4 supervisor tests (the
  suspend one now asserts the relaunch argv carries `--resume <recorded-id>` —
  mutation-checked: it fails if the ladder escalates to Fresh) + clippy clean,
  app 389 tests + typecheck. Live claude round-trip (freeze → real claude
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
  Claude adoption rides the already-proven cross-tab rename path (not re-tested).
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
  than claude support because grok's id does NOT rotate and amber can ASSIGN it:
  `grok --session-id <uuid>` names a NEW conversation, so there is no
  `SessionStart` hook, no per-session settings file, no global hook, nothing to
  GC. The id is recorded in the SAME `claude/<name>.json` (rename/kill/adopt
  already move that file — a `grok/` dir would have meant touching both).
  Ladder rules that are not optional: a fresh start ALWAYS mints a new uuid
  (grok errors "Session ID … is already in use", so re-passing the recorded one
  fails instantly and burns the whole retry budget), and `--resume` is only
  handed a UUID-shaped id (its value is OPTIONAL — a blank one silently resumes
  the most recent conversation in the cwd, the hijack `--continue` was avoided
  for). Resume gets **2 attempts** before minting a new conversation, unlike
  claude's one: measured, a just-killed pane can 404 ("not found locally,
  restoring from remote") on the 200 ms relaunch and resume fine right after.
  The agent is passed on argv, NOT read from the store: `create` spawns the pty
  before persisting metadata, so a supervisor that read `sessions/<name>.json`
  races it — observed live launching **claude** for a grok pane. Kind-gated
  sites now ask `SessionKind::is_agent()` / `isAgentKind()`: raw-client backlog
  suppression, run-state reporting, suspend/resume, rename respawn, pane/tab
  dots, `.amberws` dump filter (TypeScript catches none of the app ones — same
  runtime-string class as the editor pass). run_state strings stay spelled
  `claude*` for both agents (they name the phase, not the binary). Scope cuts:
  no global grok hook, no hand-started-grok detection (`resume_as_claude` is
  still claude-only), and the cleanup dialog's conversation labels read claude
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
  cascade then took Claude Desktop (03:54:43, `Killed`), Firefox's whole scope
  and amber's GPU process (03:55:38). A first pass blamed the user's nightly
  `~/lowpower/night-mode.sh` for arming PCI runtime PM on the GPUs — **wrong**:
  `sudo` logged that script starting at 03:58:55, three minutes AFTER the crash,
  and the RTX 3070's `power/runtime_suspended_time` is `0 ms` over 25.6 h of
  uptime, so it never runtime-suspends at all (X drives it). Amber's job is only
  to not condemn itself when the GPU process dies for reasons of its own.
  **Recovery for an already-stuck machine: `rm $XDG_STATE_HOME/amber-ide/render-compat`
  (default `~/.local/state/amber-ide/render-compat`) and restart the app** — the
  code fix prevents re-entry but cannot un-write an existing marker.

- [x] Pane display env (2026-07-29) — **image paste into a claude pane did
  nothing**. Claude Code reads the clipboard ITSELF: on Linux it shells out to
  `xclip -selection clipboard -t TARGETS -o … || wl-paste -l …`, then extracts
  with `xclip -t image/png -o > <tmp>`. Those run inside the pane, so they
  inherit the DAEMON's env — and the daemon is boot-started (`WantedBy=
  default.target` + linger) BEFORE the graphical session imports `DISPLAY` into
  the systemd user manager, so it has no `DISPLAY`/`WAYLAND_DISPLAY`/
  `XAUTHORITY` at all (measured on the live box: every pane child had zero
  display vars). `xclip` then dies with `Can't open display: (null)` into
  claude's own `2>/dev/null` — a silent no-op, no error anywhere. **Why it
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
  plain Ctrl-V is the gesture that works (it forwards `^V` to claude, which does
  its own clipboard read). Not fixed, upstream: claude's probe accepts
  jpeg/gif/webp but extraction only tries png then bmp, so a JPEG-only clipboard
  still silently fails.

- [x] Memory audit (2026-07-31) — full-repo leak + allocation audit across the
  daemon/CLI and the app (main, client utilityProcess, renderer). Report:
  `docs/superpowers/specs/2026-07-31-memory-audit.md` (every finding classified
  unbounded-growth / bounded-overshoot / churn, with what was deliberately NOT
  changed and why). Baseline measured on the live box: daemon 106 MB RSS at 19
  sessions, cgroup `memory.current` 15.65 GB — of which ~7 GB is claude children,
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
  `docs/superpowers/specs/2026-08-10-codex-session-kind-design.md`. Claude-shaped
  (not Grok-shaped): Codex cannot assign a session id on create, so amber
  installs a global SessionStart hook in `$CODEX_HOME/hooks.json` (default
  `~/.codex/hooks.json`) that runs `amber hook` and records into the SAME
  `claude/<name>.json` store. Fresh: `codex --dangerously-bypass-approvals-and-sandbox
  --dangerously-bypass-hook-trust`; resume: `codex resume <id> …`. Never
  `resume --last`. Kind-gated sites use `SessionKind::is_agent()` /
  `isAgentKind()` (codex included). Run-state vocabulary stays `claude*`.
  Doctor records optional `codex_path`. App picker/dots/web create kinds extended.
  Scope cuts: no hand-started-codex detection, no filesystem session scan, no
  permission UI. Gates: Rust unit + clippy clean, app tests + typecheck green.
  **A running daemon must be restarted to accept `kind:"codex"`.** Fake-Codex
  integration covers fresh launch → real `amber hook` ID capture → crash →
  exact-ID resume, including both bypass flags and the never-`--last` invariant.
  Renderer tests cover exact string IDs, shell quoting, control-byte rejection,
  and the interactive picker. `$claude-handoff <id>` is installed as a
  user-level Codex skill; fake-Claude tests cover its safe, non-persistent
  handoff command and installer ownership guards. Full Rust/app gates are green.
  A real installed-Codex create/kill/resume smoke remains manual because
  isolated Amber state does not isolate Codex authentication and conversation
  storage.

- [x] OpenCode session kind + CLI kill/freeze (2026-08-22) — a fourth
  supervised agent: `kind:"opencode"` is a pane whose pty runs
  `amber run <name> --kind opencode`. Spec:
  `docs/superpowers/specs/2026-08-22-opencode-session-kind-design.md`.
  Claude-shaped (not Grok-shaped): OpenCode cannot assign a session id on
  create (`-s` continues), so amber installs a global plugin at
  `~/.config/opencode/plugins/amber-hook.js` that runs `amber hook` on
  `session.created` and records into the SAME `claude/<name>.json` store.
  Fresh: `opencode --auto`; resume: `opencode --auto -s <ses_…>`. Never
  `-c` / `--continue`. Kind-gated sites use `SessionKind::is_agent()` /
  `isAgentKind()` (opencode included). Run-state vocabulary stays `claude*`.
  Doctor records optional `opencode_path`. App picker/dots/web create kinds
  extended. Same pass: `amber kill <name|slot>` errors on a missing name or
  slot (`no such session` / `no session with slot N (see amber ls)`);
  `amber freeze` / `amber unfreeze` send Suspend/Resume. **A running daemon
  must be restarted to accept `kind:"opencode"`.**

- [x] Pi session kind (2026-08-27) — a fifth supervised agent:
  `kind:"pi"` runs `amber run <name> --kind pi`. Spec:
  `docs/superpowers/specs/2026-08-24-pi-session-kind-design.md`. Pi is
  Claude-shaped: Amber's owned global extension records Pi's current session
  id in the existing shared recording store, so fresh sessions resume exactly
  with `pi --session <id>` after a crash, daemon restart, or reboot. It never
  uses `pi -c` / `--continue`, which would pick an arbitrary newest conversation
  when panes share a cwd. The extension self-installs before Pi launches at
  `~/.pi/agent/extensions/amber-hook.ts` (or `$PI_CODING_AGENT_DIR`); repair it
  with `amber ctl install-pi-extension`. Pi remains a user-installed,
  login-shell-resolved prerequisite. `SessionKind::is_agent()` /
  `isAgentKind()` sites, desktop/mobile pickers, workspace files, run-state
  dots, and reload commands include Pi. Direct stable Cargo clippy and the
  complete Rust workspace test suite pass; app unit tests (579, one existing
  real-daemon skip), typecheck, and build pass. A real Pi 0.84.3 private-daemon
  smoke proved extension loading, `session_start` recording, and exact-id
  restore after a private daemon restart. Rustfmt still reports broad
  pre-existing formatter-version drift; no bulk reformat was applied. A running
  daemon must be restarted to accept `kind:"pi"`.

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

- [x] Optimization pass (2026-08-22) — five perf/feature items, branch
  `perf/optimization-pass`. **Delta re-attach backlog**: every re-attach
  replayed the full ≤2 MiB ring into a terminal that already had it; clients
  now present an `(epoch, offset)` watermark on `Attach`
  (`Ring::epoch` per-ring, time/pid-seeded so daemon restarts never match;
  `Ring::since` serves the missing suffix only while fully retained;
  `PtySession::subscribe_from` under the same ring→subs lock discipline).
  Wire: `Attach.resume` whose KEY PRESENCE opts in — only those clients get
  the new `AttachBacklog{name, epoch, end_offset, full}` ack, written by the
  read thread BEFORE the forwarder spawns so it strictly precedes the one
  replay `Data` frame; legacy strict decoders (`amber attach`, amber web)
  never see it. Epochs ride JSON as STRINGS (nanos u64 > JS 2^53; a rounded
  epoch would fail equality every reconnect and silently kill the feature).
  App router: `reattachAll` sends tracked watermarks (surviving terminals →
  delta), fresh mounts send `{epoch:'0'}` (full + ack establishes the
  watermark); ack'd `full` keeps the renderer reset tag, `delta` appends
  untagged, a Data frame in the awaiting window = old-daemon legacy replay.
  Daemon restart can NEVER delta (new epochs by design) — that is correct:
  growth came from same-terminal re-attach, which deltas now. Integration:
  `crates/amber/tests/resume_attach.rs`. **Parallel boot restore**:
  `restore()` split serial-prepare (slot repair/normalize/cgroup leaves) →
  scoped-thread spawn pool capped min(panes, cores, 8) → serial commit with
  identical deferred/cleanup/crash-report semantics; 6 sessions visible
  648 ms after start (live). **Stat-keyed metadata cache**
  (`amber-core::state::FileCache`, (mtime,len)-keyed): session_infos' N+1
  open/read/parse per control gesture and the mosaic's 1 s poll now cost one
  stat per file; corrupt-file tolerance preserved; adds
  `StateStore::remove_claude`. **Guardian /proc walk retired under
  containment**: MemoryStat telemetry derives from the cgroup leaf sample
  already taken for pressure (~450 ms of smaps_rollup reads per walk gone);
  pane MB labels now mean cgroup charge (`systemd-cgtop` semantics); macOS /
  non-delegated keep the walk. **Memory budgets are live-adjustable**
  (answers "the 8 GiB": a hand-written MemoryHigh drop-in over the unit's
  50% default, which caps both the guardian budget and per-session highs):
  `SetMemoryBudget{mb}/GetMemoryBudget → BudgetApplied`; manager owns the
  guardian's budget as an Arc<AtomicU64> read every tick; a set persists
  config, re-derives against the LIVE cap, moves existing session leaves'
  memory.high IN PLACE (`CgroupManager::rewrite_session_high`;
  session_high_bytes now an atomic with an unset sentinel + manual Clone),
  no restart. CLI `amber ctl budget [SIZE|auto] [--systemd]` (--systemd
  pushes amber.service MemoryHigh via systemctl --user set-property BEFORE
  the daemon re-derives so raising past the old cap lands; old-daemon silence
  surfaces a restart hint). App ⚖ dialog over the same messages (shared/
  budget.ts parsing TDD'd; web build gets visible-throw stubs).
  **Lazy editor chunk**: SplitView React.lazy's Editor — CodeMirror+marked
  (1,164 KB) out of the main bundle: 2,156 → 990 KB; source maps verified
  already absent. Gates: Rust 514 ×2 + clippy clean, app 491 tests +
  typecheck + electron/web builds green. **Live-verified** on an isolated
  private daemon + private GUI (xvfb+CDP): ctl budget view/set/auto round-
  trips config.toml and survives restart; restore of 6 sessions all present;
  utilityProcess kill -9 inside the snapshot window → reconnect with markers
  intact (2→2, no dup, no wipe); budget dialog set/auto updates config.
  **A running daemon must be restarted to gain Attach.resume /
  AttachBacklog / SetMemoryBudget.** Still open: `amber web` has no budget
  surface; delta replay for `amber attach` raw clients deliberately absent.
- [x] Remote-access control plane (2026-08-22, Phase A) — the desktop IDE can
  now run, host and share the browser build without a hand-run CLI. Spec:
  `docs/superpowers/specs/2026-08-22-mobile-web-experience-design.md` §9 (Phase
  B, §1–§8, is the mobile UX and is NOT built). **The boot units already
  existed** (`infra/daemon/amber-web.service`, `com.amber-ide.web.plist.in`,
  `amber ctl install --web`); the gap was the packaged path — `install.sh`
  needs a git checkout and the AppImage's cargo-free first-run install writes
  only the DAEMON unit — plus the absence of any UI. So **Rust owns unit
  installation now**: `crates/amber/src/webctl.rs` embeds both templates with
  `include_str!` and `amber ctl web enable` writes, enables and starts the
  service itself. The `ExecStart`/`--port` substitution is **structural** (line
  rewritten by prefix, plist argument rewritten positionally after
  `<string>--port</string>`) — an exact-string replace silently no-ops the day
  someone reformats the shipped unit, and the packaged app would then enable a
  service pointing at `%h/.local/bin/amber` regardless of its arguments.
  `crates/amber/src/tailscale.rs` classifies the tailnet into four named states
  (not-installed / not-logged-in / not-running / serve-not-mapped) so the UI
  shows which one to fix instead of a dead red row; `serve status --json` is
  matched by a recursive value walk because that payload's shape has moved
  across releases. New authenticated `GET /api/status` on `amber web` (same
  cookie boundary as `/api/sessions`) reports port/uptime/sessions/clients,
  each client carrying a `borrow` field that is `null` until Phase B §2.2 fills
  it. New `amber ctl web status|start|stop|restart|enable|disable|url|
  rotate-token`, all `--json`; the app parses **only** `--json`.
  App: `app/src/main/webService.ts` (pure argv + a never-throwing parser),
  IPC, a toolbar pill (off/local/serving/error) and a Remote access dialog
  (start/stop/restart, enable-at-boot, address, reveal/copy/QR, rotate token
  behind a confirm, connected clients, `amber ctl doctor`-style check rows, log
  tail via `journalctl --user -u amber-web` / the launchd stderr file, "open on
  this machine"). **Security shape, deliberate:** the login URL grants full
  session control, so `status` carries NO token at all — it reports
  `has_token` and a token-free url, and the tokenised one is fetched on demand
  by Reveal/Copy/QR only (a 3 s poll would otherwise park a credential in
  renderer memory and every IPC trace); `load_token()` was added because
  `load_or_create_token` would have MINTED a credential as a side effect of a
  read-only status query; the QR is hidden until pressed; and the CLI makes
  **exactly one** `/api/auth` attempt — `Auth::throttled` buckets by peer IP and
  behind `tailscale serve` every peer is 127.0.0.1, so a retry loop would burn
  the 8-failure budget and lock the PHONE out. Gates: Rust 325 lib tests + every
  integration suite green, clippy `--workspace --all-targets -D warnings`
  clean. **Live-verified** against a private daemon + private `amber web` on
  port 7919 — full report `.reports/remote-access.md`: the two-step auth
  exchange returning real `uptime_secs`/`sessions` (and the count moving when a
  session is created), 401 on a forged cookie and on no cookie, twelve status
  polls followed by a successful `204` auth (throttle not burned), a wrong
  token reported after ONE attempt with a good token still working right after,
  and zero token leakage across every field of the status payload.
  **A bug live-testing caught and fixed:** the CLI claimed
  `https://<tailnet-host>/app` whenever a tailnet existed at all, even when
  `tailscale serve` mapped a DIFFERENT port — an address reaching another
  service entirely; `public_url()` now claims the tailnet host only for
  `TailState::Serving`. **GUI-verified too** (xvfb+CDP): pill renders, dialog
  opens, check rows compute live, Reveal puts a 43-char token in the FRAGMENT
  only (nothing before the `#`) with its warning banner, QR renders as a 220x220
  data URI under Electron's CSP, the log tail returns 22 k of real
  `journalctl`, and `webAction('bogus')` is refused by the allowlist without
  spawning. That pass caught three things typecheck and vitest could not: the
  dialog used invented CSS classes (`.overlay`/`.dialog`) and rendered unstyled
  in the top-left — rewritten onto the repo's own `.help-overlay`/`.help-card`
  shell; "Rotate token" sat in the same row as "Load log" and moved to its own
  danger section; and **the web build would have shipped a permanently red
  `remote` pill** — the shim's `webStatus()` returned an `error` string, which
  `webDot` maps to the error colour, so every phone would have shown a broken
  badge over buttons that always fail. Fixed with an explicit `managed` flag
  (and `WebStatus` moved to `app/src/shared/`, where renderer and web can reach
  it without importing from `main/`). Gates after those fixes: app 495 tests +
  typecheck + `build` + `build:web` green. **Not verified:** `enable`/`disable` (they write a real
  unit into `~/.config/systemd/user/` and run `tailscale serve --bg` on the
  user's actual machine — rendering and argv are unit-tested instead), macOS
  launchd, a real phone over the tailnet, and the packaged AppImage path. Known
  limitation recorded in the plan: the port lives in three places, so
  `ctl web enable --port N` yields a service the dialog cannot see (it queries
  7717 and reports `inactive`).

- [x] Mobile UX (2026-08-22, Phase B) — the hosted IDE is usable on a phone,
  agent sessions above all. Spec:
  `docs/superpowers/specs/2026-08-22-mobile-web-experience-design.md` §1–§8;
  plan `docs/superpowers/plans/2026-08-22-mobile-ux-phase-b.md`; report
  `.reports/mobile-ux.md`. **The webapp spec's §2.1 ("the renderer is not
  modified") is amended, not broken**: renderer changes that are
  *host-agnostic* are in scope — they improve the Electron app in a small or
  touch-capable window exactly as much as the browser build — while changes
  that branch on the HOST stay forbidden and stay the signal that the shim is
  wrong. Enforceable form: nothing under `app/src/renderer/` imports from
  `app/src/web/`, reads a web-only global, or tests for Electron; mobile keys
  off `pointer: coarse` + viewport width (`mobile.ts`, unit-tested), never off
  the host. New: `touchInput.ts` (key-bar byte sequences + scroll math **ported
  from `crates/amber/assets/app.js`**, which is device-proven — re-deriving
  arrow forms is how you type escape junk into a claude prompt), `KeyBar.tsx`
  (esc/tab/**⇧tab**/sticky ctrl/arrows/enter///^C at 44 px; ⇧tab is claude's
  mode cycle and the bar could not ship without it), `Drawer.tsx` (the ws-pill
  and tab rows do not fit 390 px, so they collapse to `ws · tab · ☰`), touch
  scrolling in `Pane.tsx` (alt screen sends ARROWS — a full-screen TUI owns its
  own paging), pointer-event drags with 400 ms long-press arming (a finger on a
  4 px divider is usually the start of a scroll), tap-to-zoom reusing the
  EXISTING zoom state with a history entry so the platform back gesture
  un-zooms, long-press sheets reusing the existing context-menu state, PWA
  manifest + safe-area insets (**no service worker** — the app is useless
  without a live socket and SW cache invalidation is a footgun), and touch
  copy/paste. **Grid borrowing** (the load-bearing part): a phone reflows an
  agent pane to a readable width while it is looking at it and hands the grid
  back on un-zoom / `visibilitychange` / `pagehide` / socket death. Bookkeeping
  is server-side in `Hub` because only the server survives a phone that leaves
  Wi-Fi. **`prior` is captured in the `Open` handler, never on `Resize`** —
  `HubInner::sessions` refreshes on the 1 s poll while `PaneLink` debounces
  resizes at 300 ms, so capturing on resize can record the PHONE's own grid and
  make the restore a silent no-op; mutation-checked (the test fails if the
  capture point moves). A restore is suppressed unless the session still
  matches what this client set — last writer wins, a restore never clobbers a
  newer desktop fit. Mobile font default **14 px ≈ 46 cols**, chosen from a
  measurement, not a guess: `.reports/mobile-agent-cols.md` renders
  claude/codex/grok through a real VT emulator (pyte) at 40/46/54/80 and finds
  all three reflow correctly at 40 — a first pass that counted newlines was
  meaningless for codex and grok, which paint by absolute cursor positioning.
  Gates: Rust tests + clippy clean, app 511 tests + typecheck + `build` +
  `build:web`. **Live-verified** at 390×844 with touch emulation against a
  private daemon + private `amber web`: mobile chrome swaps in on capability
  alone with no reload, all eleven keys at 44 px, manifest + icon served, and
  the full cycle **tile 80×24 → zoomed 44×41 → un-zoomed 80×24**. **The bug
  live testing caught, which no unit test could:** an unzoomed mosaic tile is
  ~180 px wide, and its FitAddon reflowed a live session to **13 COLUMNS** —
  and a pty's winsize is shared with the desktop, so that lands on whoever is
  at the desk. Panes gained a `fitMode`: a tile SCALES its pixels with a CSS
  transform and leaves the grid alone; only a zoomed pane reflows. Two further
  paths were resizing regardless (the font-size effect, which fires on the
  phone's 13→14 px flip, and the reconnect nudge) and now respect it. §3's soft-keyboard rule is implemented
  (`keyboardViewport.ts` + `Pane.tsx`): a `visualViewport` shrink that
  `innerHeight` does not match is the keyboard, and the pane pins its rows
  instead of re-fitting — an orientation change, which moves BOTH heights,
  still re-fits. **Hardened 2026-08-29:** the first implementation mutated
  `host.style.paddingBottom`; the key bar itself still stayed under an
  overlaying keyboard, and padding changed ResizeObserver's content box, so
  keyboard close could look like a real pane resize and reflow the shared PTY.
  `KeyboardDock` now translates above the exact bottom inset (including
  `visualViewport.offsetTop`), while `Pane` translates the already-rendered
  xterm host only far enough to keep its real cursor above the keyboard AND key
  bar. Both are transform-only, listen to visual-viewport resize + scroll, and
  opening/closing the keyboard changes no observed layout dimension. Pure
  keyboard-inset/cursor-lift geometry is unit-tested. **Live-verified through
  the production web bundle against an isolated daemon:** at 390×844, an
  explicit visual-viewport move to 508 px docked the bar by 336 px, lifted a
  bottom-row shell cursor by 388 px, kept the hidden textarea focused, and left
  daemon geometry exactly **44×42 → 44×42**. Hardening gates: app **594 tests**
  + one intentional skip, typecheck and `build:web` green. Browser pinch-zoom
  is left ENABLED: an earlier draft set `user-scalable=no` to make room for
  app-owned pinch that was never built, which would have left a phone unable to
  zoom at all. **Not verified:** any real device on either platform — the
  explicit viewport override proves our reaction, not Safari/Chrome's real
  keyboard timing or safe-area behavior — plus long-press arming, real-finger
  touch scrolling, clipboard gestures, and PWA install.

- [x] Amber Pocket product design + production foundation (2026-08-29/30) — a reference-locked mobile
  product direction and interactive code-led prototype, plus the production
  soft-keyboard hardening above (**no protocol change**). Spec:
  `docs/superpowers/specs/2026-08-29-amber-pocket-mobile-product-design.md`;
  prototype: `docs/prototypes/amber-pocket/`. The phone now has a designed
  product model rather than “desktop chrome made larger”: it lands in a
  daemon-derived **command center** grouped by honest urgency (`Needs you`,
  `Working`, `Parked`, `Quiet`), opens one edge-to-edge focus terminal, and
  keeps the real split tree as a separate Mosaic destination. Research covered
  the existing Amber renderer and live mobile report, Apple HIG, Material 3
  sheets, Blink Shell, Prompt 3, Termius, and Working Copy. The reference lock
  keeps Amber's Preservation Console intact: Obsidian/Carbon layers,
  Preservation Violet for focus/action, Warning Amber only for brand and real
  state, system sans for human controls, mono for machine truth, fine borders,
  and terminal dominance. The prototype exercises command-center filters,
  machine/session sheets, focus/back history, a reordered critical terminal
  key deck, quick text macros, Mosaic, and new-session kind state; Phosphor
  supplies the one icon family. The prototype shell now binds to
  `visualViewport`: keyboard open shrinks the visible terminal, removes the
  duplicate machine bar and optional macro row, and leaves the critical key
  deck immediately above the keyboard. Production `KEY_BAR` likewise moved
  ^C and Enter ahead of the scrollable arrow cluster. Six validated captures are checked in under
  `docs/prototypes/amber-pocket/screenshots/` with embedded provenance
  (`390×844` command center/focus/**keyboard-open focus**/mosaic/sheet and
  `1440×900` presentation). The keyboard capture overrides the visual viewport
  from 844 to 508 px; measured shell height and key-deck bottom both become
  exactly 508 px while the optional quick row is absent.
  Prototype CDP checks pass; every visible control has an accessible name and a
  measured ≥44 px target, with JS/HTML/diff/raster-provenance checks green.
  **Production landed 2026-08-30, still with no daemon or protocol change:**
  `commandCenterModel` is a pure, tested projection over daemon panes, unseen
  activity, run-state, frozen/exit state, memory, and pressure. Its precedence
  is exit → retry/fallback → parked → active agent/unseen shell → quiet; global
  pressure stays a global alert instead of blaming one pane, app-local browser/
  editor panes are filtered without touching their sidecar, and “waiting” is
  NEVER inferred from TUI bytes. The capability-gated phone now launches into
  Sessions with machine identity, workspace filters, honest urgency groups,
  memory only when known, and a bottom Sessions/Mosaic/New navigation surface.
  Opening a row drives the EXISTING per-tab zoom and grid borrow; the desktop
  pane header disappears in Focus and its 26 px returns to xterm, while a fixed
  machine/session/run-state header and session sheet remain reachable. New
  session creation lists daemon-backed kinds only and remains one-way (no row
  until daemon confirmation). Tagged history states make platform back dismiss
  a sheet before Focus. Crucially, command-center scanning no longer dispatches
  `MarkSeen`; recent output is consumed only when Mosaic/Focus actually reveals
  terminal pixels. The hidden pane stage is **absolute + `visibility:hidden`,
  never `display:none`**: Pane's unconditional initial `fit.fit()` would fit a
  zero-size host to xterm's 2×1 floor, and Mosaic scale mode deliberately never
  re-fits it. Live proof: hidden stage remained 390×844 with 45 terminal rows,
  then Mosaic revealed the same rows and applied only its CSS scale. The host
  bridge supplies `machineName` (`teapot-dev` from
  the web origin, OS hostname in Electron) without renderer host checks.
  **Live-verified through the production bundle** at 390×844 against the real
  daemon's 13 sessions: Sessions is the initial surface, stage is hidden, first
  row is above the fold, all controls are ≥44 px, row→Focus keeps the existing
  xterm/MessagePort, old pane chrome is absent, session/new sheets work, and
  sheet-back leaves Focus intact. **The connected desktop companion landed in
  the same 2026-08-30 pass, still with zero daemon/protocol change:** a
  conditional `N needs you` affordance appears only with proven attention state
  and opens the same model grouped across workspaces; its row reveal and the
  Sessions dialog's new `Show` action switch workspace/tab and focus the existing
  pane WITHOUT zooming or altering geometry. Sessions now has All/Needs-you
  views. Creation kind labels/order/details come from one shared metadata table;
  mobile derives its daemon-only subset instead of duplicating it. State copy is
  explicit (`Frozen by you` vs guardian `Parked for memory/resources`), and pane
  headers show one precedence-ranked state before secondary memory telemetry.
  Electron's title plus the continuity detail name the local/remote machine,
  while the local toolbar remains unchanged. Live desktop CDP against 12 real
  sessions proved window/machine identity, zero toolbar overflow at 1024 px,
  Sessions filter counts, all 12 `Show` actions, and Show→existing-pane focus;
  a 390×844 production web build proved the shared seven-kind picker, selected
  description, 44 px floor, and unchanged hidden-stage contract. The live daemon
  had zero Needs-you rows, correctly hiding the conditional trigger; its exact
  three-group markup received a separate CSS fixture review while component and
  pure-model tests pin behavior. Impeccable's detector returned zero findings.
  Gates: app **628 tests** + one intentional skip, typecheck, Electron bundle,
  `build:web`, and `git diff --check` green. **Still open:** physical iOS/Android
  proof, header collapse after input, customizable quick commands, and the
  sheet's lower-frequency move/rename/split actions.

- [x] SSH remote windows (2026-08-23) — open another machine's amber in its own
  window. Spec:
  `docs/superpowers/specs/2026-08-23-ssh-remote-windows-design.md`; report
  `.reports/ssh-remote.md`. **No daemon change, no protocol change**: the app's
  client already connected to a unix socket path taken from the environment, so
  a remote window is `ssh -N -T -L <local>:<remote>` plus a client forked with
  `AMBER_SOCKET` pointing at the local end. `resolveSocketPath` gains that
  override — its absence had already cost a live test in this repo, where an
  `AMBER_SOCKET` that looked set was silently ignored and a verification GUI
  attached to the user's REAL daemon. Layout is a **read-only mirror** of the
  remote's `ui-layout.json` (fetched over the same ssh), and read-only is
  enforced in **main**, which owns the disk, so a renderer bug can never write
  one machine's layout over another's; grouping still comes from session names
  (rule #2), so a missing sidecar degrades to correct panes at default geometry.
  One window per host: `main()`'s per-window wiring became `openWindow(target)`
  and the three per-window IPC handlers (`daemon-command`, `open-pane`,
  `close-pane`) now route by `event.sender` through a `windowCtxs` registry.
  **Host strings are validated before reaching ssh** — a leading `-` would let
  `-oProxyCommand=…` execute an arbitrary LOCAL command, which is the sharp
  edge of this feature. amber never parses ssh config, never stores or prompts
  for a credential, and never passes `StrictHostKeyChecking=no`; auth, host keys
  and jump hosts are all the user's own ssh. Tunnels die with their window and
  with the app (a leaked `ssh -N` is the failure mode to avoid). Gates: app 540
  tests + typecheck + `build` + `build:web`; Rust untouched by this pass.
  **Live-verified** against a real `ssh localhost` (a genuine remote from the
  code's point of view): `amber ls` through the tunnel, a window following the
  forwarded socket, `Connect to host…` opening a SECOND window with its OWN
  tunnel showing the real daemon's 8 sessions, a deliberate `saveLayout` from
  that window leaving the real sidecar **byte-identical**, and
  `-oProxyCommand=touch /tmp/pwned` refused before reaching ssh. **Two bugs
  live testing caught:** Electron does not implement `window.prompt`, so the
  first "Connect to host…" silently did nothing (now a real in-app dialog); and
  a GUI-launched app can inherit **no `SSH_AUTH_SOCK` at all** — measured —
  making every host "Permission denied (publickey)" however well ssh works in a
  terminal. Same class as the 2026-07-29 display-env bug and the same fix:
  recover it from `systemctl --user show-environment`, per call, never cached,
  and when it still cannot be found say *that* instead of parroting ssh's
  misleading message. **Not verified:** a genuinely remote host over a network,
  tunnel relaunch after a mid-session ssh death, macOS (`sshEnv` no-ops off
  Linux), and protocol skew against an older remote daemon.

- [x] Coordinated UI/UX pass (2026-08-30) — preserved the incumbent
  “Preservation Console” identity while addressing the five critique themes as
  one system. Desktop chrome: `+ Pane` now owns a labeled nine-kind picker; the
  permanent kind select is gone; save/load/sessions/memory moved into one
  workspace-tools menu. Pane chrome: every header keeps only normalized SVG
  move + overflow controls; refresh/reload/split/zoom/freeze/cwd/close remain in
  one labeled capability-aware menu and all shortcuts remain intact. Continuity:
  a calm daemon pill shows connection + live-session truth and opens a detail
  surface; “snapshot saved” appears only after the existing daemon `SnapshotOk`
  reply (no fabricated automatic timestamp). Accessibility/polish: separate
  5.3:1 filled-violet token while retaining the focus violet, 26 px desktop
  icon/tab-close targets, 11.5 px functional metadata, 44 px mobile controls,
  reduced-motion/browser-surface treatment, intent-only exact memory labels,
  and one local 16 px SVG grammar replacing high-frequency emoji/Unicode.
  Product/design truth plus reviewed design and implementation plans live in
  `PRODUCT.md`, `DESIGN.md`, and the 2026-08-30 spec/plan. Gates run from an
  NVMe mirror (not the media worktree): app 595 tests passed with the existing
  real-daemon skip, typecheck and production bundle green; ESLint remains
  blocked by the repository-wide pre-existing ESLint-v9 flat-config gap.
  Impeccable source detector returned zero findings. Live xvfb+CDP proof against
  the real daemon confirmed 13 live sessions, no toolbar overflow at 1100 px,
  26×26 pane/tab actions, `#6553e6` primary fill, labeled creation/tools/pane
  menus, and a real `Snapshot`→`SnapshotOk` “saved just now” transition with no
  daemon error. Coarse-pointer structure was forced for inspection and retained
  44×44 mobile top-bar controls; a true physical coarse-pointer device remains
  manual.

- [x] Linux desktop input health hardening (2026-08-30) — prevents the
  post-deploy “renders but cannot type” failure without touching the daemon,
  protocol, PTYs, or renderer. Root cause was a live GNOME `ibus-daemon` whose
  registry pointed at an unlinked `~/.cache/ibus/dbus-*` socket: systemd's
  `Restart=on-abnormal` saw a healthy process, new Electron clients logged an
  overflowing IBus event queue and dropped physical keys, while CDP synthetic
  input bypassed IBus and produced a false green. Before the first window,
  Electron main now recovers missing IBus markers from the systemd user manager
  through a strict three-key allowlist (never `eval`, never overriding an
  explicit input-method choice), then checks `ibus address`; filesystem
  addresses must be live unix sockets, while abstract addresses are accepted.
  This closes the raw-AppImage restart gap that caused the incident to recur
  once after the initial guard shipped. A stale address opens a native
  Restart/Continue/Quit prompt. Restart uses IBus's documented
  `--type=systemd` path, polls for a proven replacement, removes only a proven
  stale `IBUS_ADDRESS` override, and continues before Chromium creates its input
  context; repair failure remains user-controlled and explicit. The check is
  bounded to 8 s and is a no-op off Linux or when IBus is not selected.
  `scripts/relaunch-app-linux.sh` is now the supported deploy relaunch: it
  imports a narrow GUI-environment allowlist without `eval`, preflights IBus,
  refuses to race a client that did not exit, and never restarts the daemon.
  `scripts/smoke-desktop-input-x11.sh` launches an isolated private daemon,
  session, state store, and AppImage window on the REAL X display, injects a
  physical XTest key, uses CDP only to observe xterm, clears the private shell,
  and cleans every artifact. Spec:
  `docs/superpowers/specs/2026-08-30-linux-input-health-design.md`. TDD proved
  address parsing, missing-manager-env recovery, explicit-choice preservation,
  stale/live/abstract classification, documented repair, polling, failure
  reporting, stale-env removal, and relaunch preflight. Gates:
  app **667 tests** + one intentional skip, typecheck, production bundle,
  packaged AppImage, shell syntax/regression, and diff checks green. Live proof
  covered both sides: a fake stale IBus produced the native prompt and recovered
  into the app after clicking Restart; the exact packaged artifact passed the
  real-X physical-key smoke against a private daemon.

- [x] Productivity & continuity suite (2026-08-30) — ten persistence-aligned
  capabilities shipped together: universal command palette; cancellable
  daemon-side global scrollback search over scoped point-in-time ring copies;
  a bounded atomic recovery-event journal and filtered recovery center;
  reusable workspace templates; actionable desktop notifications with
  preference/mute/dedup policy; durable semantic terminal bookmarks; an
  activity overview with daemon-derived state/memory; strict non-executable
  project-local `.amber.toml` profiles; named `.amberws` restore points with
  automatic preflight before destructive multi-session actions; and bounded
  single-session `.amberhandoff` export. Daemon authority and one-way lifecycle
  flow remain intact; search/dump work stays off connection read threads; web
  and SSH-remote bridges gain no privileged productivity operations. Final
  review:
  `docs/superpowers/reviews/2026-08-30-productivity-continuity-suite-implementation-review.md`.
  Review fixes closed a watcher/journal ordering race, full-file checkpoint
  index parsing, stale/unscoped search work, queued-productivity CAS clobber,
  stale project review state, and symlink/size/schema file-boundary gaps.
  Gates ran only from the NVMe mirror: Rust 622 passed twice serially with one
  intentional ignore; warnings-as-errors clippy clean; app 616 passed with one
  intentional skip; strict typecheck plus Electron/web production builds
  green. Isolated xvfb+CDP/private-daemon proof covered real PTY search→FindBar,
  bookmark capture/delete, template instantiate, daemon-restart and poison-
  restore history, restore-point create/restore, accepted/rejected project
  profiles, palette, and five-session activity. Native OS-notification clicking
  and the native handoff save modal remain manual environment gestures; full
  rustfmt still has the repository-wide pre-existing drift.

- [x] Preset input slots (2026-08-30) — the desktop productivity store now
  carries 20 stable numbered slots for reusable terminal text. Slots are
  managed from Tools/command palette and, once any exist, every live terminal
  header exposes a direct preset button; selecting a slot types its contents
  into exactly that pane without sending Enter. The pane menu offers the same
  picker. Stored values are shape/size bounded, reject all Unicode control
  characters (including newline, tab, escape, and carriage return), survive
  CAS replay/app restart, and are explicitly labeled as local plaintext so
  secrets are not implied safe. Browser/editor panes and web/remote bridges do
  not receive this desktop-only input authority.

- [x] Shift+Enter for Pi launched from shell panes (2026-08-30) — the earlier
  fix selected CSI-u from the daemon's static session kind, so a supervised
  `kind:"pi"` pane worked while typing `pi` inside an ordinary shell pane still
  sent Amber's Claude-compatible Meta+Enter fallback; current Pi interpreted
  that as follow-up/submit instead of newline. `Pane` now tracks only the live
  Kitty keyboard / xterm modifyOtherKeys mode-control sequences in pty output
  (bounded streaming recognizer, including split Data frames) and encodes
  Shift+Enter for the negotiated mode. It resets before re-attach backlog
  replay, while programs that negotiate neither keep the shell-safe Meta+Enter
  fallback. TDD covers Kitty, realistic Pi fallback negotiation, chunk splits,
  disable, and legacy behavior. Live xvfb+CDP proof against Pi 0.84.4 covered
  both a supervised Pi pane and Pi launched manually inside a shell pane: text
  stayed as two editor lines and was not submitted.
- [x] Windows native implementation + release gate (2026-08-30) — full native
  workspace tests and strict all-target clippy pass on current head (Windows
  10/MSVC); the committed
  `windows-latest` job repeats them, exercises the real Node/Rust named-pipe
  harness, runs app tests/typecheck/build, packages NSIS, and asserts both
  shipped Rust binaries. Native `app/scripts/dist.sh` produced and installed
  the per-user package; packaged daemon/CLI startup, named-pipe RPC, session
  creation/listing, snapshotting, adjacent `amber.exe` agent supervision, and
  no-stdio Run-key startup pass. Release-only fixes include stable
  `%LOCALAPPDATA%\\Programs\\amber-ide` package identity and an explicit valid
  `file:///C:/...` renderer URL for Electron 43. Interactive GUI, fresh-user
  install, every agent resume, alternate-screen attach, browser access, logoff,
  remain manual gates; one pre-final-package reboot restore passed. Current-main
  Linux, app, Pocket web, Windows cross-target, native Windows, NSIS, and packaged
  shell/Pi-supervisor smoke gates pass; desktop window close now tears down its
  utility client and suppresses reconnect. See
  `docs/superpowers/specs/2026-08-27-windows-verification.md`.

- [x] Native token router (2026-09-01) — `~/Projects/token-router` brought in as
  a first-class amber feature: one OpenAI-compatible endpoint on 127.0.0.1 in
  front of many providers, tried in a **user-ordered chain**, with a toolbar
  pill and an editing dialog. Spec:
  `docs/superpowers/specs/2026-09-01-token-router-design.md`; report
  `.reports/token-router.md`. **The daemon is untouched** — no protocol change,
  no new control message, no session involvement: the router is its own
  boot-managed service (`amber-router.service` / `com.amber-ide.router`) on its
  own listener, so a wedged upstream can never backpressure a pty. token-router
  was vendored NEAR-VERBATIM into `crates/router-core` + `crates/amber-router`
  (proxy, selector, SSE first-frame gate, key health, taxonomy) **with its 1.6k
  lines of tests**: rewriting that failover/streaming logic std-only was
  considered and rejected. That brings tokio/axum/reqwest-rustls into the
  workspace for the FIRST time — confined to the router binary; `amber` and
  `amberd` stay std-only. **`amber-router` does depend on the `amber` crate**,
  for the 0600 private-file helpers only (`write_user_private`'s Windows
  reparse/DACL checks, the race-safe create) — a deliberate size-for-safety
  trade, recorded rather than discovered at packaging. On top of the vendored
  code: config in `<state>/router.toml` (0600, **tmp+rename** — the in-place
  write `write_user_private` does would truncate a file holding every provider
  key on a crash), hot reload behind an `RwLock<Arc<AppState>>` so an edit never
  yanks the registry out from under an in-flight stream, a bearer-authed admin
  API, and its own token in `<state>/router-token`.
  **A slot is a provider** (name, base_url, key, model) and **slot order IS the
  failover order** for one implicit `auto` alias; each slot also gets a
  single-entry alias so a caller can pin it. Slots carry a **stable `id`**,
  which is load-bearing, not bookkeeping: the dialog only ever sees a masked
  key, so a save round-trips a blank one meaning "unchanged", and under
  name-matching a rename is indistinguishable from a new slot — renaming would
  silently drop the credential. `store::ensure_ids` migrates legacy id-less
  configs once. **Pi ignores `OPENAI_BASE_URL`** (verified in the installed
  0.84.4 bundle: the only base-URL env vars it reads are the Azure trio), so
  registration is an amber-OWNED entry in `~/.pi/agent/models.json` — every
  other provider preserved byte-for-byte — whose `apiKey` is Pi's `!<command>`
  escape reading the 0600 token file, so **the token is never copied and
  rotation needs no re-registration**. Pi's `models` entries must be OBJECTS;
  id strings make Pi discard the whole file with a warning. No supervisor/argv
  change: a Pi pane launches exactly as before and the user selects the
  provider. Claude/Codex/Grok/OpenCode are deliberately out of scope (env
  injection through `manager.rs`'s spawn env is a much larger blast radius).
  App: `shared/routerStatus.ts` (with `managed` from day one — the web build
  hides the pill rather than painting it red), `main/routerService.ts`,
  IPC + preload, `RouterPanel.tsx` on the repo's own `.help-overlay`/
  `.help-card` shell, ↑/↓ reorder rather than drag. **Slot editing goes through
  `amber ctl router slots|set-slots|key`, not the admin API, so the bearer token
  never enters the desktop process or an IPC trace.** Gates: Rust workspace
  green ×2 + clippy `--workspace --all-targets` clean, app **711 tests** +
  typecheck + `build` + `build:web`. **Live-verified** against an isolated
  private daemon/router/upstream: failover past a 429
  (`x-router-attempts: beta#0:cooldown:429,alpha#0:success:200`), SSE arriving
  incrementally (400 ms apart, not one blob), reorder taking effect with no
  restart, 0600 on both secrets, status minting no token and leaking no key,
  401 unauthenticated, and **`pi --provider amber-router` returning a real
  answer through the chain**. In the live GUI (xvfb+CDP): pill, dialog on the
  real overlay classes, masked hints with no key anywhere in the DOM, **↑
  rewriting `router.toml` on disk**, Reveal behind its gesture, and no toolbar
  overflow at 1024/1100/1400 px. Seven bugs were found by testing and fixed —
  a disabled slot losing its model, Pi's object-vs-string models, the legacy
  id migration, `has_key` never reaching the UI, a save sending camelCase,
  `rotate-token` claiming a restart that did not happen, and the non-atomic
  config write. **The static-musl release is now VERIFIED** (2026-09-01, see the usage
  entry below): `musl-tools` was installed, `scripts/dist.sh`'s Linux path was
  fixed to build `amber-router` at all (it only ever built `--bin amber`, so
  `app/scripts/dist.sh` always failed its "expected distributable amber-router"
  assertion — the AppImage was unbuildable on Linux, not merely unverified),
  and both binaries now come out `static-pie linked` and get bundled. Also unrun: the
  macOS/Windows unit paths (rendered + unit-tested only), `enable`/`disable`
  against a real systemd, and the Windows CI binary assertion, which now needs
  to cover three binaries and newly exercises `ring` on MSVC. Hosted `/app`
  (desktop view) uses the same pill/dialog: `amber web` proxies
  `/api/router/*` over the session cookie; the router bearer token never
  enters the browser, and plaintext keys only on the explicit reveal GET.
  The proxy itself stays loopback-only.

- [x] Agent usage-limit tracking (2026-09-01) — "how much of my plan is left
  this week", inside amber. Spec:
  `docs/superpowers/specs/2026-09-01-usage-limit-tracking-design.md`; plan:
  `docs/superpowers/plans/2026-09-01-usage-limit-tracking.md`; report
  `.reports/usage-limits.md`. **No new Cargo dependency**: the daemon owns a
  60 s poller (`crates/amber/src/usage.rs`, its own thread — never a connection
  read thread) that collects one `ProviderUsage` per provider into an
  `Arc<Mutex<..>>` cache, and the new additive `GetUsage` → `Usage` control
  pair answers from that cache, so the desktop, `amber ctl usage [--json]`, and
  Pocket/`amber web` all read one truth for the machine the sessions actually
  run on (app-local placement was rejected: a phone or SSH-remote window would
  have read the LOCAL `~/.claude`, i.e. the wrong machine's quota — the
  `resolveSocketPath` class of bug). **claude**: `GET
  https://api.anthropic.com/api/oauth/usage` with the user's own stored OAuth
  token — the call `/usage` itself makes, endpoint string found in the `claude`
  binary — reached by **invoking `curl`**, never by linking TLS: core rule #8
  constrains linking, not invoking, the same reading `login_path()` and the
  `systemctl --user show-environment` display-env fix already rest on. Parses
  the server-driven `limits[]` array in preference to `five_hour`/`seven_day`,
  and deliberately ignores the codename keys (`tangelo`, `iguana_necktie`,
  `nimbus_quill`, …) — unstable server-side experiment slots. The token is read
  per poll, passed only as a curl argv element, and never logged, persisted, or
  placed in any frame or HTTP body; an expired one yields `needs-auth` with NO
  spawn, because **amber never refreshes or mints the credential** (the mistake
  `load_token()` exists to avoid), and curl's stderr is never echoed since it
  can carry the request line. **codex**: the newest **non-null** `rate_limits`
  across `~/.codex/sessions/**/rollout-*.jsonl` — "newest file" is the wrong
  rule, the current rollout is usually all-null. **The bug live testing caught
  and no unit test could:** codex has moved that block between releases —
  older rollouts nest it at `payload.info.rate_limits`, current ones write it
  as `info`'s SIBLING at `payload.rate_limits` — so the first implementation
  reported "no codex usage recorded yet" on a box with 196 populated files;
  now an ordered `RATE_LIMIT_PATHS` list with a regression test built from the
  real line. A `resets_at` in the past renders `stale` ("window rolled"), never
  the number it measured. **grok**: nothing exists to read (no `x-ratelimit`
  string and no usage endpoint in its binary, no token/limit data in
  `~/.grok/logs`, sessions are an FTS sqlite index; its `rate_limit` string is
  a hook/error EVENT name), so it gets a row that says so — and its quota is
  **not** inferred from pane bytes, the antipattern the Pocket pass ruled out.
  **No derived percentages anywhere**: a gauge is rendered only from a number
  the provider itself reports, and the wire carries USED percent with the UI
  deriving "remaining". App: `shared/usageView.ts` (pure), toolbar pill +
  `UsagePanel` on the repo's own `.help-overlay`/`.help-card` shell, hidden
  outright when nothing is known (the web build's permanently-red remote pill
  is the lesson), pill polling 60 s / open dialog 15 s; a compact Pocket row.
  `amber web` gains its own 60 s `GetUsage` tick and authenticated
  `GET /api/usage` — **the browser control whitelist is NOT widened**, so no
  new `ControlMsg` becomes socket-reachable (a test enumerates every
  `BrowserMsg` to prove it). `Usage` is never broadcast to watchers. Gates:
  Rust 813 tests ×2 + clippy clean, app 744 tests + typecheck + Electron and
  web builds green. **Live-verified** on an isolated private daemon + private
  `amber web`: claude matched its own endpoint exactly (56.0/6.0, `resets_at`
  epochs correct), codex read the real record with its rolled 5 h window shown
  as words, `needs-auth` surfaced without touching the real credential and left
  codex unaffected, zero token strings in any output, and `/api/usage` 401 → 204
  → 200 across the cookie boundary. **A running daemon must be restarted to
  answer `GetUsage`.** An older one does NOT reply `Error` (an early draft of
  this entry said so and was wrong): its strict decoder rejects the unknown
  variant BEFORE the match, so the connection's forward-compat path
  log-and-skips and nothing comes back at all — measured on the live 2026-08
  daemon, which logs a ~1 KB `skipping undecodable control frame` line per poll
  until it is restarted. The pill stays hidden (never a zero), `/api/usage`
  serves `{"providers":[]}`, and the CLI times out at 5 s and now names the
  cause instead of just saying "timed out". Still open: real-phone and
  macOS/Windows verification, and a live render of the pill (the deployed
  bundle contains it; it cannot paint until the daemon restarts).

- [x] Deploy tooling fixes (2026-09-01, found while deploying the above) — two
  bugs that made a deploy LOOK successful. (a) `scripts/relaunch-app-linux.sh`
  stopped processes whose argv[0] basename is `amber-ide-app`, but
  electron-builder names the executable **`amber-ide`** — so the stop-loop
  matched nothing, the replacement it launched lost Electron's single-instance
  race and exited, the OLD client kept running, and the script printed
  `==> launched …`. Observed live: after a "successful" relaunch the mounted
  AppImage still carried the previous bundle. Now matches both names via
  `is_amber_main`, with a regression test that starts a real binary under each
  name (a `#!`-script's `/proc` cmdline starts with the INTERPRETER, so a fake
  built that way would pass against the broken script) — mutation-checked: the
  test exits 1 against the pre-fix script. (b) `scripts/dist.sh`'s `build_linux`
  never built `amber-router`, so `app/scripts/dist.sh` could not bundle it; it
  now builds both binaries and resolves the musl C compiler `ring` needs
  (`x86_64-linux-musl-gcc` or `musl-gcc`), failing with an actionable message
  rather than cc-rs's "failed to find tool".

- [x] Durable friendly pane/session titles + picker (2026-09-04) — daemon-owned
  optional titles are validated with the same Unicode White_Space trim (U+FEFF
  preserved), printable controls rejected, and a ≤120 UTF-8-byte cap. They are
  persisted in `SessionMeta`, kept across identity renames, exposed through
  `amber ls`, `amber title`/`set-title`, desktop IPC, and the authenticated web
  protocol. `TitleSet` is emitted only after persistence; title-bearing creates
  require both Created and TitleSet, with bounded old-daemon errors. Electron
  app-local browser/editor titles live in the sidecar and portable `.amberws`
  files; daemon titles round-trip through workspace load.
  Headers, session cleanup rows, command-center cards, handoff metadata, and
  the searchable pane picker prefer the friendly title over live OSC/file/cwd
  fallbacks. The picker has a toolbar entry, command-palette action, and
  Cmd/Ctrl+Shift+O chord; title editing uses a renderer dialog (not Electron's
  unsupported `window.prompt`). Mobile/web lists, mosaic tiles, filtering, and
  title editing use the same daemon truth. Gates: `cargo test --workspace --all-targets`
  passed, clippy `-D warnings` clean, app **773** tests passed (one deferred
  live-daemon test), TypeScript, Electron, and web builds green. Private daemon
  CLI, authenticated websocket title-create/set/clear, and API title smoke
  passed; desktop CDP verified
  picker labels/search, title rename, cross-workspace zoom clearing, focus, and
  Escape dismissal. Still manual: real-phone touch/device verification.

- [x] Freebuff froze the React web build (2026-09-02) — typing `freebuff` in
  an `amber web` /app pane rendered nothing, Ctrl-C did nothing, the pane had
  to be closed; memory pills kept updating (the control link was fine). Root
  cause was NOT transport or the daemon: esbuild <=0.28.1 minify dropped the
  backing declaration from `@xterm/xterm`'s `requestMode` enum
  (`let r; ... (r||={})` became `(void 0||(s={}))`), so any program sending
  `CSI ? n $ p` (DECRQM) — freebuff/OpenTUI poll mode 2026 at startup — threw
  `ReferenceError: s is not defined` INSIDE `WriteBuffer._innerWrite`, which
  killed the write loop mid-chunk with no reschedule: the pane's render
  pipeline died while keystrokes still reached the pty. The desktop renderer
  never ran the buggy path (electron-vite passes no explicit target, so no
  legacy lowerings), which is why only amber web froze. Fix: npm
  `overrides.esbuild = ^0.28.2` (verified emitting `let s;...(s||={})`) and
  web build `target: 'es2022'` (0.28+ refuses to lower destructuring for the
  old chain; the hosted client only reaches the owner's own tailnet
  browsers). Gates: typecheck + 747 app tests + electron build + build:web
  green. **Live-verified** via CDP against the real daemon: freebuff renders
  its full TUI in /app and Ctrl-C exits cleanly back to the prompt.

- [x] Browser host uniform input generations (2026-09-04) — Electron has no
  trustworthy physical/CDP source marker, so every `before-input-event` and
  `before-mouse-event` callback advances generation; signature/token suppression
  was removed. Host validates the prepared generation immediately before the
  first irreversible dispatch, increments before it, accepts later input or
  navigation increments, and reports the final generation plus interleaving.
  The adapter carries typed `dispatched` state; partial failures become
  `ACTION_FAILED_NO_ROLLBACK` with current context, `retryable:false`, and a
  fresh-snapshot instruction through the broker and generated Pi result. The
  production code validated here is pinned to `c5b87c8`; `e856624` is the
  documentation/report HEAD from which the follow-up validation started. The
  follow-up adds tests and verifier/report metadata only—no production daemon
  behavior or package artifact is silently attributed to the docs commits.
  Fresh isolated gates report app 1003 passed/1 intentional skip, Rust 821
  passed/1 delegated-cgroup ignore, strict typecheck/build/web build/Clippy,
  and the Pi v7 verifier against a c5-built private Amber binary. The
  reviewed P2 follow-up is TDD-closed: Pi partial failures are parsed exactly,
  queued stale-generation dispatch is rejected before the adapter, and drag/
  type/fill callbacks advance generations monotonically without false stale
  errors. Linux package input evidence uses Xvfb/XTest only; it is not
  physical-hardware
  evidence. External deployed-reader, macOS, and physical/manual gates remain
  open; the independent review is PASS WITH FIXES with its P2 follow-ups
  recorded in the validation report.

- [x] Resident review follow-up (2026-09-05; implementation complete, direct
  post-reboot signoff at user request) — remote tunnels register immediately after spawn, including
  pending opens, and share one bounded cleanup-once promise across window close,
  compat restart, normal Quit, and force Quit; the quit fence rejects late opens
  and failed/deferred window creation cannot orphan a child or runtime directory.
  Host-disabled Linux and Windows Quit skips browser-host inhibit/POSIX UID work
  while still awaiting tunnel cleanup. Tunnel readiness now owns and clears all
  timers/listeners on success, failure, and timeout, drains stderr after a fixed
  cap, and has terminal-outcome tests. README browser/web behavior is current;
  no physical explicit-Quit proof is claimed. Direct post-reboot validation
  additionally fixed the approval-panel resize race (`e53905e`): queued show
  preserves an already acknowledged approval surface, while hide and initial
  show remain fail-closed. Fresh gates: app 1026/1 skip, Rust 821/1 ignore,
  typecheck, Clippy, Electron/web/AppImage builds and pinned Pi 0.81 verifier.
  Private packaged tests prove broker sharing/revocation, visible approval and
  approved click, close/five concurrent reopens, and real Quit MenuItem callback
  exit with SSH child/socket cleanup. This is inspector/Xvfb evidence, not a
  physical menu gesture or a new independent review. All worktrees and essential
  evidence now live on persistent storage. Current report:
  `.reports/tab-browser-host-direct-final.md`. Deployed-reader, macOS, physical
  input, Pi 0.85, and Windows native gates remain open; `mergeReady` stays false.

- portable-pty: drop the local `slave` after `spawn_command` so the reader sees
  EOF on child exit; keep `master` alive; the reader is a **blocking**
  `std::io::Read` (dedicated thread); `take_writer()` is one-shot;
  `clone_killer()` for out-of-band kill.
- A TUI (claude) respawned **detached at boot** must get a real pty size (never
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
  Unit-test the pure parts (ring, proto, state, claude argv/hook); integration
  tests for the daemon/supervisor use fake stubs, not mocks.
- Work in a git worktree; conventional commits at each milestone; keep
  `cargo clippy --workspace --all-targets` clean.
- If anything conflicts with these core rules, **stop and ask** instead of
  deviating.
