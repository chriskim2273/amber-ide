# amber

[![Latest release](https://img.shields.io/github/v/release/chriskim2273/amber-ide)](https://github.com/chriskim2273/amber-ide/releases/latest)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)

A terminal workspace (Warp/iTerm2-style) whose defining feature is **total
session persistence**: every pane, tab, workspace, and running Claude Code
conversation survives app crashes **and** machine reboots, restored exactly as
they were. For **macOS, Linux, and Windows** (Windows native release
verification is tracked explicitly below).

## Why

I built this because I used Warp, and every time it crashed I had to manually
restart all of my Claude Code sessions. I also dual-boot Linux and Windows — to
play games I have to reboot into Windows, and rebooting killed every session.
Losing that context, over and over, got old.

So amber is built around one idea: **your sessions are not the app's to lose.**
Close the app, crash the app, reboot the machine — the sessions keep going and
come back where you left them.

## Why "amber"

Amber is fossilized tree resin — it traps whatever falls into it and preserves
it, perfectly intact, for millions of years. An insect caught in amber looks
exactly as it did the moment it was trapped. That's the whole idea here: your
sessions get frozen in amber and come back exactly as they were, no matter what
happens to the app or the machine.

## How it works

The app is a disposable window. The real work happens in a long-lived
daemon (`amber`) that owns everything.

- **The `amber` daemon is the single source of truth.** It owns the ptys
  directly, holds session names, cwds, scrollback, and
  supervises processes. The Electron app is just a client — it holds zero
  authoritative state. Kill the app and the daemon (plus every session) keeps
  running; reopen and reattach.
- **Every pane is its own daemon session.** One pty, one process. Tabs and
  workspaces are encoded in the session name, so grouping survives a reboot with
  no app-side persistence.
- **Crash survival:** the daemon outlives every client.
- **Reboot survival:** the daemon snapshots session metadata + capped scrollback
  to disk on a timer *and* on `SIGTERM` (the pre-reboot final snapshot), then
  restores every session on start — deterministically, no `send-keys` replay.
- **Coding-agent sessions are supervised and resumed precisely.** Claude Code,
  OpenAI Codex, and Grok panes run through `amber run <name>`, which resumes the
  exact recorded conversation id and falls back to a shell so a pane never
  silently dies.

No tmux, no double terminal emulation. Raw pty bytes stream over a local Unix
socket on macOS/Linux or a current-user named pipe on Windows, straight to a
single xterm.js emulator.

## Features

**Persistence**
- Sessions survive **app crashes** (daemon outlives every client) and **machine
  reboots** (snapshot on a timer + a final one on `SIGTERM`, restored on start —
  no `send-keys` replay).
- Capped raw-byte scrollback preserved and replayed on restore.
- Split geometry, tab/workspace grouping, and pane titles all come back exactly.

**Terminal & panes**
- Real ptys owned by the daemon, raw bytes streamed to a single xterm.js +
  WebGL emulator (DOM-renderer fallback on WebGL context loss).
- Tabs and multiple workspaces, with a workspace switcher.
- Binary split layout — interactive split, drag-to-resize dividers, close.
- **Drag to rearrange panes** — drop on an edge to re-split, on the center to
  swap two panes.
- **Keyboard pane navigation** (Cmd/Ctrl+Shift+arrows) and a chord help overlay (`?`).
- **Pane zoom** (Cmd/Ctrl+Shift+M) and per-pane **scrollback search**
  (Cmd/Ctrl+Shift+F).
- Live OSC pane titles, per-pane font-size chords, header context menu
  (copy cwd, kind override).
- **Freeze/park a pane** with a note — input blocked, blurred, activity
  suppressed (display-only; daemon untouched).
- Background-tab **activity dots**; disconnected/reconnect banners with
  auto-backoff.
- Tab + workspace rename, tab close, drag-to-reorder tabs.

**Coding agents**
- Claude Code, OpenAI Codex, Grok, OpenCode, Nous Research Hermes, and Pi are supported supervised pane
  kinds. Their exact recorded conversations resume after agent crashes, unfreeze,
  daemon restart, and machine reboot.
- Pi's global extension records each rotating session id. Pi resumes only an
  exact recorded id with `pi --session <id>`; Amber never uses `-c` / `--continue`
  because panes can share a working directory.
- Codex remains its native terminal UI. Amber resolves the user-installed
  `codex` executable through the login shell; it does not bundle Codex or own
  authentication.
- In Codex, run `$claude-handoff <CLAUDE_SESSION_ID>` (or choose the skill from
  `/skills`) to import a read-only, provider-neutral handoff from a saved Claude
  Code task. Codex verifies the live worktree and continues in its own session;
  this does not convert or resume the Claude session natively.
- Supervised panes run unattended. Codex receives
  `--dangerously-bypass-approvals-and-sandbox` and
  `--dangerously-bypass-hook-trust`; use Amber only in directories where that
  trust level is acceptable.
- Run-state dots: agent / retrying / shell-fallback.

**Browser host**
- The optional desktop browser host uses a main-owned native `WebContentsView`
  rail beside the active tab; browser pages never receive Amber IPC, Node,
  filesystem, daemon, shell, or raw CDP authority.
- One tab can explicitly share its dedicated Amber browser with its Pi pane.
  Consequential browser actions require approval, and up to four browser
  renderers remain live; frozen pages are recreated from durable URL/profile
  intent after a host restart rather than pretending to preserve JavaScript
  heaps.
- Closing the GUI leaves the browser host resident so a later launch can reopen
  it. **Quit Amber IDE** drains and stops the host; **Quit amber daemon** is a
  separate action that stops terminal sessions. Browser hosting is currently a
  Linux/macOS rollout gate and is unavailable in compatibility mode and on
  Windows.

**Workspaces & continuity tools**
- Save/load a whole workspace (structure + scrollback) to a portable
  `.amberws` JSON file; capture reusable templates and named restore points.
- A keyboard-first command palette switches among every pane, tab, workspace,
  and common action.
- Search retained scrollback across daemon sessions without loading every ring
  into the renderer; selecting a result opens that pane's local find bar.
- Recovery history records restores, exits, supervision transitions, snapshots,
  and failures in a bounded daemon journal.
- Terminal bookmarks, reusable preset-input slots, activity/memory overview,
  desktop notifications, and bounded single-session handoff exports support
  long-running work. Preset slots type saved text into a chosen terminal but
  never send Enter.
- Explicitly reviewed `.amber.toml` files may declare pane kinds, folders, and
  split direction. They cannot run commands or escape their project root.
- Restore points recreate session structure and replay scrollback; they are not
  process-memory checkpoints and arbitrary programs do not resume after reboot.

**Task manager** — see what every pane is doing
- Open it from the workspace tools, the command palette or, on a phone, with
  **Tasks**. It lists every pane with its CPU, memory and number of processes,
  with a short history. Open a pane to see its processes, with ports, folders
  and what started what.
- Interrupt, pause, end or force-end one process, or it and everything it
  started. Amber asks first, and says when ending it closes the pane or
  restarts the agent. Only processes inside Amber's panes can be touched.
- Search by name, folder, process or port. Processes that outlived the command
  that started them are marked **left behind**.
- `amber top` shows the same in a terminal. `amber top --once` prints one table,
  `amber top --json` everything.
- Only program and script names are shown, never full command lines.
- macOS doesn't show ports, other apps or what was left behind, and its history
  starts when the window opens. On Windows only the panes are listed.

**Memory limits (Linux)** — one pane can't take the machine down
- Every pane has a hard memory limit: a quarter of RAM by default, at least
  2 GiB. When it is reached, Linux stops the biggest job in that pane. The agent,
  its conversation, the scrollback and every other pane go on, and Amber says
  what was stopped.
- Raise it for a big build in the pane menu, or with `amber limit 2 12G`.
  `amber limit 2` shows the limit, `amber limit 2 default` goes back.
- When the whole machine is almost out of memory, Amber pauses the pane that is
  growing fastest and offers **Continue**, **Stop biggest job** and, for agents,
  **Freeze**. The pane resumes by itself once there is room. If Amber itself is
  what failed, `amber ctl thaw-all` resumes every paused pane.
- Two weeks of memory use per pane and app are kept in the state folder, under
  `memory-history/`. It holds program names only, never command lines.
- Settings, in `config.toml` under `[memory]`. Changes take effect within seconds:

  | Key | Default | |
  |---|---|---|
  | `pane_limit` | `true` | Give every pane a hard limit |
  | `pane_max_mb` | a quarter of RAM | The default limit, 512 or more |
  | `emergency_pause` | `true` | Pause the fastest-growing pane when memory runs out |
  | `pause_below_pct` | `8` | Free memory, in percent, below which that happens |
  | `clear_above_pct` | `25` | Free memory, in percent, above which panes resume |
  | `history` | `true` | Record memory use |

  A value that can't be used counts as missing, and `amber ctl doctor` names it.
  A lower default limit waits for panes that already use more.

- Containers and `systemd-run` jobs started from a pane run outside it, so these
  limits don't cover them. macOS and Windows have no pane limits.

**CLI (`amber`)** — works standalone from any terminal
- `ls`, `create`, `attach` (newest or by name), `kill`, `rename`.
- `handoff <CLAUDE_SESSION_ID>` prints a read-only Claude-to-Codex task handoff.
- `attach` extras: `Ctrl-b d` tmux-style detach (remappable, `--no-prefix` to
  disable), OSC terminal title, a bottom status bar, and refusal to nest inside
  an existing amber pane.
- `ctl doctor` / `status` / `install` / `uninstall` / `snapshot-now`.

**Phone access — `amber web`**
- Open `/` for the lightweight client that follows the host grid. When the
  full web build is installed, `/app` opens Pocket on a phone or the workspace
  on desktop. With a configured sign-in gateway, bookmark the HTTPS address
  ending in `/app`. When prompted, sign in again at that address. A fresh link
  from **Remote access** is only needed for link-based access.
- Pocket starts in **Sessions**. Find a slot such as `#32`, a branch or a folder.
  Tap a row for **Focus**, or use **Mosaic** to see the current tab. Back leaves
  the session running. **Kill** ends it. **Closed panes** explains what can be
  reopened. Forget removes the history entry.
- **New** takes an absolute folder path on the host and a destination tab.
  Wait for confirmation. If the connection drops, check Sessions before
  repeating the request. A list marked **last known** is read-only. Input
  and session changes resume when the host confirms a fresh session list.
  Amber discards offline input and commands.
- Pinch on the session list, toolbar or a sheet to magnify the page. Start a
  two-finger drag inside a terminal to scroll its output. If a full-screen
  app ignores swipes, use Page Up or Page Down on the key bar. Ctrl applies
  to the next key.
  Focus actions include Find, Review and copy text, Paste and local text size.
  On `/app`, press Ctrl+Shift+F6 to move between the terminal and workspace
  controls. Screen reader mode is available in shortcuts and Focus actions.
- The authenticated browser control surface can open, create, kill, move/rename,
  freeze, unfreeze, and (for the hosted React `/app` build) resize sessions.
  Requests are validated at the server boundary; internal snapshot and
  supervisor-report operations remain unavailable. The hand-written `/` client
  follows the daemon's current grid and does not send resize messages.
- It is an ordinary daemon **client**; the daemon itself never touches the
  network. The server binds `127.0.0.1` only.
- An optional trusted sign-in gateway can bind one verified account to the
  whole workspace. Each independent user needs their own daemon and state root.
  To opt in, place `web-gateway.json` in the web state root (owner-only, mode
  `0600`) before starting the web service. Its JSON fields are `host` (exact
  public hostname, including a nonstandard port), `user` (exact identity from
  the sign-in service), and `key` (a separate random 32-byte value encoded as
  64 hex characters). Keep the key private to the local gateway and web service.
  The gateway must strip client identity and gateway headers, require MFA for
  the owner on every route including WebSocket upgrades, then forward the verified
  `Remote-User`, `Host` and `X-Forwarded-Host` set to the public host,
  `X-Forwarded-Proto` set to `https`, and `X-Amber-Gateway-Key` on the loopback
  hop. Drop browser cookies on that hop. The gateway decides when to prompt
  for sign-in again. The normal local and Tailscale flows remain available.
- Reach it from your phone over Tailscale:
  ```sh
  amber web --print-url          # prints http://127.0.0.1:7717/#t=<token>
  amber web &                    # or: amber ctl install --web
  tailscale serve --bg 7717      # real HTTPS, tailnet-only
  ```
  Open the printed URL on the phone (swap the host for your tailnet name). The
  token rides in the URL **fragment**, so it never reaches the server logs; the
  page exchanges it for an HttpOnly cookie and strips it from history.
- A browser-driven resize is bounded and can reflow a shared pty, so the desktop
  re-fits its panes when you return. The server still rejects degenerate or
  hostile dimensions.

**Platform & packaging**
- Linux AppImage / macOS dmg via electron-builder, with the static `amber`
  binary bundled.
- Windows has a native MSVC gate plus a verified per-user NSIS build. Packaged
  daemon/CLI startup, named-pipe RPC, session creation, and snapshotting pass on
  a native host. Interactive GUI, fresh-user install, agent resume, attach
  full-screen behavior, browser access, logoff, and reboot restore remain
  release-verification work; see
  [`2026-08-27-windows-verification.md`](docs/superpowers/specs/2026-08-27-windows-verification.md).
- First run does a **cargo-free install** — copies `amber` to `~/.local/bin`
  and writes a boot unit (systemd user unit on Linux, launchd agent on macOS).
- Linux "Install desktop shortcut" — icon + `.desktop` entry with taskbar-pin
  grouping.

## Stack

- **Daemon/CLI on Linux (x86_64):** [Blood](https://github.com/anomalyco/blood)
  — one static musl `amber`, ported from the Rust program and tested against it.
- **Daemon/CLI elsewhere:** Rust — universal `amber` on macOS, and native MSVC
  `amber.exe` plus windowless `amberd.exe` on Windows. `portable-pty`, `clap`,
  `nix`, `signal-hook`.
- **Router (`amber-router`):** Rust on every platform.
- **App:** Electron + electron-vite, TypeScript strict, React (chrome only),
  xterm.js + WebGL addon.
- **Protocol:** length-prefixed binary frames over platform-local IPC (Unix
  socket or current-user Windows named pipe) — serde control messages + raw
  data frames.

## Repo layout

- `blood/` — the Linux daemon, CLI and web server in Blood; `blood/build.sh`
  builds it. `blood-parity/` compares it with the Rust program.
- `crates/amber-core/` — ring buffer (scrollback), wire codec, atomic state store.
- `crates/amber/` — pty ownership, save/restore manager, socket daemon, attach
  client, Claude supervision, CLI.
- `app/` — the Electron client.
- `infra/daemon/` — systemd user unit, launchd agent, `install.sh`.
- `scripts/dist.sh` — static, universal, or native MSVC release builds.
- `docs/superpowers/specs/` — design specs.

## Download

**Linux (x86_64):** grab the latest AppImage from
[Releases](https://github.com/chriskim2273/amber-ide/releases/latest), then:

```bash
chmod +x amber-ide-*.AppImage
./amber-ide-*.AppImage
```

First launch installs the `amber` daemon to `~/.local/bin` and a systemd user
boot unit, so your sessions survive reboots.

**macOS (Apple Silicon + Intel):** grab the matching `.dmg` from
[Releases](https://github.com/chriskim2273/amber-ide/releases/latest) —
`amber-ide-*-arm64.dmg` for Apple Silicon, `amber-ide-*.dmg` for Intel (a
universal standalone `amber` binary is attached too). These builds were built
and added by **inbedby12**. They are unsigned, so on first launch right-click
the app and choose **Open** to get past Gatekeeper.

## Contributing / building from source

### Prerequisites

**1. Rust (stable)** — for the router, and for the daemon/CLI on macOS and
Windows. Install via [rustup](https://rustup.rs):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup component add clippy          # CI runs clippy -D warnings
```

The workspace tracks the **stable** toolchain (edition 2021).

On **Linux x86_64** the daemon/CLI is the Blood program. Its build, and every
release build, also needs the pinned Blood toolchain, Clang 16 or newer, and the
musl target + compiler:

```bash
./scripts/install-blood.sh           # into ~/.blood; add ~/.blood/bin to PATH
rustup target add x86_64-unknown-linux-musl
sudo apt install clang musl-tools binutils   # (Debian/Ubuntu)
```

The first build downloads one Blood package from GitHub (pinned by
`blood/package.lock`).

**2. Node.js (LTS) + npm** — for the Electron app. CI uses `lts/*`. Recommended
via [nvm](https://github.com/nvm-sh/nvm):

```bash
curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.1/install.sh | bash
nvm install --lts && nvm use --lts
```

**3. System tools** — `git`, and a C toolchain (`build-essential` on
Debian/Ubuntu; Xcode Command Line Tools on macOS) for native build steps.

> **Odd-kernel note:** on some Linux kernels the dev GUI needs
> `AMBER_NO_SANDBOX=1 AMBER_SOFTWARE_GL=1` to render (documented in `CLAUDE.md`).

**4. Agent CLIs (optional)** — install the provider binaries you plan to use.
Amber discovers `claude`, `codex`, `grok`, `opencode`, `hermes`, and `pi` through your login
shell. A missing provider only makes that pane fall back to a shell. `amber handoff`
requires Claude Code because Claude itself summarizes the saved session without
exposing its private transcript format.

### Build

Clone, then build each half:

```bash
git clone https://github.com/chriskim2273/amber-ide.git
cd amber-ide

# Daemon + CLI for Linux x86_64 (Blood), written to blood/amber
blood/build.sh --static
(cd blood && blood test --all-reaching)

# Daemon + CLI for macOS and Windows, and the router (Rust)
cargo build --workspace
cargo test  --workspace

# App (Electron)
cd app
npm ci             # or: npm install
npm run dev        # dev GUI
npm run dist       # packaged AppImage (Linux) / dmg (macOS)
```

### Before opening a PR

Mirror what CI checks — all must be green:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test  --workspace
(cd app && npm run typecheck && npx vitest run)
# Linux x86_64; the other steps are in the "blood (linux)" job of ci.yml
(cd blood && blood check && blood lint && blood test --all-reaching)
```

Work in a git worktree, use conventional commits, and follow the working
agreements in [`CLAUDE.md`](CLAUDE.md).

The `amber` CLI also stands alone — attach to any session from a plain terminal:

```bash
amber ls                    # list sessions
amber attach                # attach the newest live session
amber attach <name>         # attach a specific one  (Ctrl-b d to detach)
amber attach 2              # attach by the slot `amber ls` prints
amber kill 2                # kill by slot or name
amber freeze 2              # park an agent session (unfreeze to resume)
amber limit 2 12G           # let pane 2 use up to 12 GiB
amber top                   # what every pane uses; end single processes
amber ctl status            # daemon health
```

## Status

Early — `v0.0.2`, single-developer project. The daemon spine, Claude Code,
Codex, Grok, OpenCode, Hermes, and Pi supervision, reboot restore, and the full Electron IDE surface
(tabs, workspaces, splits, drag-to-rearrange, browser rail, workspace
save/load) work through automated coverage; live GUI verification remains
feature-specific. See the build-status checklist at the bottom of
[`CLAUDE.md`](CLAUDE.md) for the detailed per-slice state.

## License

[GPL-3.0](LICENSE) © 2026 chriskim2273. Use, modify, and redistribute freely —
derivatives must stay open under the same license.

## Out of scope

Floating panes, multiplexing inside a session, an SSH connection manager, an
AI chat UI, heavy theming.
