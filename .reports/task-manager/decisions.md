# Task manager: decisions made while building

Every decision that the plan left open or that differs from it, in order, with
what it costs if it was wrong. Then the known small gaps.

## Task 1

- TS `Tasks.report` is `TasksReport | null` (null = not readable) — Task 10 needs a Tasks event without a report — cost if wrong: one extra null check.
- no arm added in the daemon match, it already ends in `_ => {}` — cost: none.

## Task 2

- option rules for scripts depend on the interpreter (`bash -e x.sh` names x.sh, clusters like `-lc`, `-ne` end the search, `--rcfile/--init-file/-o` skip a value) instead of the plan's one flat list — the flat list missed `bash -e x.sh` and would have named files after `bash -lc` — cost if wrong: a script name missing or shown, never an argument.
- no script name on macOS (needs KERN_PROCARGS2, not testable here) — cost: "node" stays "node" there.

## Task 3

- `largest` takes the main process too, so it stays listed however small it is — a pane with 500 larger jobs would hide the agent — cost: none.

## Task 4

- 64 requests at once and 16 per connection instead of 16 in total — with 16 in total one stuck client could take every place for 8 s — cost if wrong: a few more waiting threads.
- without control groups `amber run` is not a member of an agent pane, same as with them — otherwise it would be shown as the main process — cost: none.
- a program named after its script is shown once, with the full script name (Linux cuts names after 15 bytes) — cost: none.
- CPU that can't be measured is absent, also when the processes themselves could be summed — mixing two ways of counting would make the number jump — cost: "–" in rare cases.

## Task 5

- an agent that exits with success within 10 s of being ended is started again too — some agents clean up and report success, which otherwise looks like quitting — cost if wrong: someone who quits the agent by hand within 10 s of ending it sees it return once.
- membership is read from the pane's cgroup.procs instead of /proc/<pid>/cgroup, so list and actions agree on what is in a pane; groups a program makes below its workload are neither listed nor reachable — cost: such processes can't be ended here.
- an action that gets no place among the running requests is dropped without an answer, like a list — answering would need another thread per message — cost: the client reports no answer after its own timeout. (Changed after the review: it is answered now.)

## Task 6

- the question in `amber top` also takes `a` (with everything it started) — the plan only had `y`, which left whole trees out of reach in the terminal although the spec promises them — cost: one more key; everything except y and a still cancels.
- the number of processes is part of the `a` answer instead of a sentence — `y` ends one, `a` names how many more — cost: none.
- `amber top` shows the names people gave their panes, asked for next to the list — cost: one more small request every two seconds while it's open.

## Task 7

- the web server answers an action it can't pass on (closed pane, no connection, daemon without a task manager) with a reason — the plan let these map to nothing, and the person would wait ten seconds for "didn't answer" — cost: three more texts.
- an open request is forgotten after 15 s — the daemon leaves out answers when it is too busy, and four of those would lock a browser out until the connection drops — cost: none.
- the first list after an action is always read anew — the plan's "at most every 2 s" showed the state from before the click for up to four seconds — cost: one extra read per action; idle cost unchanged.

## Task 8

- resource rows also carry the memory limit and whether the pane is paused for memory (resourceManager.ts) — the task rows need both and had no way to get them — cost: two optional fields.
- a port is found with and without its colon — people type 5173 — cost: a few more matches for short numbers.
- sorting by name uses the title only, so a pane without measurements isn't moved to the end there — its name is known — cost: none.
- when a report has a pane but not its memory, the row shows no figure instead of an older one of another kind — the existing rule in resourceManager.ts — cost: a dash in a rare failure.

## Task 9

