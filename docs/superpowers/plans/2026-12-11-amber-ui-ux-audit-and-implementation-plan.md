# Amber UI/UX audit and implementation plan

**11 December 2026 · main `95ba75b` · Proposal for review**

## What to fix first

**Start with the moments when a developer could lose control of a live session.** In a phone-sized browser with a simulated connection, I could send a keystroke behind an open sheet and confirm an offline kill. On a private Amber server at laptop width, choosing Memory blanked the web workspace. All five shells kept running. The interface gave me no way to know that.

After an interruption, a developer should be able to open Amber, identify the right conversation, tell whether input will reach it, act once and return to the same place. Make this sequence work throughout a day with 40 sessions. Keep the familiar compact workspace, the focused terminal and the stable slot order.

| Order | Outcome | First change | Ship when |
| --- | --- | --- | --- |
| 1 | Trust the controls | Gate unsupported web actions, stop offline mutation replay, isolate dialog input | Zero blank roots, unintended writes or hidden keystrokes in the failure matrix |
| 2 | Reach the work | Fix landscape scrolling and rotation, keep Back usable through disconnects | All 40 targets reachable with touch and keyboard, no unexpected mode switches |
| 3 | Recognize the session | Search by branch or slot, inspect full identity, return to the same row | A developer can pick one of two same-title branches without opening both |
| 4 | Work from the phone | Expose paging, paste, text sizing and recovery in Focus | Ordinary tasks no longer require switching to scaled Desktop |
| 5 | Make the workspace scale | Compact desktop commands by available space, unify state wording and harden keyboard access | A 1024 px window and a busy 1440 px workspace both retain essential controls |

The **recommended first release** covers the first two outcomes, contrast and keyboard fixes on those surfaces, and explicit recovery when the browser cannot sign in. Start physical-device testing in the first batch. Test the larger navigation changes separately after stabilizing these paths.

## What I tested

I built the web and Electron clients from a detached copy of current main. I used a private state root, home, socket, local web server and disposable shell sessions for end-to-end checks. No production service, session, account or workspace was changed.

| Evidence | Scope | What it establishes |
| --- | --- | --- |
| **Live** | Installed Linux `amber-web-bin` as isolated server and daemon, fresh `/app` bundle, Chromium. Four shells, then five. Separate upstream interruption and restart | Real auth-required boot, live PTY output, create, grid borrowing and return, Memory failure, upstream health mismatch and recovery |
| **Desktop** | Built Electron under Xvfb on Linux, software rendering, 1100 × 692 window, four private shells across two tabs | Real toolbar, Tools, palette, Help, Memory, Closed panes, scrollback search, Recovery center, Sessions and new editor. No packaged or macOS run |
| **Browser** | Production React bundle and legacy assets, local HTTP with controlled API and WebSocket responses, Chromium 159. WebKit 26.5 and Firefox 153 smoke checks | Deterministic failures and wire observations with 0, 1, 3 and 40 synthetic sessions. Five workspaces, duplicate titles, long branches, Pi, exited, parked, fallback and retrying states. Browser traces show intent, not execution on a real agent |
| **Accessibility** | axe-core 4.14.1 on 26 Chromium states, keyboard sweeps, DOM names and focus, ratio calculations, touch, spacing and resize probes | Reproducible barriers. Results include repeated nodes and best-practice checks. Counts are not counts of unique defects |
| **Source** | Renderer, bridge, web server, legacy assets, prior mobile designs, `PRODUCT.md`, `DESIGN.md` and repository test and release instructions | Implementation constraints, capability differences and likely causes. Source-only risks below are distinguished from observed failures |

Tested touch widths included 320, 360, 390, 430, 568, 690, 740, 768, 820, 821 and 844 CSS px. I also checked narrow fine-pointer reflow at 320 × 256 and laptop/desktop widths from 1024 through 1536. The private phone run used DPR 2. Chromium supplied the main gesture tests. WebKit and Firefox exercised Pocket, sheet history, folder selection and Memory. Firefox used a touch-enabled viewport. These engines do not substitute for shipping iOS Safari or Android devices.

**Limits.** No physical keyboard or soft-keyboard hardware lab, installed PWA lifecycle, real network handoff, real screen-reader listening, macOS window management, live agent conversation, production browser-controller session, clipboard permission matrix, user interviews or field performance data. I simulated an obscured visual viewport and Pi bridge unavailability. I did not submit prompts, test provider credentials or operate a user's live sessions. Frequency, effort and success targets below are planning judgments.

### Preserve these behaviors

- In a live check, each of four shells began at **80 × 24**. The Sessions list left them unchanged. Focus borrowed **44 × 43** for the chosen shell and a test command returned the expected output. Back restored **80 × 24**. Mosaic left all four grids unchanged.
- The repository's Chromium banner and touch-scroll checks passed against the fresh build. Retain terminal node identity, geometry stability, normal scrollback, negotiated fullscreen wheel input, two-finger scrolling, paging without reopening the keyboard, and the December web release baseline documented in `AGENTS.md`.
- At 390 × 844, Pocket uses a 54 px Focus header and a 57 px key dock. In a simulated 508 px visual viewport, the dock ended at 508 and the cursor stayed above it. Preserve transform-only keyboard accommodation.
- Slot order survives activity changes. Workspace chips meet 44 px. The primary rows and bottom navigation are generous. Sheet Back followed by Focus Back returned to Sessions in the WebKit and Firefox smoke runs. The destructive confirmation explains process and scrollback loss.
- Electron's real Memory dialog works. The native palette and global search focus the search field. Existing terminal search, Closed panes outcomes, protection, clipboard routing, tab scrolling and daemon-sourced session metadata are assets to reuse.

## The highest-risk failures

Priority reflects impact on an active task and availability of a safe workaround. **P0** means block the next relevant release. **P1** means fix in the next core experience pass. **P2** means improve once the primary paths are reliable. Paths below use `R/` for `app/src/renderer/`, `W/` for `app/src/web/` and `L/` for `crates/amber/assets/`. Line references refer to `95ba75b`.

### F01 · P0 · A standard web command blanks the workspace

Open the wide web UI, choose Workspace tools, then Memory. `window.amber.getMemoryBudget` throws. Chromium, WebKit and Firefox all lost the React root. On the private server the document had zero visible text and five sessions remained. A phone user can get here through Desktop. The corresponding Electron dialog opened normally.

**Change.** Remove unsupported entry points from the browser, including nested menus, shortcuts and command providers. Add an error boundary around optional panels with a safe return action and isolate asynchronous command errors at their source. Keep pane layers outside the panel boundary. Never make recovery depend on a full reload. See `R/main.tsx:1560,2585` and `W/amber.ts:684,865`.

### F02 · P0 · An offline kill request is sent after reconnect

With just the control WebSocket dropped, New still accepted Create and the session sheet still accepted Close. In separate fixture runs, neither message went out at the time of the gesture. The next socket received `create` or `kill` on reconnect. No actual session was killed. `ControlLink` stores serialized commands, then flushes them on open before reconciling a fresh session list. A pending action can outlive its context.

**Change.** Require a usable connection and current target for mutations. Reject offline actions at dispatch and in the UI. Never queue a destructive request or replay text, paste, interrupt, resume or send. Reissue only explicitly classified, safe reads. If a sent action loses its response, show the outcome as unknown until state is reconciled. Avoid blind retries. See `W/amber.ts:289-359,794-805`.

### F03 · P0 · A modal can send keys to the terminal underneath

In Focus, open Actions, press Tab and then Enter. Tab reached the underlying Esc key. Enter sent byte `1b` to the terminal fixture, and dismissing the sheet via Escape sent another. On Sessions, Tab from Actions reached the next session behind the sheet. New initially left focus on its launcher. In the kill dialog, the first focused element was **Kill** and Tab past Cancel left the dialog. The Mosaic drawer stayed open on Escape.

**Change.** Put initial focus inside the top layer, make its siblings inert, contain focus in both directions, and stop shortcuts and terminal forwarding while it owns input. On dismissal, consume the gesture once and restore focus to a surviving trigger. On touch, avoid summoning the soft keyboard merely to restore orientation. On destructive dialogs focus Cancel. See `R/PocketSheets.tsx:9`, `Drawer.tsx:41`, `main.tsx:1542,2865-2899`, `SplitView.tsx:568` and `KeyBar.tsx`.

### F04 · P0 · The confirmation can outlive the session

