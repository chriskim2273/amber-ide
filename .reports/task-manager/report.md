# Task manager: evidence

Branch `feat/task-manager`, 2026-12-24. Everything ran on private daemons with
their own state, socket and home folder. The live daemon was not touched.

## Idle cost

Six static daemons side by side, 20 shell panes each, no client, 60 seconds.
Percent of one core:

| | 1 | 2 | 3 |
|---|---|---|---|
| released (`3fd4a261`) | 0.51 | 0.64 | 0.56 |
| this branch | 0.79 | 0.64 | 0.68 |

Median difference 0.11, allowed were 0.5. With one client that asks every two
seconds for the list, the history and one open pane: 0.9 to 1.1. All use 6 MB.

## Mixed versions

| | Result |
|---|---|
| new app, released daemon | old figures and "Restart Amber to see CPU and processes here."; freeze, protect, limit and close are there |
| app from main, new daemon | its resource manager and typing work as before |
| new `amber web` and pages, released daemon | the same note in the app and on the simple page |

No daemon logged a message it couldn't read.

## Tests

| | Result |
|---|---|
| Rust workspace | 1434 passed, plus `pi_reboot`: failed once in the parallel run, then passed 3 of 3 alone (known to fail sometimes on main) |
| Rust, delegated control groups | 15 passed |
| clippy, warnings as errors | clean |
| App | 1721 passed, 1 skipped |
| typecheck, `build`, `build:web` | clean |
| crash replay, both shapes | passed (`replay-shape-*.json`) |
| macOS (arm64), `cargo check` | compiles |
| Windows (gnu), `cargo check` | compiles once the error that main also has in `layout_cas.rs:272` is patched |

## Looked at live

- App at 1400, 1024 and 700 px: no overflow, history lines, menus with keyboard
  and Escape, end with everything a process started, "Still running" with Force
  end, limit, close and freeze questions on top, grouping, search, Show.
- Phone browser, 390x844, 320x640 and 844x390, with real touch events: search,
  end a process, every Back step, all controls at least 44 px, no sideways
  scrolling. All other phone dialogs were walked through too, because they
  share the code for Back.
- Simple page: end a process with everything it started. A program named
  `<img src=x onerror=alert(1)>` shows as text. It asks every three seconds and
  not while hidden or closed.

## Not verified

- a real phone, and an agent signed in to a real account (a stand-in was used)
- macOS and Windows beyond compiling
