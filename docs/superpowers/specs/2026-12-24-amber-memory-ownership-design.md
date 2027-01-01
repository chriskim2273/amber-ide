# Amber owns pane memory: design

**Date:** 2026-12-24
**Status:** Approved by the user on 2026-12-24, including the calls listed near the end. Not built yet.
**Supersedes:** in `2026-08-13-amber-memory-containment-design.md`, the rule "no default
`MemoryMax`; Amber does not silently kill work" and the per-session soft limit. In
`2026-08-23-resource-pressure-guardian-design.md`, the rule that a separate balancer script owns
the machine-wide envelope.
**Builds on:** `docs/superpowers/plans/2026-12-20-amber-memory.md` (direct tool launch, lean tool
profile, detailed memory report, shadow recommendations).

## Why

The machine's memory climbs over days until it freezes and has to be restarted. The user asked for
the most complete fix, with no shortcuts.

There are two separate problems:

1. **The crash.** One pane's job grows quickly. Amber's per-pane limit is a soft limit, which slows
   the job down but never stops it. The whole machine stalls, and Linux then kills innocent apps.
2. **The climb.** Every open agent keeps about 740 MB, most of it helper programs (MCP servers).
   Nothing reliably puts finished agents to sleep, so the spare memory that would absorb a runaway
   job disappears.

### Evidence

Measured on this machine (31.1 GiB RAM, 24 GiB swap) on 2026-12-24.

| Finding | Evidence |
|---|---|
| One pane caused the repeat stall | Slot 44 peaked at 12.8 GB, hit its soft limit 2.1 million times and was fully stalled for 77 s. Other panes were near zero. |
| The wrong things were killed | `systemd-oomd` killed the amber window (253 µs of pressure), a `run-*.scope`, Wispr, then GNOME Shell. No amber pane was a candidate because amber marks them all "omit" or "avoid". |
| The desktop's protection does nothing | "Avoid" is set on `session.slice`, but the mark is not passed down to `org.gnome.Shell@wayland.service`. The slice's `MemoryMin` and `MemoryLow` have no effect in machine-wide shortage either, because every parent group has 0. The same is true of amber's 128 MiB protection for its own daemon. |
| Amber is about half of it | In the 35 minutes before the first crash amber held 10–14 GB and other apps held 12–15 GB. |
| The balancer adds stalls | It lowered amber's soft limit to 13.2 GB at 03:37:35. The test suites started at 03:38:46. |
| Amber's guardian never fired | It compares amber with its own 28 GiB budget, not with free memory. Its pressure path needs 120 s of sustained pressure. |
| Helpers dominate an idle agent | Claude itself is 90–97 MB. Its helpers are 637–650 MB in about 15 processes. |

The cause of the first crash (03:38) is inferred from timing. The repeat (04:03) was measured.

Small experiments, each in a throwaway 400 MB group:

| Setup | Result |
|---|---|
| Soft limit only (today) | The job never stopped, it only stalled |
| Soft limit 300 MB below hard limit 400 MB | Worst stall (2.1 s in 4.5 s). The hard limit was never reached |
| Hard limit, no swap | Job killed in 0.7 s, no measurable stall |
| Hard limit, 100 MB swap | Job killed in 1.1 s, 87 ms stall |
| Hard limit, unlimited swap | Never killed. Used 834 MB of swap |
| Hard limit, 20 small jobs, no marking | **The agent itself was killed** |
| Same, jobs marked as first to die | Agent survived, only jobs were killed |
| Pausing a group (`cgroup.freeze`) | Growth stopped within 0.1 s, resumed cleanly, and a paused group could still be killed |

This gives three rules: use a hard limit and no soft limit, always cap swap with it, and mark jobs
so the agent is not chosen.

## Goals

- One pane can never freeze the machine or cause another app to be killed.
- When something must die, it is the job that caused the problem. The agent, its conversation and
  the pane's history survive.
- Finished agents give their memory back before the machine runs short, and return to the same
  conversation when opened.