- two extra files, TaskMenu.tsx and MemoryReview.tsx — TaskManager.tsx would have mixed the menu, the old review and the list — cost: none.
- pane actions sit in the ⋯ menu, also with an older daemon, and "Kill" is called "Close" — the spec's words and its sketch — cost: one more click than before for Freeze and Kill.
- "Workspace, tab, slot" stays as a sort choice, and without a report memory is ranked within its kind of measurement — both existed — cost: one more entry in the list.
- grouping by tab is on by default only with an older daemon; Freeze/Unfreeze/Close tab sit in the group header — a flat list by CPU answers "what is busy" — cost: tab actions need one click on "Group by tab" first.
- the old memory review is collapsed and judges by the report's memory without cached files — cost: fewer agents suggested for freezing than before.
- Close and Memory limit questions open on top and the task manager stays open below — cost: none.
- a renamed pane is followed by slot and id suffix — cost: none.
- request numbers start at the current time instead of 1 — answers to a page before a reload could still arrive — cost: none.
- sizes below 1 GB are whole megabytes (410 MB, not 0.4 GB) — most processes are small — cost: `amber top` says MiB/GiB as the rest of the CLI does.
- "With everything it started" is a checkbox above the actions, so it is read before one is chosen — cost: the menu's first item is the checkbox.

## Task 10

- backLevels.ts (new) owns the history entries of all phone sheets, instead of the one flag in main.tsx — one level can't close question, sheet and window in turn — cost: every phone sheet now depends on it; each was checked live.
- Memory limit…, Close session and Edit title opened from a phone sheet keep its history entry — in the released app Back leaves Amber there — cost: a fix the plan didn't ask for.
- on the phone the window fills the screen, with state, count, CPU and memory below the title of each card — cost: none.
- Cancel in the question returns to the action sheet, like Back; Memory limit… and Close return to the list — cost: one more tap to leave.
- the entry on the Sessions screen reads "Tasks" (label "Task manager") — no room for more next to "Closed" — cost: none.
- getTasks is silent without a connection, an action gets a reason — polling would otherwise raise a notice every few seconds — cost: none.

## Task 11

- app/src/renderer/simplePage.test.ts runs the page's own functions against the app's, so wording, sizes and order can't drift apart — the plan only asked for text checks in Rust — cost: the app tests read a file of the Rust crate.
- the sheet is a native <dialog>; on a browser whose Back doesn't close dialogs, Back closes the sheet and the list together — cost: one tap more there.
- no "Still running" hint and no search on the simple page; Force end is in the same sheet — cost: the user has to look whether a process ended.
- below 480 px the session count gives its room to the search box (before: below 360 px) — the new button squeezed it to 66 px — cost: the count isn't shown on phones.

## Task 12

- the three pairs of the idle test ran side by side for 60 s, not one after the other — same conditions for both sides — cost: none.

## After the review

- "amber top" advising a restart of a daemon that is only slow was graded Important, not Minor — a restart costs every running session — cost: none. Fixed, amber_top_does_not_advise_a_restart_when_the_daemon_is_only_slow RED→GREEN.
- "a successful End reads as already ended" was fixed too — it made two new tests fail about 1 time in 12 — cost: none. a_process_that_ends_at_the_first_signal_was_reached RED→GREEN.
- the hint about fg comes from the daemon in the answer, not from each client — one wording instead of four — cost: the app shows it in the colour of an error.
- after a reload inside a sheet one Back leaves all leftover entries, the reviewer's version left one — fewer dead presses — cost: none.
- processes in control groups that a program creates below its pane aren't listed — rare (needs its own delegation), the pane's memory and CPU still include them — cost: such a process can only be ended with the pane.
- the simple page has no search and no "Still running" — it is the small fallback, /app has both — cost: the user looks at the list again.
- an agent that exits cleanly within 10 s after End is started again — that is what End on an agent promises — cost: someone who quits it by hand in those seconds gets it back once.
- macOS and Windows are only compiled — no such machine here — cost: errors there show up at the first use.
- rare interpreter options can hide a script's name — then the row shows the interpreter — cost: a less helpful name.

## Known small gaps, not fixed

- moving an agent pane to another tab empties its five-minute history.
- with too many open requests a list request is dropped silently, "Loading processes…" for up to 6 s.
- ending a wrapper above an agent also restarts the agent, the question says so only for the agent itself.
- End on a pane paused for low memory takes effect only when the pane goes on, the question doesn't say so (Force end works at once).
- names may contain direction marks and invisible characters.
- every failure to open a process handle reads "already ended", also when the daemon has no file descriptors left.
