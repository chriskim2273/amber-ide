# Blood conversion log

Converting the amber terminal app from Rust to the Blood language
(anomalyco/blood). Work happens in the `convert/blood` worktree; versions
below are recorded verbatim from `blood --version`.

## Phase 0a — toolchain install and skeleton (2026-12-31)

- **Installed Blood version (verbatim):**
  `blood 0.0.29 (#60aab0c7, store vintage #0a10e4f8)`
- **Install method:** downloaded `https://blood-lang.org/install.sh`
  (29,588 bytes, 798 lines) to a temp file, inspected it, then ran it
  with `sh`. The installer downloads `blood-0.0.29-linux-x86_64.tar.gz`
  and `SHA256SUMS.txt` from the `anomalyco/blood` GitHub release, verifies
  SHA-256 fail-closed, extracts to `~/.blood/toolchains/v0.0.29`, and
  symlinks `~/.blood/bin/blood` to the default toolchain. No repository
  clone. Installer output:
  `Installed blood 0.0.29 to /home/poyto/.blood/toolchains/v0.0.29`
- **Skill/guide location:** agent skill at
  `~/.blood/toolchains/v0.0.29/share/skill/SKILL.md` (offline guide topics
  under `~/.blood/toolchains/v0.0.29/share/guide/`, e.g. `packages.md`,
  `upgrading.md`; also `blood guide`). Inner loop per the skill: edit,
  `blood test` to iterate, finish with `blood check` + `blood lint`.
- **Where the version is pinned:** `blood/package.blood` carries
  `toolchain: "0.0.29"`, written by `blood toolchain use 0.0.29` as
  documented in `blood guide packages` ("Compiler version": put
  `toolchain: "X.Y.Z"` in `workspace.blood`, or standalone
  `package.blood`).
- **Skeleton:** `blood new --name amber blood` created a standalone
  Blood package at `blood/` (`blood/package.blood`, entry `amber.main`)
  with the generated hello/test program in `blood/main.blood`
  (`greet()` returns `"hello from amber\n"`; `main()` writes it to
  stdout; one inline `test "greets"`), plus generated `AGENTS.md`,
  `.gitignore`, and `.gitattributes`. No root `.gitignore` change was
  needed: the generated `blood/.gitignore` already ignores `.blood/`
  and the `/amber` binary, and no cache/store files appeared untracked
  in the worktree.
- **Proof commands** (run in `blood/`, all exit 0; verbatim output):
  - `blood test` → `ok listed=0 picked=1 executed=1 passed=1 failed=0 skipped=0 refused=0`
  - `blood check` → `ok: check`
  - `blood lint` → `ok: 0 lint findings`
  - `blood run` → `hello from amber`
- **Disk usage** (`du -sh ~/.blood ~/.cache/blood` at proof time, after
  the commands above):
  - `249M	/home/poyto/.blood`
  - `32M	/home/poyto/.cache/blood`

Next: Phase 0b golden fixtures