Open Actions for a working agent. Push a fresh session list changing its title and state to memory-parked. The row changed but the sheet still offered Freeze and showed its former title. After opening the kill confirmation and removing the target through the fixture, the identity row vanished. Kill stayed enabled and focused. A separate three-session tab close left the dialog unchanged with no error and no outgoing kills. The web client cannot write the checkpoint required by that path. Users need that information before they confirm.

**Change.** Store the target name, resolve the current record every render and recheck it just before dispatch. A removed or moved session invalidates confirmation. Treat any bulk target change as a new review. Keep the checkpoint prerequisite intact. If unavailable, disable the operation with a direct explanation and offer an individual review path. See `R/main.tsx:327,1896,2771,2860-2899`. A slot or friendly title is never an authority for mutation.

### F05 · P0 · “Connected” can hide a lost terminal connection

Three distinct failures look similar to a user.

| What broke | Observed | What the interface should say and allow |
| --- | --- | --- |
| Browser to control socket | A red 30 px overlay crossed the 54 px Focus header. A tap at the center of Back was repeatedly intercepted | “Reconnecting to Amber. Session changes paused.” Keep Back and local viewing available |
| Browser to one pane | The title still said “Codex working” during a pane-only drop. Typed input and Enter sent zero bytes. Only a new open message followed reconnect | “Terminal reconnecting. Input paused.” Make that pane visibly read-only, announce recovery and keep navigation available |
| Server to daemon | In the real isolated restart the phone showed “Connected” together with “daemon unreachable.” Four rows survived. A fifth created on the restarted daemon then appeared and the error cleared | “Session service unavailable. Showing last known sessions.” Preserve rows, output and scroll position. Re-enable operations only after fresh evidence |

A control socket opening proves transport reachability. It cannot prove the state of the upstream daemon or one terminal. Keep the existing overlay geometry guarantee but replace the header's secondary line in place or use a compact status affordance with details. Make only explicit buttons intercept touches. Do not place a dismissible alert over Back, Actions, the cursor or the dock. See `W/amber.ts:310,390-460`, `R/theme.css:849-900`, `R/main.tsx:2331` and `crates/amber/src/web.rs:2100-2135`.

### F06 · P0 · Landscape hides most of the session list

At 740 × 360 with 40 sessions, the outer scrolling box had 184 px of height and 184 px of content. Its list child had 148 px of height, **3,479 px of content** and `overflow: hidden`. The alert occupied the left column. Two synthetic touch swipes left both scroll offsets at zero. The same failure occurred at 820 × 520. The portrait control at 390 × 844 scrolled 283 px. At 568 × 320 the grid also needed 602 px horizontally.

**Change.** Remove the old group-based grid from the scrolling container. Give it one vertical scroll owner. Let the stable list take its natural height, span available space and wrap long text. Put the alert in normal full-width flow with an always-reachable compact attention action. Verify the last row by real gestures, not programmatic scrolling. See `R/PocketCommandCenter.css:135,199,460`.

## Finding, opening and using a session

### F07 · P1 · Session identity disappears at the moment of choice

In a 40-session fixture, two “Verify checkout totals” sessions differed by the final words of their branches. Their title, kind, state, project abbreviation and visible branch prefix looked identical. Tiny, dim slots were the only visible difference. Both exposed the same “Open Verify checkout totals” name. Focus lost both branch and slot. Actions showed the same directory and title for both. A Pi row with a secondary Chat action had even less room. At 320 px even modest titles clipped.

**Change.** Give the slot a persistent, readable place in the list, Focus and confirmation. Promote the varying part of the branch for collisions. Let one title wrap if necessary. Show a full selectable name, branch, folder, workspace, tab and state in Details. Offer Edit title there using the existing acknowledged rename path. Include distinguishing data in accessible names or associated descriptions. Never depend on hover or an OSC title from a terminal that may not yet be attached. See `R/PocketCommandCenter.tsx:43-98,156,250` and `PocketCommandCenter.css:608-695`.

### F08 · P1 · Returning from a task loses the user's place

Opening slot 32 from a list scrolled to 2,477 px, then tapping Back, restored the list at **0 px** with focus on the document body. In-app Back cycles grew browser history. From Mosaic, the label “Back to Sessions” actually returned to Mosaic. Pocket has workspace chips but no direct Find field. A keyboard sweep recorded 96 stops plus the document body before repeating in the populated phone view. The desktop picker and legacy search both failed to match the distinguishing branch suffix.

**Change.** Add local Find with slot, title, full branch, folder, workspace, tab, kind and state. Filter in place without changing the daemon order. Remember query, workspace, list anchor and previous view locally. Restore by session name and row offset, falling back to the next visible row. Use one Back mechanism for the visible button, browser gesture and sheet stack. Make navigation reachable without tabbing through every row. See `R/main.tsx:1072-1196,2256`, `R/panePicker.ts`, `R/commandPalette.ts` and `L/app.js`.

### F09 · P1 · “Needs you” cannot be worked through as a queue

Three exceptions produced one button that always opened the first slot. It scrolled out of view and hidden workspaces could change the apparent total. The row for a parked agent read “Parked to protect …”. Other living agents are labeled “working” from kind and state alone, even when the system has no evidence of active work. A shell with output has a different meaning.

**Change.** Make the count open a short, stable, reason-labeled filter with every affected row. State its scope, retain the previous filter and offer “All workspaces” when useful. Show concise states such as “Retrying”, “In shell”, “Exited”, “Frozen”, “Parked” and “Output”. Use “Running” for liveness only. Put the full reason, consequence and relevant action in Details. Never infer that an agent is waiting for approval, finished or thinking from PTY output. See `R/commandCenter.ts:54-104,128,187`, `DesktopAttention.tsx` and `resourceManager.ts`.

### F10 · P1 · New session offers a broken path and weak feedback

The folder chip on wide web and Working directory in Pocket call the same throwing stub. I reproduced the Pocket error in three engines. New inherited the last active tab even after returning to All. The destination is visible but fixed. The successful live creation added a fifth shell at the end of the list and left me in Sessions. A distant result, delayed reply or rejected request is harder to distinguish. A cold empty account suggests choosing another workspace even when only All exists.

**Change.** Preselect an explicit destination and a valid host folder, let users choose Home or a known session folder, and allow a typed absolute host path if supported. Do not open a browser-local folder chooser for a remote machine. Use current server validation and distinguish submitted, confirmed, refused and unknown outcomes. Keep draft choices after refusal. Reveal the confirmed result, with Open and an accessible announcement. Do not synthesize a session or auto-retry. See `R/main.tsx:1763,2416,2800`, `PocketSheets.tsx:99` and `W/amber.ts:844`.

### F11 · P1 · Rotation trades touch controls for tiny desktop controls

Rotating the same focused 390 × 844 phone to 844 × 390 removed the Pocket header and dock, exposed the desktop toolbar and showed a keyboard shortcut to restore zoom. The fixture saw a 105 × 15 resize, then 44 × 43 on rotating back. A real orientation change can legitimately resize a focused pane. The loss of touch controls is the defect. Explicit Desktop mode at 390 px also squeezed an 1180 px page to scale 0.33. A 26 px control occupied roughly 9 screen CSS px at that scale. The enlarged return button worked.

**Change.** Preserve the user's chosen mode. In Auto, consider coarse input and the short side, keeping a phone in Pocket through rotation. Use compact controls on tablets with keyboards or trackpads without forcing the desktop view by width alone. Let a full desktop remain an explicit escape hatch. Make the return path visible at every size. Centralize `R/mobile.ts:11-65` and the sizing rules in `R/theme.css:1250,1455` so no layout renders Pocket with desktop hit areas.

### F12 · P1 · Some of the most important keys are out of sight

The 390 px key bar had a 683 px scroll width. Page Up started at x=574 and Page Down at x=627. A partial arrow was the main cue to scroll. At 320 px Enter ended at x=318. Sticky Ctrl then typing `d` in the Chromium test sent plain byte `64` (hex) and left Ctrl armed. The React modifier lives only inside the key bar. Legacy additionally handles character input. This is a hardware-key simulation, not a native IME result.

**Change.** Keep Esc, Tab, Shift-Tab, Ctrl, interrupt and Enter in the first reach area. Provide a clearly labeled expansion or alternate bank for arrows, paging, slash and paste. Preserve 44 px targets. A 320 px starting budget is six 44 px keys, five 4 px gaps and 16 px of side padding, leaving 20 px for the wider Shift-Tab key. Put More in the existing header actions when space runs out. Never obscure the prompt or resize the terminal to open a second bank. Specify Ctrl as a one-shot modifier for the next eligible character or supported key, visibly armed, cancelable and scoped to the pane. Keep paste, IME composition, dead keys and multi-character input intact. See `R/KeyBar.tsx`, `touchInput.ts:40-94`, `Pane.tsx` and `L/app.js:472`.

