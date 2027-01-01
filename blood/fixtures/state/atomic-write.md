# Writes under the state directory

Paths are from the repo root. `atomic-write.json` holds the checkable rules.

## StateStore::atomic_write (crates/amber-core/src/state.rs:774-851)

1. `mkdir -p` the parent (782).
2. Create `<file>.<pid>.<seq>.tmp` beside the target with O_CREAT|O_EXCL,
   mode 0666 less umask (795-820). An existing name is never touched: take
   the next seq, give up after 1000.
3. Write all (832), fsync (837), close.
4. `rename` over the target (843, 859).
5. Open the parent and fsync it (849, 922-926). Windows skips this and uses
   MoveFileExW with write-through (862-920).

A failure before the rename removes only our temporary (76-89). A failed
parent fsync returns an error but the new file stays (844-849).
The old mode is not kept. A symlink target is replaced; a directory fails.

Used for: config.toml, sessions/, claude/<name>.json, scrollback/,
rename.json, recovery-events.json, closed-sessions.json,
snapshot-health.json, clean-shutdown, shell-init/.

Durable removal (state.rs:934-1020): unlink, then fsync the parent; a missing
file is success. Used by rename and rename recovery. `remove_session` and
`remove_claude` only unlink (1047-1053).

## Files written another way

- ui-layout.json (crates/amber/src/layout_cas.rs:533-600): under
  ui-layout.json.lock, temporary `ui-layout.json.<pid>.<seq>.tmp` mode 0600,
  fsync, refuse a symlink target, rename, fsync the directory.
- web-token, router-token (crates/amber/src/platform.rs:38-64): truncated in
  place, then chmod 0600 and verified. Not atomic, no fsync.
- router.toml (crates/amber-router/src/store.rs:59-85): the above to
  `router.toml.<pid>.tmp`, then rename. No fsync.
- claude/<name>.settings.json (crates/amber/src/claude.rs:157-171) and
  last-crash-report.json (crates/amber/src/manager.rs:2134): plain write.
- memory-history/ (crates/amber/src/memory_history.rs:268-340): append,
  directory 0700, files 0600, fdatasync only during an incident.
