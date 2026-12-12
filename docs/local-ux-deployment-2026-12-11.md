# Local Amber rollout plan · Linux · December 11, 2026

**Web deployed on December 11 at 22:29 EST.** The deployed source matches `90aec27`. Both web clients reloaded with all 43 sessions. Only the web service restarted. The [verification report](ux-implementation-2026-12-11.md) covers the checks before deployment. The following plan records the original steps and storage conditions.

## Deployment decision

Ship the web client and its matching web executable together. This delivers the browser and Pocket fixes, including the embedded fixed-grid client. Treat the desktop AppImage as a second, independently reversible step for the earlier shared renderer changes. Both steps leave the running session daemon, its installed binary, the router and session storage in place.

| Component | Observed local installation | Proposed action |
| --- | --- | --- |
| React `/app` | `~/.local/state/amber-ide/web/` | Install the candidate’s hashed assets before publishing its index. |
| Web host and embedded `/` | `~/.local/bin/amber-web-bin`, `amber-web.service`, port 7717, service override `10-web-binary.conf` | Replace the dedicated executable and restart this service once. A browser reload alone cannot add the upstream signal. |
| Session daemon | `~/.local/bin/amber`, `amber.service` | Preserve its executable, PID, socket and sessions. No daemon protocol change. |
| Electron | `~/Applications/amber-ide.AppImage` | Replace separately after a packaged smoke and a safe window for an app relaunch. |
| Router and network | Existing user services and Tailnet route | Leave unchanged. No extra listener, DNS or proxy configuration. |

**Storage is a preflight issue.** During the checks, free space on `/home` fluctuated between roughly 80 and 340 MiB. The installed AppImage is about 132 MiB. A normal copy for rollback and a new staged image together can exceed available space, even before packaging, logs, snapshots or concurrent work. The installed web directory is about 3.3 MiB and the web executable is about 4.5 MiB. Recheck `df -h` and `df -i` on the destination, build and backup filesystems immediately before each stage. Measure the actual candidate, previous artifacts, packaging workspace and required free room for live sessions. Use a persistent volume with sufficient space or obtain permission to reclaim space. Do not delete user files, previous releases or session data. The web rollout can proceed independently if its own preflight passes.

## 1. Prepare the candidate

1. Record the base revision, current main, branch and full patch hash. The changes are uncommitted. Reconcile any concurrent main changes in an isolated persistent worktree before release. Use the approved release revision and record it. Include all new source, test and documentation files in the candidate. Keep unrelated checkout files out of the release.
2. Use an isolated build directory with the lockfile dependencies. The audit worktree shares an ignored dependency symlink with the main checkout. Never run a dependency-cleaning install through that link. Check the musl Rust target and C toolchain. Both were available in the local inspection.
3. Run the Web terminal continuity job from `.github/workflows/ci.yml` and the app and Rust checks in the [verification receipt](ux-implementation-2026-12-11.md). Include the raw input, gesture, browser workflow, private-daemon restart and Linux Electron checks. Run the Linux relaunch test only in an isolated PID namespace. Check type errors, lint deltas and bundle warnings. Retest any reconciled source.
4. For web only, build from the candidate root with `bash scripts/dist.sh` and `(cd app && npm run build:web)`. The release files are `dist/amber-linux-x86_64` and `app/out/web/` with the default output settings. For a combined build, `(cd app && npm run dist)` invokes the static build, stages bundled binaries, builds both clients and packages the AppImage in `app/release/`. Record the actual output paths and SHA-256 manifest of the final build. Do not rebuild between verification and activation.
5. Rehearse against a disposable home, state root, socket, daemon and loopback port. Check sign-in, empty and populated lists, cached-first joins, interruption and recovery of an unchanged list. Confirm `upstreamFresh` is false until a complete snapshot and that input attempted during the outage never arrives. Test both URLs with pinch outside the terminal, two-finger scrolling inside, paging, rotation, search, Back and grid handback. Validate a physical phone and an installed web app before mobile sign-off. Use synthetic data for all write and destructive tests.

## 2. Prepare rollback before changing anything