- An idle agent costs much less.
- After any incident, the user can see what used the memory.
- Amber is the only thing managing pane memory on this machine.

## Non-goals

- Limiting apps outside amber. Amber reacts to them but does not control them.
- Pausing and hard limits on macOS and Windows. They have no equivalent of Linux control groups.
  They get early freezing, smaller agents and history where the platform allows.
- Containing jobs that leave the pane through Docker or `systemd-run`.
- Finding or fixing leaks in other programs.

## Anti-goals

Any of these makes the work a failure even if the crash is gone:

- An agent is put to sleep in the middle of its work.
- A job is killed and the user isn't told what, where and how big.
- A paused pane stays stuck after amber restarts or crashes.
- Two controllers write the same limit.
- Amber edits the user's agent or MCP settings without being asked.

## Constraints

- The daemon stays the single source of truth. The app only sends requests and shows events.
- One pane is one session with one pty. No bytes are injected into a terminal.
- New protocol messages are additive and go only to clients that asked for them. Older apps and
  daemons keep working together.
- No new runtime dependency for `amber`.
- Terminal contents are never parsed to guess what an agent is doing.
- Command lines, environment values, prompts and replies are never logged or stored. Command lines
  on this machine have contained an access token.

## Approaches

| | What it is | Trade-off |
|---|---|---|
| **A. Amber manages it (chosen)** | All four layers below | Most work. Covers both the crash and the climb |
| B. Linux manages it | Hard limits and kill marks only | Small. Stops this crash, but the climb continues and jobs die with no explanation |
| C. Repair the scripts | Fix the balancer, freezer and guard scripts | Cheapest. Several controllers still compete, and all rely on the soft limits that failed |

The user picked A on 2026-12-24 after seeing all three.

## What the user decided

- Approach A, with its four layers. Containment ships first.
- Amber may kill a job that hits its pane's hard limit, and must always say so. This replaces "never
  silently kill work".
- The hard limit is about 8 GB per pane by default and adjustable, for jobs like Unreal builds.
- Below about 6 GB free, finished agents are frozen, oldest first. Protected panes are skipped.
- Below about 2.5 GB free, the fastest-growing pane is paused with **Continue**, **Stop biggest job**
  and **Freeze**.
- The old scripts are retired once a safe replay of both crashes passes.
- Pausing and hard limits are Linux-first.

---

## Layer 3: contain a runaway

### Hard limit per pane

Set on `session-<slot>/workload`, so the supervisor and the daemon are outside it:

- `memory.max` = the pane's limit. Default is 25% of RAM rounded to the nearest GiB, at least 2 GiB.
  That is 8 GiB here.
- `memory.swap.max` = one eighth of the limit (1 GiB here).
- `memory.high` = `max` on the session and its supervisor, which removes today's soft limit. On the
  workload it sits 16 to 32 MiB below the limit. Without that sliver, a job writing a file quickly
  fills the limit with unsaved data and something gets killed although nothing leaked (8 of 14 runs
  at 0.5 to 1 GiB, 0 of 16 with it). A real runaway is still stopped within about two seconds.
- `memory.oom.group` = 0, so Linux kills one job rather than the whole pane.

If a kernel or systemd version refuses any of these writes, the pane still starts, runs without a
limit and shows "limit unavailable".

**Changing the limit.** `amber limit <pane> <size|default>`, plus "Memory limit…" in the pane menu.
It applies immediately, is stored with the session, and survives rename, restart and reboot. The
largest allowed value is 75% of RAM. There is no "off", because off is today's behaviour. Lowering a
limit below current use is refused with the current figure, since it would kill something at once.

### Who dies first

Every process in a pane starts with the same kill priority (200), and Linux picks the biggest. With
many small workers, the agent can be the biggest.

The daemon therefore raises `oom_score_adj` on every process in the workload except the agent (or
the shell, in a shell pane):

