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
| Rust workspace | 1440 passed (lib 968, other crates 299, integration 173). One `resume_attach` test failed once while all suites ran at once, see below |
| Rust, delegated control groups | 15 passed |
| clippy, warnings as errors | clean |
| App | 1723 passed, 1 skipped |
| typecheck, `build`, `build:web` | clean |
| crash replay | shape 1 passed; shape 2 passed 8 of 11 times, with the released binary 8 of 9, see below |
| macOS (arm64), `cargo check` | compiles |
| Windows (gnu), `cargo check` | compiles once the error that main also has in `layout_cas.rs:272` is patched |

`a_replacement_attach_never_receives_a_superseded_forwarders_queued_chunk` in
`resume_attach` is sensitive to load. With 24 busy loops on 20 cores it failed 6
of 150 times here and 16 of 150 times with main's build. This branch doesn't
change the code it tests.

Shape 2 of the crash replay fails its check "report_correct" now and then, with
the released binary too: memory stays just below the limit after the right pane
was paused, so a second notice about memory outside Amber follows. Nothing
outside was killed in any of the 20 runs. In the 19 whose figures were kept, the
right pane was paused within 250 ms and the desktop stood still for at most
72 ms.

## After the independent review

The reviewer found nothing critical and four important problems. All were
reproduced, got a test that failed first, and are fixed:

| Problem | Now |
|---|---|
| When no thread could be started, the accept loop ended the daemon and every session | the request is refused, the daemon goes on |
| On phones, buttons in sheets did nothing after the forward gesture or a reload | they work |
| A script on a drive that doesn't answer blocked all lists and could swallow "End" | that list comes after one second without the details, everything else at once |
| After Continue, a shell's command stopped again or went on in the background without a word | the answer says "Type fg in the pane" |

Also fixed: `amber top` advised a restart when the daemon was only slow; a
successful End could read "already ended"; Force end reached the parent first,
so the kernel briefly continued the paused children.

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