### F13 · P1 · Focus and Mosaic hide different tools

Focus Actions offered Open terminal while already in the terminal. It had Copy working directory but no obvious Paste, Find, Rename, Protect or terminal text sizing. Mosaic exposed a much longer second menu, including paste and protection. The sheet on a Pi graphical view said Open terminal but left the graphical view selected in the test. The dedicated Terminal toggle exists. While the bridge was unavailable, the screen showed both “Connecting” and “Bridge offline”.

**Change.** Share the action definitions and generate the relevant subset for the target and view. Put Find, Paste, text size, title, protection state, freeze or resume and full details within two interactions of Focus. Clearly distinguish copying a path from copying terminal text. Use existing bracketed-paste, upload error and stale-target handling. For Pi, explicitly activate the existing Terminal view from every “Open terminal” path. Show a single bridge state. Keep drafts bound to the original session. See `R/PocketSheets.tsx`, `main.tsx:2282,2771`, `SplitView.tsx:1063-1149`, `PiPane.tsx` and `terminalClipboard.ts`.

### F14 · P1 · Mosaic is a poor overview of small splits

Three horizontal panes at 390 px left the narrowest header with almost no identity. Move and More measured 26 × 44 each. A tap on terminal content stayed in Mosaic. A tap on the header opened Focus. Content taps may also give the terminal focus, so turning the entire live terminal into a zoom button could break input. The drawer and bottom bar offer separate creation actions.

**Change.** Make Mosaic a spatial orientation aid. Reserve a readable slot and one 44 px action first. Move low-frequency rearrangement to an explicit mode. Offer a labeled list of the current tab's panes when a tile cannot fit both, preserving the split tree. Clarify which target opens Focus, which interacts, and where new panes go. Provide menu alternatives to drag and resize. Preserve grid borrowing and the existing terminal attachment. See `R/SplitView.tsx:800-917`, `Drawer.tsx` and `theme.css`.

## Entry, desktop and ongoing work

### F15 · P1 · Access failure and genuine emptiness look too similar

Opening `/app` without an authenticated browser on the private server produced “Reconnecting”, “0 sessions” and “Connecting to Amber”, with New still present. In a 401 fixture the legacy client offered a QR-link instruction. `W/main.ts` ignores the auth response and maps failed bootstrap to home `/`. A working server with a failed bootstrap can therefore leave the wrong creation default. The app cannot reliably distinguish expired access, unreachable host, initial load, old snapshot and an authenticated empty list by socket state alone.

**Change.** Make authentication and bootstrap visible states. Confirm access using the bootstrap response, including when identity is supplied by the existing trusted deployment. Distinguish 401/403, 429, offline, service failure, first snapshot and a valid empty workspace. Offer a specific recovery action. Keep the existing link exchange and scrub behavior. Display no tokens, private URLs or terminal history in diagnostics. Do not enable creation using an error fallback folder. See `W/main.ts:14-61`, `W/install.ts` and `L/app.js:1002`.

### F16 · P1 · Desktop controls appear on web without the capability

| Entry point | Finding | Proposed browser treatment |
| --- | --- | --- |
| Tools → Memory | Blank root, F01 | Hide the budget editor. Keep the working resource manager |
| Toolbar folder and Pocket working directory | Throws, F10 | Use host paths and known folders |
| Pane → Editor | Triggered `editorDraftRead` error. Existing CSS covers the pane with an explanation | Do not create a new editor on web. Preserve existing editor leaves with a real, accessible desktop-only explanation, avoiding editor IO |
| Save and Load workspace | Load exposed the bridge exception. Both underlying file methods throw | Offer these in Electron. Describe desktop export/import where needed, without adding host file access |
| Enhance prompt | Browser bridge returns a desktop-required failure by design | Do not solicit a prompt the client cannot enhance |
| Sessions notification controls | A click left the checkbox unchanged. `updateProductivity` returns when persistence is absent | Show only where supported and persistable |
| Multi-target kill | Web has no checkpoint writer. Confirmation silently stays open | Preserve the guard and explain the prerequisite before confirming |
| Optional browser host, history, usage, router, Pi | Availability differs by client, deployment and session | Use actual readiness and existing feature flags. Keep supported controls available. Provide retry or an explanation for temporary outages |

The session-name lookup for Claude is also a web stub. A test with a forced `claude_id` field could trigger it, but `crates/amber/src/web.rs:1263` omits this field. Treat it as a defensive test only. Do not count it as a shipped crash. The existing `productivityAvailable` guard is a useful local precedent. See `W/amber.ts:742-939`, `W/desktop-only.css` and `R/main.tsx:999,1578,2424,2531,3011`.

### F17 · P1 · Desktop chrome does not budget for the workspace it manages

Five named workspaces at 1024 px compressed into overlapping text. The web toolbar required 1086 px. Palette began at x=1026 and Help at x=1060. They were outside the visible window at rest even though keyboard focus could reveal them. At 1440 px a multiword chip and Enhance still wrapped. In an actual 1100 × 692 Electron window the Tools popover ran from y=49 to y=709, clipping its final row. Inactive tabs are difficult to read. “Pane”, “Panes”, “Sessions” and “Recovery” have different meanings that become clear only after trying them.

**Change.** Establish a minimum usable budget for the workspace switcher. Collapse the least-used controls into one accessible overflow before labels collide. Keep create, pane discovery, attention or connection health and Tools reachable. Place browser actions together and label browser recovery separately from session recovery. Constrain popovers to the visible window with internal scrolling, sensible placement and focus reveal. Preserve tab wheel scrolling and automatic selection reveal. In both the palette and the picker, 17 presses of Arrow Down selected slot 18 below the visible results. The picker row began at y=1122 while the list ended at y=775, with scrollTop still zero. Scroll the active option into view without moving the rest of the app, and expose active selection to assistive technology. See `R/ProductivityDialogs.tsx:46-94`. See `R/main.tsx:2386-2654`, `theme.css:91-106,192-207,302` and `tabBarScroll.ts`.

### F18 · P1 · Recovery is divided among similar-looking locations

The desktop Recovery button opens browser recovery. The Tools menu also has Recovery center, Closed panes and Restore points. The kill dialog directs a user to Closed panes, but Pocket cannot take that path directly. Sessions, Resources, the pane picker and the attention list each have a valuable purpose. Sessions also combines statistics, filters, notification settings, selection and destructive operations. In Electron with four shells, about 300 vertical pixels preceded the first row of a 535 px dialog.

**Change.** Keep existing commands and shortcuts, add cross-links based on the user's intent, and separate notification preferences from everyday browsing. Put Closed panes within Pocket's reach and make the reopen destination explicit. Surface live alternatives before irreversible actions. Use the distinction below in UI text, inline help and search synonyms.

| User intent | Destination and wording | Consequence to explain |
| --- | --- | --- |
| Go back to work | Open pane or Find session | Reveals the existing session. The phone may temporarily resize its grid |
| Stop looking | Back, switch workspace or close the client | Leaves the session alone |
| Free resources | Freeze agent, Resume, or Protect from auto-parking | Manual freeze, pressure parking and preventing future automatic suspension differ. Freezing a shell blocks interaction without saving agent memory |
| Undo an accidental close | Closed panes → Reopen in selected tab | New process. Recorded conversation if still available, otherwise a fresh conversation or shell. Old scrollback stays closed |
| Explain an exit or fallback | Session recovery history | Inspect daemon events. Show age, machine, reason and next available action |
| Rebuild a workspace | Restore points or Load workspace in Electron | Show the scope and replacement risk. Restore structure and retained content where supported, never promise process memory |
| Recover a browser | Browser recovery | Restore the saved destination with clear limits on volatile page state |

Sources include `R/main.tsx:2448,2545-2587,2976`, `ClosedHistory.tsx:16-26`, `ResourceManager.tsx`, `ProductivityDialogs.tsx` and `RemoteAccess.tsx`.

### F19 · P1 · Essential facts use the weakest visual treatment

Slot numbers, project and kind text, counts and inactive navigation share low-contrast text. The data that distinguishes one terminal from another is harder to read than a large colored icon that repeats its kind. The parked badge adds a translucent background that further reduces contrast. The shared Help dialog also advertises global search in a web build where the productivity suite is absent. An advertised action needs a reachable equivalent, particularly where browsers reserve the desktop chord.