```
margin = clamp(1.25 × agent memory ÷ pane limit × 1000, 100, 600)
job priority = agent priority + margin
```

It refreshes this every 2 s for panes above 25% of their limit. The margin is as small as will work,
because the same number also counts if the whole machine runs out: too large, and amber's jobs would
die for another app's leak.

### When a job is killed

The daemon watches `memory.events.local` on each workload. When `oom_kill` rises it:

1. Records what died. The kernel doesn't tell an ordinary user, so the daemon keeps a 1 s list of
   the largest processes for any pane above 50% of its limit and reports the one that vanished. The
   wording is "likely" unless exactly one disappeared.
2. Writes a recovery event, sends a desktop notification and shows a notice in the pane:

```
┌ #44 agent-hub ─────────────────────────────────────────────┐
│ Amber stopped a job: vitest, about 5.1 GB.                 │
│ This pane reached its 8 GB limit. The agent is still       │
│ running.                 [Raise limit to 16 GB]  [Dismiss] │
└────────────────────────────────────────────────────────────┘
```

If the agent itself died, the supervisor clears leftover jobs and resumes the same conversation.
This doesn't count as an agent crash. After two such deaths in 10 minutes the pane is parked with an
explanation instead of looping.

### Emergency pause

A guard thread in the daemon reads the machine's free memory (`MemAvailable`) every second, and every
250 ms once it is below 25%.

Below **8% free** (2.5 GB here) it adds up what the panes grew over the last 3 s. If that is at least
half of the drop, and at least 256 MB, it pauses the pane that grew fastest. Otherwise the cause is
outside amber, so no pane is paused and the notice names the largest outside app. It pauses at most
one pane every 2 s, for as long as memory keeps falling.

- The panes count together because ten test runners in ten panes use up the memory just as one does.
- Below 2 GB free the 256 MB shrink to an eighth of what is left, so a slow leak is caught as well.
- A pane that the user let continue doesn't count, or a bystander would be paused in its place.
- The same goes for a protected pane, for as long as it is protected. Protecting a paused pane resumes
  it.

Pausing writes `cgroup.freeze` on the workload. Nothing is lost. Input is blocked, as it is for
frozen panes.

```
┌ #44 agent-hub ─────────────────────────────────────────────┐
│ ⏸ Paused: the machine is almost out of memory              │
│ This pane grew 6.2 GB in 40 seconds and holds 7.4 GB.      │
│ Biggest job: vitest, 5.1 GB                                │
│       [Continue]   [Stop biggest job]   [Freeze]           │
└────────────────────────────────────────────────────────────┘
```

| Action | Effect |
|---|---|
| Continue | Resumes. Can't be paused again for 60 s. The hard limit still applies |
| Stop biggest job | Kills the job shown, with everything it has started since, then resumes the pane |
| Freeze | Agent panes with a recorded conversation only. Same as today's freeze |

Each choice names the pause it was made for (`since`). A tap that arrives late, when the pane has been
paused again for another reason, is refused.

The pane resumes by itself once free memory has been above 25% for 10 s. After three automatic
resumes in 10 minutes it waits for the user. The same actions work on the phone.

**A pause must never leave a pane stuck.** The pause flag is cleared on daemon start, on daemon
shutdown, and before any relaunch, suspend, kill or rename. The relaunch case matters most: a new
process placed in a paused group starts paused. `amber ctl thaw-all` clears every flag directly on
disk and works when the daemon is down.

### Keeping the guard alive

The guard is useless if it is swapped out when needed. It opens its control files in advance, reuses
its buffers, does no disk writes on the decision path, and locks its own code and stack in memory.
It does not lock the whole daemon, which has about 240 threads and could exceed the lock limit.

### If Linux still has to act

- Workloads lose their "avoid" mark, so `systemd-oomd` can choose the pane causing the pressure. The
  daemon, session parents and supervisors keep "omit".
- If a whole workload is killed this way, the supervisor resumes the conversation and the event is
  reported the same way.

## Layer 2: free memory early