- Obtain explicit release approval for the chosen stage and rollback actions. Record the start time, service PIDs, actual executable paths and hashes, service override, port, web root, active desktop installation and session identities. Compare the live web process executable to the on-disk binary and preserve both if different. Keep session metadata private and compare identifiers in memory where possible. Never log sign-in links, cookies, terminal output or private paths from sessions.
- Use a fresh private, persistent backup directory such as `~/recovery/amber-ide/ux-<timestamp>/`. Preserve the previous web directory, web executable, permissions, manifest and any desktop image being replaced. Validate copies before switching. Keep rollback artifacts outside temporary storage. Record the expected service state and which files will change.
- Confirm again that both services are healthy and the host has space for staging, rollback and ongoing daemon writes. Stop if service paths have changed, verification fails, unrecorded concurrent deployment is detected or storage is insufficient.

## 3. Activate web first

1. Stage the new build in the destination filesystem. Keep existing content-hashed assets available to already-open tabs. Verify staged file hashes. Do not overwrite a running executable in place.
2. Copy the new content-hashed assets first. Atomically rename a staged executable into `~/.local/bin/amber-web-bin` and restart only `amber-web.service` with `systemctl --user restart amber-web.service`. Expect a brief web disconnect. Existing clients understand the unchanged session list shape and ignore extra fields. Confirm the new PID and backend before atomically replacing `web/index.html`. Keep the previous index ready to restore.
3. Run the following from the exact built candidate. Set `TAILNET_ORIGIN` to the existing HTTPS origin without a login fragment. Use the actual binary and bundle paths if the build uses custom output directories.

```sh
bash scripts/verify-web-release.sh dist/amber-linux-x86_64 app/out/web http://127.0.0.1:7717
bash scripts/verify-web-release.sh dist/amber-linux-x86_64 app/out/web "$TAILNET_ORIGIN"
```

4. The verifier compares the running executable and files in the React bundle. Separately fetch `/`, `/app.js` and `/style.css` on both origins and compare their bytes with `crates/amber/assets/index.html`, `app.js` and `style.css` from the release tree. Check that the service PID remains stable through verification.
5. Confirm the original daemon PID and executable hash, router continuity and session inventory. Compare the authenticated session list with the daemon, accounting for genuine concurrent user actions. Verify a fresh list in a reloaded browser and continued output in an already-open client. A phone Focus can temporarily borrow a grid, so use a designated disposable session for input checks. Never intentionally interrupt the production daemon to test reconnect.
6. Observe through multiple geometry polls and at least one reconnect cycle if one occurs. Record hashes, service status, results, any discrepancies and the recovery location. Keep old assets and backups until the rollback window closes.

## 4. Activate desktop separately

After web acceptance and a second storage check, launch the packaged candidate in a private environment and confirm that terminal input, tabs, the picker, native Memory, browser panels and dirty-editor handling work. Verify the packaged renderer and bundled executables against the approved release. Ensure there is no unsaved editor or unfinished dialog before relaunching the real app. Stage a sibling executable, validate permissions and atomically replace `~/Applications/amber-ide.AppImage`. With relaunch approval, use `bash scripts/relaunch-app-linux.sh "$HOME/Applications/amber-ide.AppImage"` in the graphical user session. This helper can repair stale desktop input-method state. Avoid an install or daemon-repair action. Verify the running application picked up the intended image, restored the same workspace and left the daemon and router untouched.

## 5. Stop conditions and recovery

- Stop on a blank workspace, persistent reconnect loop, cached rows enabling input, replayed writes, wrong-pane typing, changed daemon PID, missing sessions, unintended grid changes, broken terminal gestures or a failed artifact comparison. Preserve the observations and skip subsequent stages.
- With rollback approval, restore the previous web assets and index from verified copies, then restore the exact previous dedicated web executable with a same-filesystem rename. Restart only the web service if the executable changed. Verify the previous manifest and both origins again. Retain both sets of hashed assets for existing tabs.
- If only desktop fails, restore its saved image and relaunch the app after protecting unsaved work. Do not change the accepted web release. If the session daemon or session inventory changed unexpectedly, stop and investigate separately. Never overwrite the session store or restart the daemon as a UI rollback.
- Record the actual deployed or restored revision, verification results, remaining manual checks and recovery path in `AGENTS.md` after the authorized operation.