**Change.** Reserve decorative colors for decoration. Put unique information first, dim redundant information only within contrast limits, and pair state colors with concise text. Derive Help from capabilities and applicable commands. Use in-app buttons for shortcuts the browser may own. Preserve the existing terminal key semantics. See `R/theme.css:16-29,231-255`, `PocketCommandCenter.css:97,267,388,620` and `keys.ts`.

### F20 · P1 · Two web entry points teach different behavior

`amber web --print-url` targets `/`. The Tailscale URL helper and PWA manifest point to `/app`. The older UI has Find, local A−/A+ zoom, an explicit Paste key and more helpful unauthenticated guidance. It can also show a very small fit-to-width terminal, raw state strings, and a different set of session kinds. Pocket has richer session management, readable grid borrowing and Shift-Tab. A user switching links can think the product changed or a feature vanished.

**Change.** Keep both URLs and their terminal contracts. Identify the client and host in Help, document which opens where and describe the other view. Offer a same-origin switch only when the destination is installed and authenticated. Preserve clean URLs and release any borrowed grid. Align state wording, sign-in guidance, key hints and critical fixes. Do not silently redirect existing links, duplicate all features in both clients or retire either in this plan. See `crates/amber/src/main.rs:1884`, `tailscale.rs:76`, `W/public/manifest.webmanifest`, `L/index.html` and `L/app.js:364,472,701`.

### F21 · P2 · Background work and responsiveness need a measured budget

The 40-session Pocket fixture opened three terminal links on initial Sessions view, matching the active tab. This is more work than a purely metadata-based list. The web build emitted a 970.78 kB main JavaScript chunk (281.74 kB gzip estimate) and a separate 640.82 kB editor chunk. These are build sizes, not phone transfer times. Web currently selects the software rendering path. There is no evidence here that changing rendering technology would improve the experience.

**Change.** Record time to first usable list, first input-ready pane, warm switch, attached count, bytes replayed, memory and long frames for one, three, twelve and forty visible or retained sessions. Compare cold list versus first Focus. If attachment cost is material, trial deferring *first* attachment of never-viewed terminals only. Never unmount a connected terminal during a disconnect or on notification changes. Keep output out of React state. Verify activity and memory continue on the control socket. See `R/main.tsx:2655`, `W/install.ts:39-52`, `R/Pane.tsx` and `app/vite.config.web.ts`.

### F22 · P2 · Empty, exceptional and optional surfaces need a complete path back

The real app has strong building blocks such as the explicit empty-state create button, recovery history, upload alerts and a Pi terminal fallback. Gaps remain around first use, distinguishing filters from emptiness, loading without progress, destructive history actions and unavailable optional features. These are a mix of observed states and source-review opportunities.

- On first authenticated use show the machine, a short description of session persistence and Create session. With active filters show Clear filters. With a previous list in memory, label its age during interruption. Do not replace a known list with an empty success message.
- Offer specific, quiet help at the point of need for gestures, keyboard dismissal, shared PTY resizing, desktop-only actions and browser shortcuts. Keep it dismissible and reachable again. No mandatory tour.
- In history, distinguish Forget from End session. Explain what Forget removes and ask before an irreversible removal. Keep a stable destination if the current tab disappears during reopen.
- For remote access, retain on-demand link and QR disclosure. Separate service state, reachability and browser sign-in. Keep recovery instructions readable without a QR reader on the same phone. For usage, show provider, window and sample age on demand and keep stale data visibly stale.
- For editor, browser rail and Pi, check narrow split layouts, keyboard return, unavailable host, expired control, unsaved work, failure and retry states. Label whether input goes to a terminal, page, file or Pi. Keep current control and sharing permissions unchanged. These optional workflows need deeper scenario testing before visual refinements.

## Accessibility findings and specific remedies