### Knowing an agent has finished

Amber can't tell this today; its idle check is hardcoded to "not verified". Agents can report it:

| Agent | Signal | Trust |
|---|---|---|
| Claude | `Stop` hook, with lists of background tasks and scheduled wake-ups | Finished only if both lists are present and empty |
| Codex | `Stop` hook | Finished, subject to the extra-job check below |
| OpenCode | `session.idle` plugin event | Same |
| Pi | `agent_settled` extension event | Same |
| Grok, Hermes, Muse, agents started by hand | None verified | Never frozen automatically |

`UserPromptSubmit` (or the equivalent) means busy. Session start means finished, except when caused
by compaction, which happens mid-turn. Anything unclear, including an interrupted or failed turn,
means unknown, and **unknown is never frozen**.

The installed Claude (2.1.358) contains these signal names, but no real run has been tested yet.
Each agent's signal must pass a test with the real program before its automatic freezing is enabled.

Hook rules, because a mistake here breaks the agent:

- Claude's hooks go in the per-pane settings file amber already writes, so a nested Claude doesn't
  report for its parent.
- `amber hook` prints nothing for Claude, because `UserPromptSubmit` output is added to the
  conversation. For Codex `Stop` it prints `{}`.
- It always exits 0, within 1 s, even if the daemon is down.
- It forwards only the event name, the session id and two counts. Never the prompt or reply.
- The daemon ignores a report whose session id isn't the pane's recorded one.

### Which agents may be frozen

All must be true: a supervised agent with a recorded conversation; finished; not the pane in use or
being viewed on any device; not protected; not paused; nothing typed since it finished (freezing
would lose an unsent draft); and no extra job running.

"Extra job" means any process in the workload that isn't the agent or a helper started before the
first prompt. A dev server started during a turn keeps its pane awake.

### When

| Free memory | Action |
|---|---|
| Below 25% (7.8 GB) | Freeze agents finished for 3 hours or more. This is what the current timer script intends |
| Below 20% (6.2 GB) | Freeze agents finished for 5 minutes or more |

Longest finished goes first, one every 2 s, re-checking after each. It stops above 25%. Opening the
pane resumes the same conversation, as today.

The existing budget and pressure triggers stay but use this same check. Today the pressure trigger
only requires two minutes without the user typing (`host_pressure_candidates` in `manager.rs`), so it
can park an agent in the middle of a turn. After this it can't.

### Reboots and restarts

Automatically frozen agents currently all start again after a reboot, which is a surge of about
740 MB each. Instead:

- Automatic freezes are saved, and the pane comes back asleep until opened.
- Other agents start most recently used first, four at a time, while free memory is above 25%. The
  rest stay asleep until opened, or until memory allows.
- Shell panes always start.

## Layer 1: use less

- **See the cost.** `amber ctl tools` lists each helper, the file that defines it, its memory per
  pane and in total, and whether it runs through an `npx` or `uv` wrapper. It is read-only and never
  prints arguments or environment values.
- **Lean panes.** A "Tools: Standard / Lean" choice when creating an agent and in the pane menu,
  applied at the next launch. Lean starts Claude with no MCP helpers. The code exists but isn't
  connected. Standard stays the default, and Lean is offered only if the existing policy check allows
  it.
- **Settings changes, each shown first and applied only on a yes, with a backup:**
  - Move Supabase out of `~/.mcp.json`, which applies to every project under the home folder. 13
    projects already define it themselves.
  - Turn the Playwright and Chrome DevTools plugins off globally and on where needed.
  - Start the remaining helpers directly instead of through wrappers. In the December fixture that
    cut Node helpers from 281 to 51 MiB.

The first two account for about 390 MB of the 640 MB of helpers in each Claude pane.

## Layer 4: explain it

- **Recorder.** Every 30 s, and every second below 20% free, the daemon appends one record: free
  memory, swap and pressure; each running pane's memory; the five largest groups outside amber. It
  stores program names only.
