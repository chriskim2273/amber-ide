# Task manager for panes and processes

Status: design approved in conversation on 2026-12-24, including ending
processes from a browser or phone. This document writes it down. It builds on
`2026-12-24-amber-memory-ownership-design.md`, which must be merged first.
Points marked **(my call)** were not discussed.

## Why

When the machine gets slow, the user can't see which pane is responsible, or
which process inside it, without leaving Amber. The Resource manager lists panes
only. It shows memory but no CPU, and it can end a whole pane but not the one
process that misbehaves. The browser version shows less than the desktop.

## Goals

- Every pane with its CPU, memory, swap, number of processes, state and a short
  history.
- Every process inside a pane, as a tree.
- Act on a pane, a tab, a process, or a process with everything it started.
- The same information and actions on the desktop, in the browser and on a
  phone, plus `amber top` in a terminal.
- Processes left behind by a job are easy to find.

## Not included

- Ending anything outside Amber's panes. Other apps are shown, never touched.
- Changing process priority.
- Reading the two weeks of recorded memory history. That is stage 5 of the
  memory design.
- Windows. The code must compile there and say that the list is unavailable.

## Approaches

| Approach | Trade-off |
|---|---|
| **The daemon collects, all clients show it (chosen)** | One source for desktop, phone, SSH windows and terminal. Needs new messages |
| The desktop app reads `/proc` itself | Less work, but shows the wrong machine over SSH and nothing in a browser |
| Open `htop` in a pane | Free, but it doesn't know panes, shows full command lines and is unusable on a phone |

The existing Resource manager becomes the Task manager. There is no second
dialog.

## What the user sees

```
Task manager                                    [search…]  [×]
CPU ▇▇▇▁ 41%     Memory ▇▇▇▇▇▁ 19.2 of 31.1 GB     Swap 0.4 GB
[All] [Agents] [Shells] [Paused or frozen] [Left behind]   ☐ Group by tab

 Pane                      State      CPU ▾    Memory         Processes
▾ #3 api server · claude   Running    212% ▂▆█  2.1 of 8 GB ▂▃▅   14   ⋯
    claude            4101   3 h   ~/api            2%    410 MB        ⋯
    └ npm             5120  12 min ~/api            0%     60 MB        ⋯
      └ node vite     5133  12 min ~/api  :5173   208%    1.5 GB        ⋯
    ⚠ chromium        3977   2 h   ~/api  left behind  1%  120 MB       ⋯
▸ #1 ~/notes · shell       Running      0% ▁▁▁   12 MB of 8 GB ▁▁▁    1   ⋯

Other apps on this machine (can't be changed here)
  firefox  38%  3.4 GB  ·  docker 1f2e…  4%  1.1 GB
```

On a phone each pane is a card and each process a row. Actions open in a sheet
with buttons of at least 44 px.

- **CPU** is in percent of one core, as in `top`, so a pane can exceed 100%.
  The machine total is a share of all cores.
- **Memory of a pane** is what the pane can't give back: without cached files,
  the same number its limit dialog shows. Memory of a process is its resident
  size. The sum of the processes differs from the pane because processes share
  memory. A note in the window says so.
- **History** covers the last five minutes, one point every five seconds. The
  daemon records it all the time, so it's there when the window opens.
- **Name of a process** is its program name. For interpreters such as `node` and
  `python3`, the file name of the script is added when that script exists,
  because "node" alone doesn't identify anything **(my call)**. Arguments,
  environment and full command lines are never read into a message, log or file:
  they can hold passwords.
- **Left behind** marks a process in a pane whose parent is gone, so that
  neither the pane's shell nor its agent is above it.
- **Ports** are the TCP ports a process listens on.
- Search matches pane title, folder, kind, program name, process number and
  port. A match inside a pane opens that pane.
- Sort by CPU, memory, name or number of processes. The order holds still while
  the pointer or a finger is on the list, so that a click hits the intended row
  **(my call)**.

## Actions

| On a pane | |
|---|---|
| Show | Go to the pane |
| Freeze, Unfreeze | As today |
| Protect, Unprotect | As today |
| Memory limit… | The dialog from the memory design |
| Close | Asks first |

A tab offers Freeze, Unfreeze and Close for all its panes. The existing review
of agents that use a lot of memory stays.

| On a process | Signal | Asks first |
|---|---|---|
| Interrupt (like Ctrl-C) | `SIGINT` | yes |
| Pause | `SIGSTOP` | no |
| Continue | `SIGCONT` | no |
| End | `SIGTERM` | yes |
| Force end | `SIGKILL` | yes, and says that unsaved work is lost |

Each one is available for the process alone or **with everything it started**.
Force end is offered in the first menu as well as after an End that had no
effect within five seconds.

The question names the program, its pane and the number of processes affected.
Two processes need their own wording:

- **The agent of a pane:** ending it makes Amber start it again with the same
  conversation. The dialog says so and offers Freeze instead.
- **The shell of a pane:** ending it closes the pane.