**Verdict. The sampled web experience does not meet WCAG 2.1 AA.** The clearest barriers are modal input leakage, unreachable content, insufficient contrast, unlabeled controls and ambiguous structure. This is an engineering audit of specific states, not a certification or legal opinion. The acceptance baseline below also uses selected WCAG 2.2 criteria as forward-looking targets. [WCAG 2.1](https://www.w3.org/TR/WCAG21/) defines the criteria.

| Impact and criterion | Evidence and user barrier | Remediation and verification |
| --- | --- | --- |
| Blocker · 2.1.1 Keyboard, 2.4.3 Focus Order | F03. Focus can leave a modal and invoke a hidden key. Desktop Help left focus on its opener. Several native dialogs began on the body | Follow the [modal dialog pattern](https://www.w3.org/WAI/ARIA/apg/patterns/dialog-modal/). Verify Tab, reverse Tab, Escape, Back, stacked layers, restoration and zero terminal bytes |
| Blocker · 1.4.10 Reflow | F06, F17. Chrome is clipped at 320 × 256 fine-pointer reflow and touch users lose later rows in landscape | Keep navigation and actions usable at [320 CSS px](https://www.w3.org/WAI/WCAG22/Understanding/reflow.html). Limit any necessary two-dimensional panning to the terminal surface |
| Serious · 1.4.3 Contrast (Minimum) | F19. Pocket slots, counts, inactive navigation, metadata 3.14:1. Parked badge 2.71:1. Inactive desktop tab text 3.34:1. Legacy dimmed row metadata as low as 1.73:1 | [Use 4.5:1 for ordinary text](https://www.w3.org/WAI/WCAG21/Understanding/contrast-minimum.html). Test actual stacked backgrounds, hover, selection and dimmed states |
| Serious · 1.3.1 Info and Relationships, 4.1.2 Name, Role, Value | `.tabbar` contains a non-tab button and tabs own interactive close/freeze children. `.productivity-list` lacks a name. Picker options contain independent buttons. Sessions has two unnamed selects | Separate actions from tabs, label controls and associate panels. Use the [tabs pattern](https://www.w3.org/WAI/ARIA/apg/patterns/tabs/) and keep independent buttons out of [listbox options](https://www.w3.org/WAI/ARIA/apg/patterns/listbox/) |
| Serious · 2.5.3 Label in Name, 2.4.6 Headings and Labels | “Panes” has accessible name “pane picker”. “3 need you” becomes “3 sessions need attention”. Duplicate Pocket buttons have identical names | Include visible action words in the name, preserve the readable slot and title, attach details via description, and test speech activation. Review composite-row axe flags individually |
| Serious · 1.4.4 Resize Text, 1.4.12 Text Spacing | Both entry points restrict browser zoom. Doubling chrome text clipped branch and state details. Combined spacing and doubling pushed a nav label off the edge | Support [200% text](https://www.w3.org/WAI/WCAG21/Understanding/resize-text.html) with responsive app chrome. Test spacing alone, scale alone and their combination. Separate browser zoom from terminal gesture handling |
| Serious · 4.1.3 Status Messages | Generic connection state is misleading. Pocket machine state and the legacy banner lack equivalent live semantics. The React error banner already uses alert | Use [status messages](https://www.w3.org/WAI/WCAG21/Understanding/status-messages.html) for meaningful transitions and an alert for actions needing immediate attention. Announce a change once. No polling chatter or raw terminal stream in a live region |
| Serious risk · 2.1.2 No Keyboard Trap, 2.4.1 Bypass Blocks | Tab and reverse Tab remain terminal input. A clear way to leave the terminal for chrome was hard to discover. A browser or OS shortcut can conflict. The 40-row list takes many stops | Provide a documented command that moves focus between terminal and chrome, a skip-to-actions path, meaningful landmarks and keyboard alternatives to moving panes. Retain PTY Tab behavior |
| Serious risk · 1.1.1 Non-text Content, 1.4.1 Use of Color, 1.4.11 Non-text Contrast, 2.4.7 Focus Visible | Narrow Mosaic can leave a colored dot, tiny controls and little identity. Faint input borders are 1.64:1 on Carbon. The contrast of a focus outline depends on the surface beneath it | Keep a text identifier, add a selected mark, and supply 3:1 essential boundaries or focus cues where needed. Recheck forced colors and real low-vision use. Decorative dividers need no such emphasis |
| Minor but definite · 3.1.1 Language of Page | React web and Electron HTML omit language. Legacy declares English | Add `lang="en"` to `W/index.html` and `R/index.html`. Check accessible names and pronunciation with assistive technology |

### What passed and what still needs a person

- Keyboard focus showed a violet ring on tested chips, rows and standard controls. Native buttons and radios work in many places. The picker and palette focus their search input, but neither kept the 18th keyboard selection visible (F17). Fix active descendant, scrolling and selection together. Re-test pointer hover after keyboard navigation.
- The legacy list has a named search field. Pocket exposes workspace selection, current navigation and a polite loading status. The React error banner has an alert role. The sheet animation effectively disappeared with reduced motion. Preserve these wins.
- The scan reported nine categories across the 26 states. They were `color-contrast`, `html-has-lang`, `label-content-name-mismatch`, `meta-viewport`, `aria-required-children`, `nested-interactive`, `region`, `aria-input-field-name` and `select-name`. For example, the Pocket list returned 29 contrast nodes, and the picker reported 43 nested interactive nodes including three underlying tabs. An isolated state may include background elements because modals do not make them inert. The evidence archive retains each flagged selector and failure explanation.
- Tested keyboard sequences included list traversal, sheet entry, reverse Tab, confirmation, Escape, hardware character input, tab/menu activation and arrow navigation. The entry points had page titles. Touch orientations were available, with the layout failures above. No media playback, motion activation or personal-data autocomplete task was present in the primary flows. There is no basis to declare the remaining criteria passed from these checks.
- Check announcement timing, selection, hover disclosures, pointer cancellation for drag and split, focus visibility during overlays, validation descriptions, voice control and dictation with users. Test VoiceOver on macOS and iOS, TalkBack on Android and Orca on Linux. Use a slow shell, continuous output, a fullscreen TUI and two simultaneous panes. The sampled accessibility tree exposed “Terminal input” without a useful pane-specific name or a convenient way to review output.
- Prototype a discoverable switch for the installed xterm [screen-reader option](https://xtermjs.org/docs/api/terminal/interfaces/iterminaloptions/#screenreadermode) and a bounded read-only review of the **existing** terminal buffer. Use the accessibility-help and buffer-review interaction in [VS Code](https://code.visualstudio.com/docs/configure/accessibility/accessibility#_accessible-view) as a reference. Keep the PTY current, never create a second emulator, never speak every background update and avoid persisting review text. Validate semantics, speed and speech with real assistive technology before committing to a default.
- Amber's 44 × 44 CSS px touch goal is stricter than the [WCAG 2.2 AA target-size criterion](https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum.html), which uses 24 × 24 with exceptions. The 26 × 44 Mosaic buttons miss the product goal. A measured 28 × 20 banner close button also merits spacing review. Provide a [single-pointer alternative to dragging](https://www.w3.org/WAI/WCAG22/Understanding/dragging-movements.html) for rearrangement. Do not infer an AA failure from every sub-44 control.

## Proposed experience

### A clear path from link to action

| Surface | First thing the user should learn | Main actions and what stays out of the way |
| --- | --- | --- |
| Open and reconnect | Which machine, which link is down, whether input is accepted | Reconnect automatically when appropriate, Retry, sign-in guidance. No false zero and no stale action queue |
| Sessions | Which exact session, why it needs attention, where I left it | Local Find, workspace filter, scoped attention, open or inspect. Stable order and no new PTY attachments for search |
| Focus | Which target will receive the next key | Terminal first. Compact slot and title, connection or run state, Back, actions, accessible key bar. Pi switch only where available |
| Session actions | Current identity, location, risk and available operations | Relevant actions near the thumb. Destructive action last and separated. No redundant Open in an already open terminal |
| Mosaic | Which split corresponds to which job | Explicit focus target, current workspace/tab switcher, resize and arrange by intent. No extra writes just to inspect |
| Desktop | Which workspace, tab and pane own input | Workspace switcher, Create, Find, exceptions, connection, Tools. Additional operations reachable through labeled groups and the palette |

**Example task.** A developer comes back to 40 sessions to find the refund fix. They search `refunds`. Slot 2 and the distinguishing branch suffix are visible. They tap the row, verify `#2` in Focus, page through output without summoning the keyboard, and paste a path. The network drops. The header changes to “Input paused” and the key dock no longer sends. Back still works. On reconnect the same filtered row is visible, and the terminal never replays the paste. This is the proposed acceptance walkthrough.

**Pocket layout to test.** In Sessions, keep the machine and connection above the filters. Search for `checkout` and show both matches in stable order. Each row starts with the readable slot and title. The second line shows `…after-discounts` or `…after-refunds` in full. Project, kind and state follow. Reserve a separate 44 px Details action. In Focus, pin Back, `#2`, the title and Actions in the same header. Swap only the secondary line from `storefront · Running` to `Reconnecting · Input paused`. Keep the last terminal frame visible and disable the send keys in place. Back restores the original two filtered results. The illustrated version shows both proposed states.

### State and copy contract

| Condition | Suggested visible copy | Allowed behavior and completion signal |
| --- | --- | --- |
| Access unknown | “Connecting to Amber…” | Show a stable loading surface. After a delay show troubleshooting. No create until host defaults and access are valid |
| Access required | “Open a fresh link from Remote access on your computer.” | Offer Retry and instructions. Handle 429 separately with wait guidance. Do not present a token entry field |
| Control unavailable | “Reconnecting. Showing the last session list.” | Browse known metadata, local Find and Back. Pause mutations until a fresh list |
| Upstream unavailable | “Session service unavailable. Input paused.” | Keep terminals mounted and visible. Do not conflate a stale snapshot with a working daemon |
| One pane unavailable | “Reconnecting to #2. Input paused.” | Other ready panes remain usable. Restore this pane only after the current attachment is ready |
| Result uncertain | “Connection lost before confirmation. Check the session before trying again.” | Reconcile with the next authoritative event. Never offer an unqualified resend |
| Agent in fallback | “Agent stopped. Shell available.” | Open the shell. Offer supported agent recovery with a specific explanation of what will resume |
| Parked or frozen | “Parked for memory” or “Frozen by you” | Explain why, what remains alive and how to resume. Show protection separately |
| Destructive confirmation | “End #2, Verify checkout totals?” | Show machine, location, process and scrollback consequences. Cancel initially focused. End session only after explicit activation |
| Empty or filtered | “No sessions on this machine” or “No results for ‘refunds’” | Create on genuine empty, Clear filters on no results. No phantom session while waiting |

Use the shortest accurate line in compact chrome, with detail available on demand. Never animate terminal layout. Announce connection changes once per transition and suppress repeated identical notifications. Do not let a background success dismiss a pending failure for a different operation.

### Visual direction and decisions

Use Amber's existing design system, its near-black canvas, Carbon surfaces, violet focus, restrained outlines, system sans and terminal monospace. Keep the existing high density on wide screens and allow more space between touch controls. Use typography and grouping to establish priority. Reserve motion for changes of state. An operator should be able to locate the same command tomorrow. Use real terminal and product imagery only. No broad rebrand, extra theme, decorative effects or new component framework.

| Decision | Evidence and source | Proposed rule |
| --- | --- | --- |
| Make the branch, slot and active target legible | F07, `DESIGN.md` and the September 9 Pocket identity spec | Try 15 to 16 px titles, 12 to 13 px metadata and 44 px independent controls. Prefer the meaningful suffix to three adjacent ellipses. Let rows grow under text scaling. Baseline measured pitch was 87 px |
| Fix the semantic use of faint text | F19, rendered contrast and `R/theme.css` | Retain `#64646f` for nonessential decoration. Use existing `#9a9aa8` for readable secondary text. Ratios are 6.61:1 on `#141419` and 5.61:1 on `#23232c`. Test translucent overlays separately |
| Preserve violet for focus and action | `DESIGN.md` and existing rendered controls | Keep `#6553e6` for white-text primary buttons (5.34:1). Keep `#7c6cff` as a focus accent on Carbon (4.76:1). Use a contrasting gap or second edge where the fill is similar |
| Spend phone space on stable targets | F06, F11, F12 and prior gesture tests | Maintain a fixed-height base header and dock during transient updates. Use safe-area padding in both orientations. Support expanded chrome when the user explicitly changes text size. Validate keyboard coverage using [VisualViewport](https://developer.mozilla.org/en-US/docs/Web/API/VisualViewport) |
| Make states readable without motion or hue | F05, F09 and the existing reduced-motion handling | State word before color, text before icon-only shorthand. Use a short opacity or transform transition only for orientation or feedback. Remove it when motion is reduced |
| Keep the command vocabulary predictable | F13, F17, F18 and `PRODUCT.md` | Use “New pane” for creation and “Find pane” for navigation. Use “Show in layout” and “Focus” consistently. Name the object in “Close view”, “End session” and “Forget record”. Treat these as copy to validate before changing shortcuts or labels |

## Implementation backlog

The following batches are independently reviewable. Each one starts with a failing reproduction on the current baseline, adds the smallest coherent change, then passes its local gate before integration. Estimates are rough **engineering days for one experienced engineer**, including targeted automated tests. They are planning ranges, not delivery dates. Device recruitment, review queues, CI delays, deployment and any unapproved protocol work are separate. UX owns task definitions and observation, client engineering owns UI and transport behavior, daemon engineering reviews authority boundaries, and QA owns the release matrix. These are responsibilities, not an assumption about team size.

| Batch | Priority | Findings | Depends on | Estimate |
| --- | --- | --- | --- | --- |
| A · Reproduce and measure | First | All | Current main | 1 to 2 |
| B · Honest web capabilities | P0 | F01, F10, F16, F19 | A | 2 to 4 |
| C · Input and connection safety | P0 | F02, F05, F15 | A | 4 to 7 |
| D · Safe overlays and targets | P0 | F03, F04, F18 | A, B and C for action availability | 3 to 5 |
| E · Responsive rescue and legibility | P0 | F05, F06, F11, F14, F17, F19 | A, D for focus integration | 3 to 5 |
| F · Find and resume | P1 | F07, F08, F09 | D, E | 3 to 5 |
| G · Create and recover | P1 | F04, F10, F13, F15, F18 | B, C, D, F | 3 to 5 |
| H · Terminal operation on touch | P1 | F11, F12, F13, F14, F20 | C, D, E | 4 to 7 |
| I · Desktop and keyboard workflows | P1 | F08, F16, F17, F18, F19 | B, D, E, F | 3 to 5 |
| J · Assistive technology and entry points | P1 | F03, F15, F19, F20 | C, D, H, I | 3 to 6 |
| K · Performance and optional surfaces | P2 | F21, F22 | A, core journeys stable | 2 to 4 for measurement and bounded fixes |
| L · Integrated validation | Each release | All included work | Applicable batches | 2 to 4 per release |

**Sequence.** A through E total 13 to 23 engineering days before release validation. B can deliver an earlier patch for the blank-root failure. Do not wait for the full redesign to protect input. F through J add 16 to 28 days. K is a bounded investigation. Re-estimate any major change it suggests. Accessibility checks start in A and apply to every batch. J covers deeper assistive technology and cross-client validation.

### A · Capture the regression suite

1. Extend the pattern in `app/test/web-banner-layout.py` and `web-touch-scroll.py` with a reusable local server, deterministic socket events and test data. Include an unauthenticated cold start, 0/1/3/40 sessions, duplicate names, long suffixes, stale selection, multiple workspaces, unknown older fields, dead and parked agents and a Pi bridge outage. Keep one real private-daemon test to catch unexpected wire assumptions.
2. Record DOM identity, bounding boxes, active element, scroll offset, terminal link count, resize and outgoing message types. In synthetic transport tests only, inspect known fixture bytes. Do not persist real PTY content, prompt text, tokens or user names. Attach screenshots, accessibility tree and console errors to failures.
3. Add touch coverage around 820 px, fine-pointer reflow, the installed keyboard and pointer-change cases, plus named actions on recovery. Make the test wait for a rendered row or fresh snapshot instead of a fixed delay. Assert actual swipes rather than calling `scrollIntoView` as proof of reachability.

**Gate.** Each P0 scenario fails for the specified reason before its fix. Existing tests remain green. Capture old failures separately. Keep the real service out of these tests.

### B · Make availability explicit and contain failures

1. Inventory the public methods used in `R/main.tsx`, `R/SplitView.tsx`, `W/amber.ts` and `app/src/preload/index.ts`. Start with a small typed set of capabilities derived from the actual bridge, optional desktop APIs, runtime feature readiness and per-session eligibility. A throwing stub is a function, so a truthiness check alone is insufficient.
2. Apply one predicate at the visible entry and the command handler. Check create menu, split menu, remembered kind, shortcuts, palette, Help, context menus, notification controls and restored sidecar entries. Never widen the web control whitelist merely to make a button work. Prefer hiding inherently unavailable commands and explaining temporarily unavailable ones.
3. Keep the real Resources dialog on web. Remove the budget editor path there, preserve Electron budget editing, keep existing editor geometry without mounting editor effects and provide an accessible explanation. Guard asynchronous handlers and isolate panel render failures. Convert bridge exceptions into an action and remedy, without raw internal function names.

**Gate.** Crawl commands by host with all unsupported methods set to throw in tests. Zero invocations, blank roots or detached terminal nodes. Web cannot select a new Editor through any creation path. Electron still opens, edits and closes a scratch buffer and opens Memory. No new permissions or backend routes.

### C · Give every write a known destination

1. In `W/main.ts` and `install.ts`, check the auth exchange and bootstrap outcome, retain fragment cleanup, distinguish limited access from temporary failure and verify a nonempty home before using it. Do not turn implicit `/` into a fallback destination. Retry safe bootstrap reads with bounded delay and a visible manual option. Handle launch from a home-screen icon without assuming cookie sharing.
2. In `W/amber.ts`, separate control readiness, upstream health and pane readiness. Give each socket replacement a generation. Cancel obsolete timers, ignore old callbacks and never let a late open resurrect a closed pane. Require the current authoritative list before mutating. Block input while the current pane link is unavailable. Retain last rendered output and keep other independent panes usable when safe.
3. Replace generic deferred writes with explicit behavior by message class. Re-establish subscriptions and existing open/attach paths on the current connection. Recalculate resize from current geometry, never replay old resize sequences. Issue current read requests as needed. Reject offline mutations at the transport boundary and visibly explain the result. Cancel stale clipboard and Pi completions. An in-flight write without confirmation gets an unknown outcome.
4. Use known socket events and reported upstream errors immediately. Check that a reply actually belongs to the current connection. A cached list or WebSocket open alone cannot establish upstream freshness. Verify the existing backlog behavior on empty, live and replayed panes. Never wait forever for a first output byte on an idle shell.
5. **Decision if evidence is insufficient.** If existing messages cannot distinguish a cached list from a fresh daemon snapshot or acknowledge an empty attachment, propose a separate backward-compatible web status or attach-ready event in `crates/amber/src/web.rs`. It must report observed server state, carry no new authority and have old-client and old-server tests. Until reviewed, expose uncertainty honestly and fail closed on a known outage. Do not implement a new daemon command, detect liveness from terminal text or parse English error strings as a permanent protocol.
6. In `R/main.tsx`, `PressureBanners.tsx` and `theme.css` reserve the existing status line for the highest-priority condition. Put remaining details behind an accessible count. Keep local navigation enabled. Only visible actions take pointer events. Keep the existing latch for pressure and telemetry routing.

**Gate.** Drop each link independently and in combination during typing, paste, create, freeze, end, tab change and Pi send. Verify no duplicate or delayed write, remount, geometry shift, stale callback, lost local draft or false “ready”. Test a healthy quiet pane, upstream restart, access refusal, slow bootstrap, 429, cold and warm network recovery, and an older server. Block release of any claimed guaranteed-ready state that lacks a reliable signal.

### D · Keep dialogs in control

1. Introduce one small focus and dismissal helper for the affected dialogs. Start with Pocket sheets, drawer and kill dialog. Reuse it for Help, picker, Sessions, resources and history after verifying pointer and keyboard behavior. Keep interactive popovers distinct from modal dialogs. Restore the prior focusable element on close unless the target vanished, in which case focus a logical nearby row or heading.
2. Guard chrome shortcuts, terminal event forwarding and keyboard dock dispatch against the active overlay. Handle Escape and browser Back in only the top layer. With native browser views, verify that the native surface cannot visually cover the modal or retain keyboard ownership. No terminal disposal for focus management.
3. Replace captured Pocket items with a name and a lookup in the latest complete model. Resolve current title, kind, folder, protection, park and exit states. If a record disappears or changes identity, invalidate pending confirmation and announce why. Recompute bulk eligibility and count. Preserve checkpoint and dirty-editor safeguards.
4. Confirm the named action against a human-readable target and scope, with Cancel first in focus order. Disable repeat activation while awaiting the authoritative transition. If undeliverable, keep useful context and clearly offer dismissal.

**Gate.** All modal paths support forward and reverse traversal, Escape, system Back, outside dismissal where appropriate, and trigger restoration. Verify zero underlying input, including Enter immediately after opening, double taps, nested sheets, deleted targets and remote title changes.

### E · Restore reach and legibility

1. Fix `PocketCommandCenter.css` by removing the obsolete two-column parent grid for the flattened list. Ensure the first and last item are both touch-reachable, including an active alert and the landscape safe area. Do not change the hidden stage's nonzero geometry. Consolidate only the declarations governing the affected rows.
2. Adjust `mobile.ts` and selectors keyed off `.app.mobile` together. Test the short-side approach with tablet split view, rotation, touch laptop, external pointer and explicit Desktop selection. The keyboard appearing must never be interpreted as a device rotation. Preserve manual mode and the current pane. Avoid a hysteresis trick that can strand a user in an unusable view.
3. Constrain popovers to the visual viewport. Prioritize controls under width pressure, provide a single overflow route and fix hidden action hit areas. Update text tokens where contrast fails, add document language and fix missing control labels. Do not raise every decorative divider to the same visual weight as focus.

**Gate.** The last of 40 entries can be opened at 568 × 320, 740 × 360 and 820 × 520 via repeated swipes. Rotating into 844 × 390 retains touch controls and the same target. The first release has no known inaccessible required actions, clipped confirmations or occluded Back targets in its matrix.

### F · Make a long list navigable

1. Extend the existing metadata projection in `commandCenter.ts` and `panePicker.ts`. Build a local search index over supplied fields only. Match a slot exactly, support partial text tokens and full branch suffixes, include friendly workspace and tab names and fall back gracefully on missing metadata. Highlight matches without replacing the accessible text. Do not attach an additional pane or read scrollback to populate a search result.
2. In `PocketCommandCenter.tsx`, keep workspace filters in stable positions. Add an obvious Find affordance near the current count, expanding into the header on demand. Avoid autofocus on arrival. Keep attention reachable, link its count to all exceptions and make scope explicit. Resolve duplicate titles by project and distinguishing branch suffix, then show slot and location. Include one compact state label. Avoid repeating a basename twice.
3. In `main.tsx` remember the prior local view, anchor and query. Preserve the location when output changes, a status strip appears or a session is removed above the viewport. Explicit Back and browser Back must each consume one owned history entry. Never push a new view on a mere status update.

**Gate.** Slot 32 opens and returns within one row of its original position with filters intact. A search for `after-refunds` finds the matching session on Pocket and in the picker. Switching state does not reorder normal results or steal focus. Every attention item can be selected without resolving the first. No extra open, focus, resize or attach messages for inspection alone.

### G · Make creation and recovery verifiable

1. Extend the existing Pocket sheet with host-folder choices and an explicit workspace/tab destination. Validate host path syntax, avoid silently expanding environment variables and let the server validate the directory. Do not expose arbitrary filesystem browsing. Preserve Enter behavior in normal form controls.
2. Track a pending create by the generated full session name and requested destination. Reconcile against session events. The current web `created` handling for title-bearing requests cannot be assumed for every untitled create. A matching list entry confirms existence. Do not attribute a generic server error to another request. On timeout show “Still checking” or an unknown result with a route to search.
3. Expose Closed panes and title editing from Pocket with existing APIs. Show the outcome and destination of reopen. Make Protect available with a precise explanation of automatic parking. Keep Kill separate from navigating away and from Forget. Offer a return to the original entry if the desired operation is unavailable on web.

**Gate.** New and empty states work with no existing workspaces, one active tab, an inactive filtered tab, remote removal or a delayed create. A double tap sends one request. A failed request never appears as a live pane. Reopen handles exact-id, no-id, shell, unsupported editor and absent history cases without promising lost scrollback.

### H · Make the terminal usable with a thumb

1. Reuse `KeyBar.tsx`, `touchInput.ts`, `terminalKeys.ts`, `keyboardViewport.ts` and the existing terminal handlers. Prove Ctrl behavior for on-screen special keys, typed letters, hardware Ctrl, paste, composition and pane switches. Clear armed state predictably on dismissal, navigation or disconnect. Preserve application cursor mode, modifier sequences, paging and interruption.
2. Use a discoverable alternate key bank or header action sheet. Keep the primary bank fixed in height. Make paging and paste visible in one step and test with a closed keyboard. When scrolling away from the bottom, show a modest Return to latest affordance only where the existing terminal buffer can reliably report position. Never auto-scroll someone out of a review.
3. Reuse search and clipboard APIs from `SplitView.tsx`. Provide a way to find text, select or copy a bounded excerpt and paste into the **same** verified target. Handle permission denial, missing selection, remote image upload, stale completion and retry. A tap to open or dismiss the keyboard never submits text.
4. Make Open terminal in Pi explicitly select terminal mode. Preserve one supervised process and its semantic sideband. With the extension unavailable, keep the direct Terminal button reachable. Verify drafts and attachment outcomes across tab switches. No generic chat, process duplication or TUI scraping.
5. Simplify Mosaic headers and offer explicit Move to, split choices and keyboard-accessible resize presets. Keep the current tab's view separate from the all-session list. Validate reflow at 1, 2, 3, 4 and 8 panes. Defer new gestures until discoverable controls work.

**Gate.** Test on physical iOS and Android with the keyboard open, closed, floating or replaced by hardware. The exact emitted bytes must match each key. Zero unrequested Enter events, input in the wrong pane, scrollback resets, keyboard-induced resizes or grid writes from Mosaic. Existing touch regressions stay green.

### I · Simplify the busy desktop

1. Prioritize a workspace switcher, create, find, attention/health and Tools. Fold the rest by measured available width with a stable fallback. Reuse the existing popovers and focus logic. Keep direct expert access in the command palette. Distinguish “Browser recovery” from terminal recovery in visible language and search terms.
2. Give the tab strip one active tab stop, arrow and Home/End navigation with explicit activation where switching is costly. Keep freeze and close accessible as sibling actions. Make Add tab a separate control. In palette and picker, label results, keep the active option in view, and separate Rename from a selectable listbox option. Do not switch selection because the mouse happened to be parked over the list.
3. Reduce Sessions to find, filter, inspect and act. Move secondary summaries and desktop-only notification preferences behind an explicit disclosure. Keep sticky selection count and consequences when filtered. Reuse the same labels for parked, suspended, fallback, exited, live and unavailable states across desktop and Pocket. Suppress misleading aggregate “0 MB” when no measurement exists.
4. Check small-window split handles and keyboard alternatives. Verify shortcuts on the real browser and native clients separately, including shortcuts reserved for browser tabs and developer tools. Do not remap common terminal editing keys without observed need and approval.

**Gate.** Five named workspaces, twelve tabs, 40 panes, long paths and active alerts at 1024, 1100, 1280 and 1440 px. No overlapping names, lost Tools or clipped command rows. Reach and execute the 18th result by keyboard with visible selection. Existing tab selection, activity, wheel scrolling, clipboard and focus tests pass.

### J · Complete accessibility and cross-client behavior

1. Add assistive navigation, focus transfer, pane-specific terminal labels and help. Trial the existing screen-reader mode and buffer review. Check fast output, replay, silence, changing tabs, VoiceOver rotor, dictation, TalkBack, Orca and external keyboards. Keep focus in the user's current task and throttle noncritical announcements.
2. Reconcile the deliberate December two-finger behavior with magnification. Preserve the existing terminal-surface pinch suppression and scroll contract. Prototype browser zoom for lists, sheets and ordinary chrome, including CSS and Safari gesture handling. Offer explicit, readable terminal size controls on Pocket. Avoid writing a device-only preference to the shared desktop layout. Validate the active grid and restore it on exit. A change to page-wide gesture policy needs explicit product review and new coverage without weakening current assertions.
3. Document the two URL paths in `README.md`, desktop Remote access and local help. Align the auth failure recovery, main gesture instructions, session identity, key names and operational labels in `L/app.js`, `L/index.html` and `L/style.css`. Keep legacy's no-resize guarantee. Recheck PWA launch and foreground restoration, deep links and Back. Never cache private terminal output to simulate an offline session.

**Gate.** No unresolved confirmed WCAG A/AA failures on covered chrome. Triage every remaining automated flag and incomplete rule manually. Both clients meet keyboard, text scaling, accessible selection and gesture acceptance. Document device and assistive technology combinations that were actually exercised.

### K · Measure before deeper changes

1. Capture cold and warm timings under consistent network and CPU conditions. Compare one and forty sessions with short and capped replay, fast output, frequent activity, network loss and memory pressure. Measure per-visit transport count and time to useful output. Record native, browser and touch results separately.
2. Only pursue lazy loading, first-attach deferral or targeted memoization where profiling shows a user-visible improvement. The existing Vite build warns about duplicate targets and large chunks. Resolve the intended target against supported engines before changing configuration. Do not mix an emulator switch or dependency migration into a UX fix.
3. Review editor save conflicts, dirty-close recovery, tab browser loading and focus handoff, Pi attachment failures, quota freshness, pressure actions, diagnostic messages and optional host absence. Add a bounded follow-up per confirmed issue. The browser's sharing permissions and daemon supervision are outside this UI plan.

**Gate.** No terminal output routed into React state. A long-running foreground pane stays responsive amid background activity. Report thresholds, device, samples and before/after timings. Do not claim performance gains from bundle size alone.

### L · Validate each release candidate

Use a fresh persistent worktree from then-current main, preserve concurrent edits, confirm the implementation workflow once before substantial coding, and keep each batch reviewable. Treat the following as acceptance gates for future work. This audit did not run a release.

| Area | Test inputs | Required outcome |
| --- | --- | --- |
| Viewports | 320 × 568, 360 × 740, 390 × 844, 430 × 932, 568 × 320, 740 × 360, 820 × 520, 821 px, rotated 844 × 390, tablet split, 1024 × 768, 1100 × 692, 1280 and 1440 px, high DPI, 320 × 256 fine pointer | All required controls and the final list row reachable. No document-level overflow, occlusion or unexpected touch-mode loss |
| Devices | Physical compact and large iPhone Safari, home-screen launch, Android Chrome and installed mode, tablet with pointer and keyboard, Linux Chromium/Firefox and Electron, macOS Safari and Electron | Same session and scroll position after rotation, keyboard, background and return. Record actual OS/browser versions, safe areas, system zoom and device input |
| Terminal fidelity | Shell, normal scrollback, fullscreen Claude and Codex with mouse tracking on/off, Pi terminal/graphical, mixed Unicode, combining text, paste, IME, long output | Correct bytes, no hijacked keys, page controls preserve closed keyboard, terminal survives replay and interruptions. No new session for a view switch |
| Multiple clients | Two views of one session, phone borrows desktop grid, resize at the desk, follow-up detach, app restart, stale layout version, simultaneous rename, removed target | No unexpected changes to another session, resolve layout conflicts with existing compare-and-swap semantics, release grids on Back, page hide and socket loss |
| Failure modes | Missing auth, access expiry, service outage, suspended tab, pane-only drop, dropped control socket, daemon-only drop, slow response, concurrent create, rejected upload, unavailable Pi bridge | Correct scope and message. Navigate, retry only when safe, zero deferred mutations or automatic input replay. Stale controls disabled |
| Safety and recovery | Cancel, double activation, bulk selection after filtering, freeze and unfreeze, protect and unprotect, unsaved editor, confirmed close and reopen in disposable fixtures only | Current named target, clear consequence, one requested transition, explicit non-resumable outcome, no checkpoint bypass |
| Accessibility | Keyboard-only, switch/voice navigation, text-only resize, 400% equivalent reflow, forced colors, reduced motion, three screen readers, no-hover operation | Visible focus, logical labels and landmarks, modal isolation, local status updates announced once, legible text and touch targets |
| Capacity | Zero, one, 40 and 100 records, duplicate titles, missing branch, very long strings, 12 tabs, hot output, telemetry and repeated disconnects | Stable selection and location, bounded work, no additional attachment from searching, usable UI during recovery |

**Engineering checks.** Run focused Vitest suites for the affected models, mounted panes, keyboard, history, overlays, web transport and renderer regressions in each batch. Use dedicated fixtures for unexpected state transitions. Run the entire applicable suite on the integrated tree. From the repository root, the core checks include the following.

```sh
cargo test -p amber --lib web::tests::
cargo test -p amber --test web
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
(
  cd app
  npm run typecheck
  npm test
  npm run build
  npm run build:web
)
python3 app/test/web-banner-layout.py
python3 app/test/web-touch-scroll.py
bash scripts/relaunch-app-linux.test.sh
```

Run the **Web terminal continuity** CI job, the new accessibility and interruption cases, the applicable native desktop and browser-host checks and a packaged smoke on supported platforms. Make CI fail on missing assertions or blank screens. Do not weaken existing tests or substitute a mocked socket for private-daemon integration.

### Test the experience with developers

Use five to eight participants per formative round, mixing frequent keyboard users, phone-first reviewers, developers juggling several projects and people using assistive technology. Run a baseline and the same tasks on a candidate, alternating task order. Use realistic but disposable data. Give users the goal without naming the control. Record first action, wrong turns, completion, time and a short confidence rating. Ask what they expect Amber to do before each risky action. Small samples reveal failure modes and do not establish population-wide success rates.

| Task | Proposed acceptance target |
| --- | --- |
| Find the refund fix among 40 sessions, including two with the same title | At least 9 of 10 benchmark trials correct on first open, median under 10 seconds. No need to open the other session to identify it |
| Inspect the third exception and return to where you were | All exceptions reachable. Query and workspace retained. Return within one row, no unwanted keyboard |
| Page through an agent reply and paste a path | Discover paging and paste unaided. No accidental submit, interruption or extra resize. Measure keyboard-open and closed cases separately |
| Identify which machine and pane will receive input during an outage | Every participant can distinguish paused from usable. No delayed writes on reconnect. No retries without an explicit gesture |
| Create a shell in a particular project and tab | Correct verified folder and destination on the first successful create, one record, visible confirmation. No duplicate when delayed |
| Close a view, then explain ending and reopening an agent | Every participant predicts the process and scrollback consequence before activation. No accidental end actions |
| Recover without the pointer | Complete navigation, search, action, cancel and return with visible focus and no key leakage |

For performance, collect a baseline before setting final budgets. Candidate targets are local feedback under 100 ms at the 95th percentile, search and warm list return under 200 ms at the 95th percentile for 40 sessions, no more than a 10% regression in cold list or first useful terminal time under identical conditions, and zero additional PTY resizes from banners or keyboard-only changes. Use repeatable scripted runs with at least 30 samples per reported profile. Separate network delay from local acknowledgment. Store measurements in the test harness, with no new remote analytics or user-content logging.

### Rollout, rollback and decisions

1. **Stabilize first.** Deliver B independently if ready, then C, D and E behind their regression gates. Require the offline-mutation, modal-byte, stale-target, Memory, landscape and return-navigation tests on every web change. Keep emergency fixes small.
2. **Release discovery and creation next.** Observe the duplicate-branch, 40-session and recovery tasks before changing main navigation. Preserve current route names, layout files, shortcuts and slot order. Avoid switching default entry points.
3. **Stage touch and desktop refinements.** Run real-device and assistive technology checks before declaring parity. Review any gesture-policy change, new persistence or wire contract separately. Keep the Pi-specific exception intact. No external terminal multiplexer, second emulator, floating panes, generic AI chat or expanded service permissions.
4. **Require explicit release authorization.** Before deployment keep matched frontend/backend artifacts, hashes and a rollback copy. For an authorized web release, run `scripts/verify-web-release.sh <built-amber> <built-web-directory> <server-origin>` against the intended deployment, verify the embedded legacy assets, confirm session continuity and record the commit and result. Restart only the web service if its executable changed. Never restart the production session daemon for a frontend rollout.
5. **Stop or roll back** if the app blanks, a stale action is sent, output is lost, a target changes underneath a pending confirmation, or a keyboard or banner changes the PTY grid. Roll back the affected release with authorization, preserving the session store. Revert optional UI changes independently of safeguards. Retain a reproducible failure fixture and update the project checklist at implementation and release milestones.

**Recommended decisions now.** Keep `/app` as the primary design target and maintain `/` for the existing fixed-grid workflow. Retain Sessions as the initial Pocket view and the full desktop as an explicit option. Treat a search result as a view of daemon truth, never a new session. Spend the first implementation pass on reliable operation, then validate the interaction changes with real users before enlarging scope.

**Evidence from this audit.** The web and desktop production builds and the two existing Chromium end-to-end scripts passed. The web build reported an existing duplicate `target` key and chunk-size warnings. I did not run the full Rust, Clippy, typecheck, Vitest, packaging or release verification suite for this documentation-only review. No implementation, release, commit or deployment was performed.