- **Storage.** `<state>/memory-history/`, one file per day, 14 days, at most 64 MB. During an incident
  it is flushed to disk every 5 s so it survives a hard reset. A thread of its own writes it, so a
  slow disk never delays the rest of the watch.
- **After an unclean shutdown** the recovery center shows a summary, such as: "Before the last
  shutdown, #44 agent-hub grew from 0.7 to 12.8 GB in 3 minutes. Free memory reached 0.4 GB."
- **Views.** `amber ctl memory --history [--since 2h]`, and in the resource manager each pane's limit,
  recent trend and the reason for its last pause, freeze or kill.

## Interfaces

**Protocol.** New feature string `memory-guard`. Messages: `SetPaneMemoryLimit`, `ResolvePause`,
`WatchMemoryGuard`, `MemoryGuard` (pause, resume, kill and freeze events), `AgentTurn`,
`GetMemoryHistory` and `MemoryHistory`. `SessionInfo` gains optional `memory_limit_kb` and `paused`.
"Paused" is its own field, not a new `run_state`, because eight or more places interpret that text.

**Web and phone.** `ResolvePause` and `SetPaneMemoryLimit` join the allowed list, checked against live
sessions and the same bounds. `AgentTurn` is not reachable from a browser.

**Config** (`[memory]`), each switch independent:

| Key | Default |
|---|---|
| `pane_limit` / `pane_max_mb` | on / automatic (25% of RAM) |
| `emergency_pause` / `pause_below_pct` | on / 8 |
| `freeze_finished` / `freeze_below_pct` / `clear_above_pct` | on / 20 / 25 |
| `staged_restore` | on |
| `history` | on |

A value of the wrong type or out of range counts as missing: that setting uses its default, the others
stay as they are, and the daemon's log and `amber ctl doctor` name it. When a lower default limit is
set, a pane that uses more keeps its old limit until it fits, so no edit of a file kills a job.

`session_high_mb` is ignored and `amber ctl doctor` says so. `budget_mb` keeps working for people who
set it, but changing it no longer rewrites each session's limit (`set_memory_budget` does that today).

**Shipped service file.** `MemoryHigh=50%` becomes `MemoryMax=85%`, in both copies
(`infra/daemon/amber.service` and `serviceManager.ts`).

## This machine

None of this is in the repo. Each item needs the user's approval when its stage arrives. Scripts are
disabled, not deleted, and every changed file is backed up.

| Item | Change | Stage |
|---|---|---|
| `amber-codex-mem-balance` | Stop calling it from `chatgpt-cgroup-guard`. It rewrites amber's limits and kill marks every 2 s. Keep the part that moves ChatGPT's processes | 2 |
| `amber.service` drop-ins | `MemoryHigh=infinity`, `MemoryMax=26G` | 2 |
| `app.slice` | Remove `MemoryHigh=30G`, a soft limit over every app | 2 |
| GNOME Shell | Put the "avoid" mark on its own service. Add `MemoryLow=2G` to its three parent groups so its protection works (needs root) | 2 |
| Kernel anti-thrashing | `min_ttl_ms=1000`, kept across reboots (needs root) | 2 |
| `amber-idle-freeze.timer` | Disable. It ignores "protected" and refreezes the same three panes | 3 |
| `freeze-guard` | Already off. Leave off | – |

For the user, outside this project: `aquatic-studio-worker` restarted over 23,500 times last boot,
four `*-dispatch-worker-1` containers are crash-looping, and the exposed Supabase token needs
rotating.

## Order of work

Each stage is useful alone, is tested before release, and has its own switch.

| Stage | Contents | Undo |
|---|---|---|
| 1. Contain | Hard limit, job marking, kill reports, pause, recorder | Turn off `pane_limit` and `emergency_pause` |
| 2. Hand over | Retire the balancer, machine settings | Restore backups, re-enable the script |
| 3. Free early | Finished signals, automatic freezing, staged restore, retire the timer | Turn off `freeze_finished` and `staged_restore` |
| 4. Use less | Cost report, Lean panes, approved settings changes | Restore settings backup |
| 5. Explain | History views, crash summary, resource manager | Turn off `history` |