A paused process stays paused until someone continues it. Its row says "Paused",
and the pane counts as "Paused or frozen" in the filter.

## Safety

The daemon, not the client, decides whether an action is allowed:

1. The request names the pane, the process number and the start time shown in the
   list.
2. The daemon opens a handle to the process (`pidfd_open`) first, then checks
   that the start time matches and that the process is in that pane's own
   control group. Because the signal goes through the handle, it can't reach
   another process that took over the number.
3. If any check fails, nothing is sent and the answer is "That process has
   already ended" or "That process doesn't belong to this pane".
4. Without control groups, such as on macOS or when systemd delegates none,
   membership means being a descendant of the pane's own process. Left-behind
   processes can't be told apart there, so they aren't listed.

"With everything it started" collects the tree in the daemon at that moment and
repeats until no new process appears, at most five times. Force end pauses the
tree first, so that it can't grow while it's being ended.

The browser gets exactly two new messages: ask for the list, and act on one
process of one pane. They are behind the same login as everything else. The
daemon applies the same checks to all clients. Every action is written to the
event journal with program name, pane and action.

A pane that is paused for lack of memory accepts only End and Force end: other
signals would take effect later, when nobody expects them. Its screen already
offers Continue.

## How it works

**Collecting.** A new module in the daemon keeps the numbers.

- All the time: every five seconds, one CPU and one memory reading per pane from
  its control group. This is two small files per pane, and 60 points are kept.
- Only while someone is watching: a full list at most every two seconds, shared
  by all clients. Watching ends ten seconds after the last request.
- Folder, script name and ports are read only for panes the client has opened or
  searches in. Reading ports means looking through a process's open files, which
  is too slow for every process.
- At most 500 processes per pane are listed, the largest first. The window says
  how many are missing.

**Messages.** `GetTasks { open: [pane…] }` is answered on that connection only
with `Tasks { report }`. `TaskAction { pane, pid, start_time, whole_tree,
action }` is answered with `TaskActionDone` or a readable error. Both are new
and announced with the capability `task-manager`. An old app never sees them.
With an old daemon the new app shows today's list of panes and hides the rest.

Collecting and acting run on their own thread, never on the one that reads a
client's connection.

**Clients.** Desktop and browser use the same React component. The simple phone
page gets a plain list with the same actions. `amber top` shows the same data in
a terminal with keys for sort, open, end and quit. `amber top --once` prints one
table and `--json` one report, for scripts.

## Platforms

| | Linux | macOS | Windows |
|---|---|---|---|
| Panes, memory, processes, actions | yes | yes | no |
| CPU | yes | per process, summed per pane | no |
| Swap, left behind, other apps, ports | yes | no | no |

Fields that a platform can't measure are left out, never shown as zero.

## Tests

- Trees, left-behind detection, CPU percentages, search and sorting are pure
  functions with unit tests.
- Real processes in a delegated control group: each action reaches exactly the
  chosen process or tree. A process of another pane, one outside Amber, a wrong
  start time and a pane name that doesn't exist are refused.
- A tree that keeps starting new processes is ended completely.
- An argument that looks like a password appears in no message, log or file.
- Idle cost with 20 panes: the daemon may use at most 0.5% of one core more
  than before.
- Live checks on a private daemon: desktop, a 390×844 touch browser, the simple
  page, `amber top`, and old and new versions mixed.

## Changes made while planning

Reading the code showed that some details above don't work as written. Where
they differ, this section applies.

- **Ending an agent.** Today Amber treats an agent that is ended by a signal as
  crashed and starts a new conversation. It has to learn the difference, so that
  the same conversation continues as promised above.
- **Interrupting an agent** makes it quit and leaves a shell in the pane, as
  Ctrl-C does. The question says so.
- **Ending a pane's shell** uses `SIGHUP`, as when a terminal closes.
  Interactive shells ignore `SIGTERM`.
- **Ending or interrupting a paused process** also continues it. Otherwise it
  couldn't react.
- **Memory.** The limit dialog currently includes cached files. It will show the
  number without them, the same as the task manager.
- **Messages** carry a request number, because all browsers share one connection
  to the daemon. `TaskActionDone` also carries the error, so that it reaches only
  the client that asked.
- **Processes** are sent only for panes the client has opened. A search opens
  the panes it has to look into.
- **Without control groups** the history covers only the time the window has
  been open. Recording it all the time would mean reading every process on the
  machine every five seconds.
- **Continuing a paused command.** The shell takes the terminal back when its
  command is paused, and only the shell can return it. After Continue the answer
  says so when the command stopped again or goes on in the background: "Type fg
  in the pane". `TaskActionDone.error` can therefore come with processes that
  were reached.
- **Folder, script and ports** are looked up outside every lock and for at most
  one second. A drive that doesn't answer leaves them out, and holds up neither
  other lists nor actions.
- **Force end** reaches children before parents. Otherwise the kernel continues
  the paused children of a group that lost its parent.