Until stage 2 the balancer still overrides amber's marks and limits, so stages 1 and 2 should be
released close together. Releasing any daemon change restarts every pane's process: agents resume
their conversations, but running jobs stop. Each release needs approval.

## Testing

Failing test first, for each behaviour. The decision logic (who to pause, who to freeze, margins,
thresholds) is pure code with injected readings, so no test needs a machine that is short of memory.

**The replay** runs a private daemon in its own group capped at 6 GB, with limits scaled down and free
memory calculated from that cap. It never touches the live daemon and takes about a minute.

- Shape 1: one agent starts 20 workers that together would reach twice the pane limit.
- Shape 2: the same, with half of the memory already held by processes outside amber.

It passes only if:

| Check | Pass |
|---|---|
| A stand-in desktop process that ticks every 50 ms | No gap over 500 ms |
| Processes killed outside the guilty pane | 0 |
| The agent | Alive, or resumed with the same conversation id |
| The pane's scrollback | Unchanged |
| Time from crossing the pause line to paused | Under 1 s |
| The report | Names the right pane and job |
| The same replay on today's build | Fails, which proves the test works |

Also required:

- Kill the daemon while a pane is paused. After restart, nothing is stuck.
- Freeze a paused pane, then resume it. The new agent must not start paused.
- For each supported agent, the real program: finish a turn, freeze, reopen, same conversation. Then
  a turn with a background task, which must not be frozen.
- An unsent draft, a dev server, a protected pane and a pane open on the phone each prevent freezing.
- An old app with the new daemon, and the new app with an old daemon.
- Full Rust and app suites, linting, type checks and builds.

**Success after two weeks of normal use:** no memory-related restart, no app outside amber killed, no
agent frozen mid-turn, and free memory not trending down across days in the recorded history.

## Known limits

- A pause stops growth but frees nothing. Recovery comes from freezing others or stopping the job.
- A long pause can drop an agent's network request. The agent should retry, but this is untested.
- Several panes just under their limits can still fill the machine. The pause covers that case, not
  the limit.
- Docker containers and `systemd-run` jobs aren't contained. The history shows them as outside
  groups.
- The experiments used 400 MB groups. A replay with the real 8 GB limit on 2026-12-24 (20 workers that
  wanted 16 GB, in a 10 GB box) held the pane at its limit. The longest gap of the stand-in desktop was
  69 ms, and the box was stalled for at most 4% of the time.
- The replay plays the part of `systemd-oomd` itself, by the same rules and with times scaled to the
  box. The real one watches the whole login session and might kill the user's own apps.
- Very sudden growth could beat the 250 ms check. The hard limit is the backstop.

## Calls made in this document

The user approved these with the design on 2026-12-24.

1. **Protected panes** are never frozen automatically, and the hard limit applies. Changed on
   2026-12-31 at the user's request: they are no longer paused either. The hard limit is all that stops
   a protected pane, so several of them together can still fill the machine.
2. **No "unlimited" setting.** The maximum is 75% of RAM.
3. **Agents may stay asleep after a reboot** until opened, if memory is short. This softens "restored
   exactly as they were": the pane, history and conversation are there, but the program starts later.
4. **Grok, Hermes and Muse panes** are no longer parked automatically at all, because amber can't tell
   whether they have finished. Agents started by hand in a shell never were.
5. **Paused panes resume by themselves** when memory recovers, up to three times in 10 minutes.
6. **The recorder ships in stage 1**, because stage 2 onward is judged with it.

## Left to the builder

Module layout; exact message fields; how the guard thread shares state with the manager; the
wording and styling of notices within the existing banner and overlay components; the history file
format; and how the replay injects free memory. `CLAUDE.md` needs its rules on persistence and
supervision updated with stages 1 and 3, along with the status list.
