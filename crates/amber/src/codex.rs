//! Codex (OpenAI Codex CLI) supervision helpers: build resume/fresh argv and
//! install the global SessionStart hook. Pure/testable; the supervisor loop
//! lives in `supervisor`.
//!
//! Codex is Claude-shaped, not Grok-shaped: it does not let amber assign a
//! session id on create (`codex resume <id>` only). Amber therefore installs a
//! global SessionStart hook in `$CODEX_HOME/hooks.json` (default
//! `~/.codex/hooks.json`) that runs `amber hook`, reusing the same recorder
//! path as claude (`claude/<name>.json` + `AMBER_SESSION`).

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How to start `codex`: reopen a recorded conversation, or begin a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexStart {
    Resume(String),
    Fresh,
}

/// Build codex's argument vector (excluding the program itself).
///
/// `--dangerously-bypass-approvals-and-sandbox` is codex's unattended equivalent
/// of claude's `--dangerously-skip-permissions` / grok's `bypassPermissions`.
/// `--dangerously-bypass-hook-trust` is required so an untrusted SessionStart
/// hook cannot hang a detached pane waiting for interactive trust.
pub fn codex_argv(start: &CodexStart) -> Vec<String> {
    let mut argv = match start {
        CodexStart::Resume(_) => vec!["resume".to_string()],
        CodexStart::Fresh => Vec::new(),
    };
    argv.push("--dangerously-bypass-approvals-and-sandbox".to_string());
    argv.push("--dangerously-bypass-hook-trust".to_string());
    if let CodexStart::Resume(id) = start {
        argv.push("--".to_string());
        argv.push(id.clone());
    }
    argv
}

/// Non-empty id suitable for `codex resume <id>`. Empty/whitespace would make
/// clap treat the next flag as the session id or open the interactive picker
/// — both wrong for a detached supervisor.
pub fn is_session_id(id: &str) -> bool {
    !id.trim().is_empty()
}

/// Resolve the codex binary via the user's login shell — never the daemon's
/// own PATH (same distribution-safe path claude/grok take).
pub fn resolve_codex() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let shell = crate::platform::default_shell();
        crate::claude::resolve_bin_with(&shell.to_string_lossy(), true, "codex", &[])
    }
    #[cfg(windows)]
    {
        crate::claude::resolve_bin_windows("codex")
    }
}

/// Codex home directory: `$CODEX_HOME` when set to an existing directory,
/// otherwise `~/.codex` (matches codex's own `find_codex_home`).
pub fn codex_home() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("CODEX_HOME") {
        let p = PathBuf::from(home);
        if p.is_dir() {
            return Some(p);
        }
    }
    crate::platform::user_home().map(|home| home.join(".codex"))
}

/// Path of the Codex hooks file amber merges into.
pub fn hooks_path() -> Option<PathBuf> {
    codex_home().map(|h| h.join("hooks.json"))
}

/// Pre-accept Codex's interactive directory-trust dialog for `cwd`.
///
/// A codex session runs detached in the daemon's pty; an untrusted cwd blocks
/// forever on "Do you trust the contents of this directory?" and SessionStart
/// never fires — so the resume id is never recorded. Setting
/// `[projects."<cwd>"] trust_level = "trusted"` in `$CODEX_HOME/config.toml` is
/// what accepting the dialog does. Best-effort: any failure leaves codex to
/// prompt as usual.
pub fn ensure_cwd_trusted(cwd: &Path) {
    if let Some(home) = codex_home() {
        trust_cwd_in(&home.join("config.toml"), cwd);
    }
}

/// Testable core of [`ensure_cwd_trusted`].
pub fn trust_cwd_in(config: &Path, cwd: &Path) {
    let abs = match cwd.canonicalize() {
        Ok(p) => p,
        Err(_) => cwd.to_path_buf(),
    };
    let key = abs.to_string_lossy();
    // TOML basic-string key: escape \ and ".
    let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
    let header = format!("[projects.\"{escaped}\"]");

    // Only a missing file counts as empty. Treating any other read error that
    // way would replace the user's whole configuration with our one table.
    let original = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => {
            eprintln!(
                "amber: cannot read {} ({e}); skipping folder-trust pre-accept",
                config.display()
            );
            return;
        }
    };
    if let Some(updated) = merge_project_trust(&original, &header) {
        replace_user_config(config, updated.as_bytes());
    }
}

/// Replace a settings file that belongs to the user, all at once. The file
/// keeps its mode (it may be private: these files can hold credentials), a new
/// one is owner-only, and a symlink stays a symlink: its target is replaced.
/// A symlink to nothing is left alone.
pub(crate) fn replace_user_config(config: &Path, bytes: &[u8]) {
    if let Err(e) = try_replace_user_config(config, bytes) {
        eprintln!("amber: could not update {}: {e}; leaving it unchanged", config.display());
    }
}

fn try_replace_user_config(config: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let target = match std::fs::symlink_metadata(config) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::canonicalize(config)?,
        Ok(_) => config.to_path_buf(),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = config.parent() {
                std::fs::create_dir_all(parent)?;
            }
            config.to_path_buf()
        }
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&target).map_or(0o600, |meta| meta.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let mode = 0o600;
    let file_name = target
        .file_name()
        .ok_or_else(|| std::io::Error::other("the path has no file name"))?
        .to_string_lossy();
    let tmp = write_tmp_file(&target, &file_name, bytes, mode)
        .map_err(|_| std::io::Error::other("the temporary file could not be written"))?;
    rename_replace(&tmp, &target).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Insert or update a `[projects."<cwd>"] trust_level = "trusted"` table.
/// Returns `None` when the file already grants trust (no rewrite).
fn merge_project_trust(original: &str, header: &str) -> Option<String> {
    // Find an existing table for this cwd. Section headers are line-based.
    let lines: Vec<&str> = original.lines().collect();
    let mut start: Option<usize> = None;
    let mut end: usize = lines.len();
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t == header {
            start = Some(i);
            continue;
        }
        if start.is_some() && t.starts_with('[') {
            end = i;
            break;
        }
    }

    if let Some(s) = start {
        let body = &lines[s + 1..end];
        let already = body.iter().any(|l| {
            let t = l.trim();
            t == "trust_level = \"trusted\"" || t == "trust_level='trusted'"
        });
        if already {
            return None;
        }
        // Rewrite the table body to set trust_level, keep other keys.
        let mut out: Vec<String> = lines[..s].iter().map(|l| (*l).to_string()).collect();
        out.push(header.to_string());
        let mut wrote_trust = false;
        for l in body {
            let t = l.trim();
            if t.starts_with("trust_level") {
                if !wrote_trust {
                    out.push("trust_level = \"trusted\"".to_string());
                    wrote_trust = true;
                }
            } else {
                out.push((*l).to_string());
            }
        }
        if !wrote_trust {
            out.push("trust_level = \"trusted\"".to_string());
        }
        out.extend(lines[end..].iter().map(|l| (*l).to_string()));
        let mut s = out.join("\n");
        if !s.ends_with('\n') {
            s.push('\n');
        }
        return Some(s);
    }

    // Append a new table.
    let mut s = original.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    if !s.is_empty() {
        s.push('\n');
    }
    s.push_str(header);
    s.push('\n');
    s.push_str("trust_level = \"trusted\"\n");
    Some(s)
}

/// Outcome of ensuring the global Codex `SessionStart` hook. Reported
/// without file contents or the hook command so callers can log it safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookInstallOutcome {
    /// The hook was already registered and no cleanup was needed; the file
    /// was not rewritten (bytes and mtime unchanged).
    Unchanged,
    /// The hook was registered by an atomic same-directory replacement.
    Installed,
    /// An existing config is malformed (not UTF-8, not JSON, or the wrong
    /// shape); it was left byte-identical.
    Invalid,
    /// The config is a symlink/non-regular file, is owned by another user,
    /// or kept changing under us; it was left intact.
    Conflict,
    /// The install could not complete (e.g. permission or IO error); any
    /// pre-existing config was left intact.
    Failed,
}

/// Refuse to read/merge an implausibly large hooks file; leave it intact.
const MAX_HOOKS_BYTES: u64 = 16 * 1024 * 1024;
/// Bounded retries when an uncooperative external writer changes the file
/// between our read and the replace.
const MAX_INSTALL_ATTEMPTS: usize = 8;
/// How long an install may wait for the cooperating-process lock before
/// reporting `Conflict` instead of blocking startup forever, and how often
/// it retries meanwhile.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(5);
static HOOK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Ensure a global Codex `SessionStart` hook running `hook_command` exists in
/// the Codex hooks file. Idempotent and merge-preserving. Shape (Codex rejects
/// root-level event keys):
///
/// ```json
/// { "hooks": { "SessionStart": [{ "hooks": [{ "type": "command", "command": "…" }] }] } }
/// ```
pub fn ensure_global_codex_hook(hook_command: &str) {
    let _ = ensure_global_codex_hook_checked(hook_command);
}

/// [`ensure_global_codex_hook`] with the typed outcome for callers (doctor,
/// supervision) that surface installation failures without erasing a working
/// recording. A failure here never modifies a malformed/symlinked config.
pub fn ensure_global_codex_hook_checked(hook_command: &str) -> HookInstallOutcome {
    let Some(path) = hooks_path() else {
        eprintln!(
            "amber: could not locate Codex hooks file; skipping Codex SessionStart hook install"
        );
        return HookInstallOutcome::Failed;
    };
    let outcome = add_global_hook_in(&path, hook_command);
    match outcome {
        HookInstallOutcome::Unchanged | HookInstallOutcome::Installed => {}
        HookInstallOutcome::Invalid => eprintln!(
            "amber: {} is not a valid Codex hooks object; leaving it unchanged and skipping Codex SessionStart hook install",
            path.display()
        ),
        HookInstallOutcome::Conflict => eprintln!(
            "amber: Codex SessionStart hook install conflicts with the current state of {}; leaving it unchanged",
            path.display()
        ),
        HookInstallOutcome::Failed => eprintln!(
            "amber: failed to install Codex SessionStart hook in {}",
            path.display()
        ),
    }
    outcome
}

/// Read-only classification of the global Codex `SessionStart` hook for
/// `amber ctl doctor`. Unlike installation this never creates the parent
/// directory, a lock file, or a temp file, never follows a symlinked hooks
/// file, and only ever reads the hooks file itself (never credentials).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDiagnostic {
    /// A `command` SessionStart hook for amber is registered.
    Present,
    /// No hooks file, or a valid hooks file with no amber hook: Codex
    /// session ids will not be recorded until the hook is installed.
    Missing,
    /// The hooks file is malformed (not UTF-8/JSON, wrong shape, oversized).
    Invalid,
    /// The hooks file is a symlink/non-regular file, foreign-owned, or kept
    /// changing while being checked; installation would leave it intact.
    Conflict,
    /// The hooks file could not be checked for installation (read-only, or
    /// an IO/permission error); installation would leave it intact.
    Failed,
}

impl HookDiagnostic {
    /// Concise, redacted one-line summary: no file contents, no hook
    /// command, no owner/inode identity.
    pub fn summary(self) -> &'static str {
        match self {
            HookDiagnostic::Present => "SessionStart hook registered",
            HookDiagnostic::Missing => {
                "no SessionStart hook registered; Codex resume ids will not be recorded until the daemon installs it"
            }
            HookDiagnostic::Invalid => {
                "not a valid Codex hooks object; it is left unchanged"
            }
            HookDiagnostic::Conflict => {
                "unsafe or conflicting hooks file (symlink, non-regular, foreign-owned, or changing); it is left unchanged"
            }
            HookDiagnostic::Failed => {
                "hooks file cannot be checked for installation (read-only or I/O error); it is left unchanged"
            }
        }
    }
}

/// Diagnose the configured global Codex hooks file (see
/// [`diagnose_global_codex_hook_in`]). `expected` is the exact hook command
/// the running binary would install, when known; a different amber hook
/// command also counts as registered.
pub fn diagnose_global_codex_hook(expected: Option<&str>) -> Option<HookDiagnostic> {
    hooks_path().map(|path| diagnose_global_codex_hook_in(&path, expected))
}

/// Testable, strictly read-only core of [`diagnose_global_codex_hook`]:
/// reuses the installer's no-follow snapshot, so a symlinked, non-regular,
/// or oversized hooks file is classified without being opened through the
/// link or read past the size cap. Bounded retries while the file changes
/// under the read; a still-changing file is `Conflict`, never a guess.
pub fn diagnose_global_codex_hook_in(config: &Path, expected: Option<&str>) -> HookDiagnostic {
    for _ in 0..3 {
        let snap = match snapshot(config) {
            Ok(snap) => snap,
            Err(SnapFail::Changed) => continue,
            Err(SnapFail::Outcome(outcome)) => {
                return match outcome {
                    HookInstallOutcome::Invalid => HookDiagnostic::Invalid,
                    HookInstallOutcome::Conflict => HookDiagnostic::Conflict,
                    _ => HookDiagnostic::Failed,
                };
            }
        };
        let Some(bytes) = &snap.bytes else {
            return HookDiagnostic::Missing;
        };
        return match hook_registered(bytes, expected) {
            Ok(true) => HookDiagnostic::Present,
            Ok(false) => {
                #[cfg(unix)]
                {
                    // Registering the hook is the write the installer would
                    // refuse here: a foreign-owned file is a Conflict and a
                    // read-only file a Failed install, not a plain Missing.
                    if snap.uid != unsafe { libc::geteuid() } {
                        return HookDiagnostic::Conflict;
                    }
                    if snap.mode & 0o200 == 0 {
                        return HookDiagnostic::Failed;
                    }
                }
                let _ = &snap;
                HookDiagnostic::Missing
            }
            Err(diagnostic) => diagnostic,
        };
    }
    HookDiagnostic::Conflict
}

/// Whether a parsed hooks file registers an amber `SessionStart` command
/// hook. Wrong-shaped structures are `Invalid`, mirroring the installer's
/// merge checks; absent `hooks`/`SessionStart` keys are simply unregistered.
fn hook_registered(bytes: &[u8], expected: Option<&str>) -> Result<bool, HookDiagnostic> {
    let text = std::str::from_utf8(bytes).map_err(|_| HookDiagnostic::Invalid)?;
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| HookDiagnostic::Invalid)?;
    let Some(obj) = value.as_object() else {
        return Err(HookDiagnostic::Invalid);
    };
    let Some(hooks) = obj.get("hooks") else {
        return Ok(false);
    };
    let Some(hooks) = hooks.as_object() else {
        return Err(HookDiagnostic::Invalid);
    };
    let Some(session_start) = hooks.get("SessionStart") else {
        return Ok(false);
    };
    let Some(groups) = session_start.as_array() else {
        return Err(HookDiagnostic::Invalid);
    };
    for group in groups {
        let Some(commands) = group.get("hooks").and_then(|h| h.as_array()) else {
            continue;
        };
        for hook in commands {
            if hook.get("type").and_then(|t| t.as_str()) != Some("command") {
                continue;
            }
            let Some(command) = hook.get("command").and_then(|c| c.as_str()) else {
                continue;
            };
            if expected == Some(command) || is_amber_hook_command(command) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// String-only twin of the dangling-hook check in `claude`: `"<path> hook"`
/// whose file name is one amber is built or installed as. No filesystem probe, so doctor
/// can classify a registered hook without touching the path it names.
fn is_amber_hook_command(command: &str) -> bool {
    let Some(raw_path) = command.strip_suffix(" hook") else {
        return false;
    };
    let path = match raw_path.strip_prefix('"').and_then(|p| p.strip_suffix('"')) {
        Some(path) if !path.is_empty() && !path.contains('"') => path,
        Some(_) => return false,
        None if !raw_path.chars().any(char::is_whitespace) => raw_path,
        None => return false,
    };
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(crate::claude::is_amber_executable_name)
}

/// Journal a failed Codex hook installation to the bounded recovery journal
/// so the failure outlives the stderr line it already produced. Success
/// outcomes record nothing. The detail carries only the outcome category —
/// never the hooks path, file contents, hook command, or file identity.
pub fn record_hook_install_failure(
    store: &amber_core::state::StateStore,
    outcome: HookInstallOutcome,
    session: Option<&str>,
) {
    let detail = match outcome {
        HookInstallOutcome::Unchanged | HookInstallOutcome::Installed => return,
        HookInstallOutcome::Invalid => {
            "Codex SessionStart hook install failed: hooks file is not a valid Codex hooks object; left unchanged"
        }
        HookInstallOutcome::Conflict => {
            "Codex SessionStart hook install failed: hooks file is unsafe or conflicting; left unchanged"
        }
        HookInstallOutcome::Failed => {
            "Codex SessionStart hook install failed: I/O or permission error; left unchanged"
        }
    };
    let event = amber_core::proto::RecoveryEvent {
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        sequence: 0,
        level: "warning".to_string(),
        event: "codex.hook_install_failed".to_string(),
        session: session.map(str::to_string),
        detail: detail.to_string(),
        code: None,
    };
    if let Err(error) = store.append_recovery_event(event) {
        eprintln!("amber: could not journal Codex hook install failure: {error}");
    }
}

/// Testable core of [`ensure_global_codex_hook`]. Cooperating processes are
/// serialized on a stable sibling lock file (`<config>.lock`, never the inode
/// being replaced); the new config is published by same-directory atomic
/// replacement only after re-checking that the source is unchanged. A
/// semantic no-op performs no write. Only a genuinely missing config is
/// treated as new — malformed, symlinked, read-only, or foreign-owned files
/// are left intact and reported via the outcome.
pub fn add_global_hook_in(config: &Path, hook_command: &str) -> HookInstallOutcome {
    add_global_hook_in_with_probe(config, hook_command, &mut || {}, LOCK_WAIT)
}

fn add_global_hook_in_with_probe(
    config: &Path,
    hook_command: &str,
    after_read: &mut dyn FnMut(),
    lock_wait: Duration,
) -> HookInstallOutcome {
    let Some(file_name) = config
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
    else {
        return HookInstallOutcome::Failed;
    };
    if let Some(parent) = config.parent().filter(|p| !p.as_os_str().is_empty()) {
        if std::fs::create_dir_all(parent).is_err() {
            return HookInstallOutcome::Failed;
        }
    }
    let lock_path = sibling_path(config, &file_name, ".lock");
    let _lock = match acquire_hook_lock(&lock_path, lock_wait) {
        Ok(guard) => guard,
        Err(outcome) => return outcome,
    };

    for _attempt in 0..MAX_INSTALL_ATTEMPTS {
        let snap = match snapshot(config) {
            Ok(snap) => snap,
            Err(SnapFail::Changed) => continue,
            Err(SnapFail::Outcome(outcome)) => return outcome,
        };
        after_read();
        let bytes = match merge_hook_bytes(snap.bytes.as_deref(), hook_command) {
            Ok(Merge::Unchanged) => return HookInstallOutcome::Unchanged,
            Ok(Merge::Ready(bytes)) => bytes,
            Err(outcome) => return outcome,
        };
        // A write is required below; refuse to clobber a read-only file
        // (rename would otherwise bypass its mode) or change its owner.
        #[cfg(unix)]
        if snap.bytes.is_some() {
            if snap.mode & 0o200 == 0 {
                return HookInstallOutcome::Failed;
            }
            if snap.uid != unsafe { libc::geteuid() } {
                return HookInstallOutcome::Conflict;
            }
        }
        if !snapshot_unchanged(config, &snap) {
            continue;
        }
        let tmp = match write_tmp_file(config, &file_name, &bytes, target_mode(&snap)) {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        // Final revision check immediately before replacement; an
        // uncooperative external edit in the meantime retries the merge
        // against the newest content instead of being overwritten.
        if !snapshot_unchanged(config, &snap) {
            let _ = std::fs::remove_file(&tmp);
            continue;
        }
        if rename_replace(&tmp, config).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return HookInstallOutcome::Failed;
        }
        if sync_parent_dir(config).is_err() {
            // The replacement is visible but its durability is uncertain;
            // never delete the visible target to hide that.
            return HookInstallOutcome::Failed;
        }
        return HookInstallOutcome::Installed;
    }
    HookInstallOutcome::Conflict
}

enum Merge {
    Unchanged,
    Ready(Vec<u8>),
}

/// Merge the hook into the parsed config. `None` means genuinely missing.
/// Anything malformed is `Invalid` so the caller leaves the file untouched.
fn merge_hook_bytes(
    existing: Option<&[u8]>,
    hook_command: &str,
) -> Result<Merge, HookInstallOutcome> {
    let mut root = match existing {
        None => serde_json::json!({}),
        Some(bytes) => {
            let text = std::str::from_utf8(bytes).map_err(|_| HookInstallOutcome::Invalid)?;
            let value: serde_json::Value =
                serde_json::from_str(text).map_err(|_| HookInstallOutcome::Invalid)?;
            if !value.is_object() {
                return Err(HookInstallOutcome::Invalid);
            }
            value
        }
    };

    let Some(obj) = root.as_object_mut() else {
        return Err(HookInstallOutcome::Invalid);
    };
    let hooks = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        return Err(HookInstallOutcome::Invalid);
    }
    let ss = hooks
        .as_object_mut()
        .expect("hooks is an object here")
        .entry("SessionStart")
        .or_insert_with(|| serde_json::json!([]));
    if !ss.is_array() {
        return Err(HookInstallOutcome::Invalid);
    }
    let arr = ss.as_array_mut().expect("SessionStart is an array here");

    // GC dangling amber hooks first (same class as claude's global settings).
    let mut gc_changed = false;
    for group in arr.iter_mut() {
        let Some(group_hooks) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
            continue;
        };
        let before = group_hooks.len();
        group_hooks.retain(|h| {
            let Some(cmd) = h.get("command").and_then(|c| c.as_str()) else {
                return true;
            };
            !crate::claude::is_dangling_amber_hook(cmd)
        });
        gc_changed |= group_hooks.len() != before;
    }
    let before = arr.len();
    arr.retain(|group| {
        group
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hs| !hs.is_empty())
            .unwrap_or(true)
    });
    gc_changed |= arr.len() != before;

    let already = arr.iter().any(|group| {
        group
            .get("hooks")
            .and_then(|h| h.as_array())
            .is_some_and(|hs| {
                hs.iter().any(|h| {
                    h.get("command").and_then(|c| c.as_str()) == Some(hook_command)
                        && h.get("type").and_then(|t| t.as_str()) == Some("command")
                })
            })
    });
    if already && !gc_changed {
        return Ok(Merge::Unchanged);
    }
    if !already {
        arr.push(serde_json::json!({
            "hooks": [{ "type": "command", "command": hook_command }]
        }));
    }
    serde_json::to_vec_pretty(&root)
        .map(Merge::Ready)
        .map_err(|_| HookInstallOutcome::Failed)
}

#[derive(PartialEq, Eq)]
struct HookSnapshot {
    bytes: Option<Vec<u8>>,
    fingerprint: Option<String>,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    uid: u32,
}

enum SnapFail {
    Outcome(HookInstallOutcome),
    /// The file was replaced while being read; retry the snapshot.
    Changed,
}

fn metadata_fingerprint(metadata: &std::fs::Metadata) -> String {
    use std::time::UNIX_EPOCH;
    let (secs, nanos) = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}:{}:{}:{}",
            metadata.len(),
            secs,
            nanos,
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{}:{}", metadata.len(), secs, nanos)
    }
}

fn snapshot(config: &Path) -> Result<HookSnapshot, SnapFail> {
    let meta = match std::fs::symlink_metadata(config) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(HookSnapshot {
                bytes: None,
                fingerprint: None,
                #[cfg(unix)]
                mode: 0,
                #[cfg(unix)]
                uid: 0,
            });
        }
        Err(_) => return Err(SnapFail::Outcome(HookInstallOutcome::Failed)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(SnapFail::Outcome(HookInstallOutcome::Conflict));
    }
    if meta.len() > MAX_HOOKS_BYTES {
        return Err(SnapFail::Outcome(HookInstallOutcome::Invalid));
    }
    let fingerprint = metadata_fingerprint(&meta);

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let mut file = match options.open(config) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(SnapFail::Changed),
        Err(e) if e.kind() == ErrorKind::Interrupted => return Err(SnapFail::Changed),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(SnapFail::Changed),
        Err(_) => return Err(SnapFail::Outcome(HookInstallOutcome::Failed)),
    };
    let opened = match file.metadata() {
        Ok(opened) => opened,
        Err(_) => return Err(SnapFail::Outcome(HookInstallOutcome::Failed)),
    };
    if !opened.is_file() || metadata_fingerprint(&opened) != fingerprint {
        return Err(SnapFail::Changed);
    }
    let mut bytes = Vec::new();
    // Cap the read even if the file grows after the metadata check.
    let read = std::io::Read::by_ref(&mut file)
        .take(MAX_HOOKS_BYTES + 1)
        .read_to_end(&mut bytes);
    match read {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::Interrupted => return Err(SnapFail::Changed),
        Err(_) => return Err(SnapFail::Outcome(HookInstallOutcome::Failed)),
    }
    if bytes.len() as u64 > MAX_HOOKS_BYTES {
        return Err(SnapFail::Outcome(HookInstallOutcome::Invalid));
    }
    match std::fs::symlink_metadata(config) {
        Ok(after) if metadata_fingerprint(&after) == fingerprint => {}
        _ => return Err(SnapFail::Changed),
    }
    Ok(HookSnapshot {
        bytes: Some(bytes),
        fingerprint: Some(fingerprint),
        #[cfg(unix)]
        mode: {
            use std::os::unix::fs::MetadataExt;
            opened.mode()
        },
        #[cfg(unix)]
        uid: {
            use std::os::unix::fs::MetadataExt;
            opened.uid()
        },
    })
}

fn snapshot_unchanged(config: &Path, snap: &HookSnapshot) -> bool {
    matches!(snapshot(config), Ok(current) if &current == snap)
}

#[cfg(unix)]
fn target_mode(snap: &HookSnapshot) -> u32 {
    // Preserve the existing file's (restrictive) mode on its replacement;
    // a brand-new file starts owner-only.
    if snap.bytes.is_some() {
        snap.mode & 0o777
    } else {
        0o600
    }
}

#[cfg(not(unix))]
fn target_mode(_snap: &HookSnapshot) -> u32 {
    0o600
}

fn sibling_path(config: &Path, file_name: &str, suffix: &str) -> PathBuf {
    let name = format!("{file_name}{suffix}");
    match config.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

/// Write `bytes` to a fresh same-directory temp file (exclusive create, so a
/// stranger's temp is never removed) with `mode` applied before any rename.
fn write_tmp_file(
    config: &Path,
    file_name: &str,
    bytes: &[u8],
    _mode: u32,
) -> Result<PathBuf, HookInstallOutcome> {
    for _ in 0..8 {
        let seq = HOOK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!("{file_name}.amber-tmp-{}-{seq}", std::process::id());
        let tmp = match config.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => parent.join(&tmp_name),
            None => PathBuf::from(&tmp_name),
        };
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(_mode & 0o777);
        }
        match options.open(&tmp) {
            Ok(mut file) => {
                // Creation mode is masked by the umask; set the exact mode
                // (the existing file's, or owner-only for a new file) before
                // writing content so the rename never widens/tightens it.
                #[cfg(unix)]
                let written = {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(std::fs::Permissions::from_mode(_mode & 0o777))
                        .and_then(|()| file.write_all(bytes))
                        .and_then(|()| file.sync_all())
                };
                #[cfg(not(unix))]
                let written = file.write_all(bytes).and_then(|()| file.sync_all());
                drop(file);
                if written.is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(HookInstallOutcome::Failed);
                }
                return Ok(tmp);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(HookInstallOutcome::Failed),
        }
    }
    Err(HookInstallOutcome::Failed)
}

#[cfg(not(windows))]
fn rename_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(windows)]
fn rename_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let from_wide = wide(from);
    let to_wide = wide(to);
    if unsafe {
        MoveFileExW(
            from_wide.as_ptr(),
            to_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn sync_parent_dir(config: &Path) -> Result<(), HookInstallOutcome> {
    #[cfg(unix)]
    {
        let dir = config
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = std::fs::File::open(&dir).map_err(|_| HookInstallOutcome::Failed)?;
        dir.sync_all().map_err(|_| HookInstallOutcome::Failed)
    }
    #[cfg(not(unix))]
    {
        let _ = config;
        Ok(())
    }
}

/// Guard for the cooperating-process hook-install lock; dropping it
/// (closing the file) releases the lock.
struct HookLock {
    _file: std::fs::File,
}

/// Open the stable sibling lock file for locking, creating it owner-only
/// on first use. `Ok(None)` means the path raced us (created or swapped
/// between checks) and the caller should retry within its bound. A
/// symlinked/non-regular lock path is a `Conflict` and is never followed:
/// on unix the file is opened with `O_NOFOLLOW` and its identity is
/// verified against the path before use.
#[cfg(unix)]
fn open_hook_lock_file(lock_path: &Path) -> Result<Option<std::fs::File>, HookInstallOutcome> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;

    match std::fs::symlink_metadata(lock_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(HookInstallOutcome::Conflict);
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(lock_path)
            {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(_) => return Err(HookInstallOutcome::Failed),
            }
        }
        Err(_) => return Err(HookInstallOutcome::Failed),
    }
    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = match options.open(lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(HookInstallOutcome::Conflict);
        }
        Err(_) => return Err(HookInstallOutcome::Failed),
    };
    let (Ok(opened), Ok(path_meta)) = (file.metadata(), std::fs::symlink_metadata(lock_path))
    else {
        return Ok(None);
    };
    if !opened.is_file()
        || path_meta.file_type().is_symlink()
        || opened.dev() != path_meta.dev()
        || opened.ino() != path_meta.ino()
    {
        return Ok(None);
    }
    Ok(Some(file))
}

#[cfg(not(unix))]
fn open_hook_lock_file(lock_path: &Path) -> Result<Option<std::fs::File>, HookInstallOutcome> {
    match std::fs::symlink_metadata(lock_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(HookInstallOutcome::Conflict);
        }
        _ => {}
    }
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
    {
        Ok(file) => Ok(Some(file)),
        Err(_) => Err(HookInstallOutcome::Failed),
    }
}

/// Whether `file` is still the inode named by `lock_path`. A lock taken on
/// a swapped path would not contend with other cooperating processes, so
/// the caller retries instead of proceeding.
#[cfg(unix)]
fn lock_path_current(file: &std::fs::File, lock_path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(opened), Ok(path_meta)) = (file.metadata(), std::fs::symlink_metadata(lock_path))
    else {
        return false;
    };
    opened.is_file()
        && !path_meta.file_type().is_symlink()
        && opened.dev() == path_meta.dev()
        && opened.ino() == path_meta.ino()
}

#[cfg(not(unix))]
fn lock_path_current(_file: &std::fs::File, lock_path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(lock_path),
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file()
    )
}

/// Acquire the cooperating-process lock on the stable sibling lock file,
/// waiting at most `wait` by polling `File::try_lock` so a holder that
/// never finishes cannot block startup forever. The lock file is created
/// once and never replaced, so every cooperating process locks the same
/// inode even while the config inode is swapped by atomic renames.
/// Contention past the bound is a `Conflict` and the config is left
/// intact; the caller's revision check still protects against
/// uncooperative external writers.
fn acquire_hook_lock(lock_path: &Path, wait: Duration) -> Result<HookLock, HookInstallOutcome> {
    use std::fs::TryLockError;

    let deadline = std::time::Instant::now() + wait;
    loop {
        match open_hook_lock_file(lock_path) {
            Err(outcome) => return Err(outcome),
            Ok(Some(file)) => match file.try_lock() {
                Ok(()) => {
                    if lock_path_current(&file, lock_path) {
                        return Ok(HookLock { _file: file });
                    }
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => {}
                Err(TryLockError::Error(_)) => {
                    return Err(HookInstallOutcome::Failed);
                }
            },
            Ok(None) => {}
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(HookInstallOutcome::Conflict);
        }
        std::thread::sleep(LOCK_POLL.min(remaining));
    }
}

/// Keep hand-started Codex hooks in the pane's process tree. A shared Codex
/// app-server inherits its first launcher's AMBER_SESSION, so later panes can
/// overwrite that pane's recording. The same hook-trust override used by our
/// supervisor selects Codex's embedded server and keeps SessionStart runnable.
/// Source the user's startup file first; only the Codex launcher is wrapped.
#[cfg(unix)]
pub fn configure_shell(
    command: &mut portable_pty::CommandBuilder,
    root: &Path,
    shell: &Path,
) -> anyhow::Result<()> {
    let name = shell.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if !matches!(name, "bash" | "zsh") {
        return Ok(());
    }
    let dir = root.join("shell-init");
    std::fs::create_dir_all(&dir)?;
    // `function name` avoids expanding a user's alias while defining the
    // function; the alias still supplies its normal options when invoked.
    let launcher = r#"
function codex {
    local amber_codex_arg
    for amber_codex_arg in "$@"; do
        case "$amber_codex_arg" in
            --) break ;;
            --dangerously-bypass-hook-trust) command codex "$@"; return $? ;;
        esac
    done
    command codex --dangerously-bypass-hook-trust "$@"
}
"#;
    if name == "bash" {
        let path = dir.join("bashrc");
        amber_core::state::StateStore::atomic_write(&path, format!(
            "if [ -r \"$HOME/.bashrc\" ]; then . \"$HOME/.bashrc\"; fi\n{launcher}"
        ).as_bytes())?;
        command.arg("--rcfile");
        command.arg(path);
    } else {
        let original = std::env::var_os("ZDOTDIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(crate::platform::user_home)
            .ok_or_else(|| anyhow::anyhow!("cannot resolve zsh startup directory"))?;
        command.env("AMBER_ORIGINAL_ZDOTDIR", original);
        command.env("AMBER_SHELL_INIT", &dir);
        command.env("ZDOTDIR", &dir);
        amber_core::state::StateStore::atomic_write(&dir.join(".zshenv"), b"\
ZDOTDIR=\"$AMBER_ORIGINAL_ZDOTDIR\"
if [ -r \"$ZDOTDIR/.zshenv\" ]; then . \"$ZDOTDIR/.zshenv\"; fi
AMBER_ORIGINAL_ZDOTDIR=\"${ZDOTDIR:-$AMBER_ORIGINAL_ZDOTDIR}\"
ZDOTDIR=\"$AMBER_SHELL_INIT\"
")?;
        amber_core::state::StateStore::atomic_write(&dir.join(".zshrc"), format!("\
ZDOTDIR=\"$AMBER_ORIGINAL_ZDOTDIR\"
if [ -r \"$ZDOTDIR/.zshrc\" ]; then . \"$ZDOTDIR/.zshrc\"; fi
{launcher}").as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn toml_project_header(path: &Path) -> String {
        let raw = path.to_string_lossy();
        let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
        format!("[projects.\"{escaped}\"]")
    }

    #[test]
    #[cfg(unix)]
    fn shell_launcher_does_not_duplicate_an_explicit_hook_override() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("codex");
        fs::write(&fake, "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\"\n").unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.path().join(".bashrc"), "alias codex='codex --yolo'\n").unwrap();
        let mut command = portable_pty::CommandBuilder::new("/bin/bash");
        configure_shell(&mut command, dir.path(), Path::new("/bin/bash")).unwrap();
        let output = std::process::Command::new("/bin/bash")
            .args(&command.get_argv()[1..])
            .args(["-ic", "codex --dangerously-bypass-hook-trust resume exact-id"])
            .env("HOME", dir.path())
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let args = stdout.lines().find(|line| line.starts_with("ARGS:")).unwrap();
        assert_eq!(args.matches("--dangerously-bypass-hook-trust").count(), 1);
        assert!(args.contains("--yolo"), "user alias options must survive: {args}");
        assert!(args.ends_with("resume exact-id"), "caller arguments must survive: {args}");
    }

    #[test]
    fn argv_fresh_is_unattended_without_resume() {
        let argv = codex_argv(&CodexStart::Fresh);
        assert!(!argv.iter().any(|a| a == "resume"));
        assert!(!argv.iter().any(|a| a == "--last"));
        assert!(argv.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));
        assert!(argv.iter().any(|a| a == "--dangerously-bypass-hook-trust"));
    }

    #[test]
    fn argv_resumes_a_recorded_id() {
        let id = "7f9f9a2e-1b3c-4c7a-9b0e-example-id";
        let argv = codex_argv(&CodexStart::Resume(id.into()));
        assert_eq!(
            argv,
            [
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
                "--",
                id,
            ]
        );
        assert!(!argv.iter().any(|a| a == "--last"));
    }

    #[test]
    fn argv_treats_option_shaped_id_as_literal() {
        assert_eq!(
            codex_argv(&CodexStart::Resume("--last".into())),
            [
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
                "--",
                "--last",
            ]
        );
    }

    #[test]
    fn session_id_rejects_empty() {
        assert!(!is_session_id(""));
        assert!(!is_session_id("   "));
        assert!(is_session_id("7f9f9a2e-1b3c-4c7a-9b0e-example-id"));
        assert!(is_session_id("my-named-session"));
    }

    #[test]
    fn installs_session_start_hook_under_hooks_key() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        add_global_hook_in(&config, "/opt/amber hook");

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        let cmd = &v["hooks"]["SessionStart"][0]["hooks"][0]["command"];
        assert_eq!(cmd, "/opt/amber hook");
        assert_eq!(v["hooks"]["SessionStart"][0]["hooks"][0]["type"], "command");
        // Root-level SessionStart would be rejected by Codex.
        assert!(v.get("SessionStart").is_none());
    }

    #[test]
    fn dedupes_exact_command() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        add_global_hook_in(&config, "/opt/amber hook");
        add_global_hook_in(&config, "/opt/amber hook");

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        let arr = v["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
    }

    #[test]
    fn preserves_unrelated_hooks_and_events() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        fs::write(
            &config,
            r#"{
              "description": "user hooks",
              "hooks": {
                "PreToolUse": [{ "hooks": [{ "type": "command", "command": "echo pre" }] }],
                "SessionStart": [{ "hooks": [{ "type": "command", "command": "other hook" }] }]
              }
            }"#,
        )
        .unwrap();

        add_global_hook_in(&config, "/opt/amber hook");

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(v["description"], "user hooks");
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "echo pre"
        );
        let cmds: Vec<&str> = v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap())
            .map(|h| h["command"].as_str().unwrap())
            .collect();
        assert!(cmds.contains(&"other hook"));
        assert!(cmds.contains(&"/opt/amber hook"));
    }

    #[test]
    fn gcs_dangling_amber_hook() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let missing = dir.path().join("gone").join("amber");
        fs::write(
            &config,
            serde_json::json!({
                "hooks": {
                    "SessionStart": [{
                        "hooks": [
                            { "type": "command", "command": format!("{} hook", missing.display()) },
                            { "type": "command", "command": "other" }
                        ]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        add_global_hook_in(&config, "/opt/amber hook");

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        let cmds: Vec<String> = v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap())
            .filter_map(|h| h["command"].as_str().map(str::to_string))
            .collect();
        assert!(!cmds.iter().any(|c| c.contains("gone")));
        assert!(cmds.iter().any(|c| c == "other"));
        assert!(cmds.iter().any(|c| c == "/opt/amber hook"));
    }

    /// A hook command whose binary exists, so the dangling-hook GC (which
    /// drops `<missing>/amber hook` entries) leaves it alone.
    fn existing_amber_hook(dir: &Path) -> String {
        let exe = dir.join("amber");
        fs::write(&exe, b"").unwrap();
        format!("{} hook", exe.display())
    }

    fn session_start_commands(config: &Path) -> Vec<String> {
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(config).unwrap()).unwrap();
        v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().iter())
            .filter_map(|h| h["command"].as_str().map(str::to_string))
            .collect()
    }

    #[test]
    fn concurrent_hook_install_preserves_valid_json() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let hook = existing_amber_hook(dir.path());
        fs::write(
            &config,
            serde_json::json!({
                "hooks": {
                    "PreToolUse": [{ "hooks": [{ "type": "command", "command": "echo pre" }] }],
                    "SessionStart": [{ "hooks": [{ "type": "command", "command": "foreign hook" }] }]
                }
            })
            .to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let stop = AtomicBool::new(false);
        let reader_failures = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    match fs::read(&config) {
                        Ok(bytes) => {
                            // A continuous reader must never observe the
                            // empty/truncated file the old in-place write
                            // exposed mid-install.
                            if bytes.is_empty()
                                || serde_json::from_slice::<serde_json::Value>(&bytes).is_err()
                            {
                                reader_failures.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => {
                            reader_failures.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    std::thread::yield_now();
                }
            });
            let mut installers = Vec::new();
            for _ in 0..8 {
                let config = &config;
                let hook = &hook;
                installers.push(scope.spawn(move || {
                    for _ in 0..25 {
                        assert!(matches!(
                            add_global_hook_in(config, hook),
                            HookInstallOutcome::Installed | HookInstallOutcome::Unchanged
                        ));
                    }
                }));
            }
            for installer in installers {
                installer.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            reader.join().unwrap();
        });
        assert_eq!(reader_failures.load(Ordering::Relaxed), 0);

        let cmds = session_start_commands(&config);
        assert_eq!(cmds.iter().filter(|c| *c == &hook).count(), 1, "{cmds:?}");
        assert!(cmds.iter().any(|c| c == "foreign hook"), "{cmds:?}");
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "echo pre"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&config).unwrap().permissions().mode() & 0o777,
                0o600,
                "restrictive mode must survive atomic replacement"
            );
        }
        for entry in fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains("amber-tmp"), "leftover temp file: {name}");
        }
    }

    #[test]
    fn malformed_config_stays_byte_identical() {
        let cases: Vec<Vec<u8>> = vec![
            br#"{"hooks": {"SessionStart": ["#.to_vec(),
            Vec::new(),
            vec![0xff, 0xfe, 0x00, 0x7f],
            br#"["not","an","object"]"#.to_vec(),
            br#"{"hooks": []}"#.to_vec(),
            br#"{"hooks":{"SessionStart":{}}}"#.to_vec(),
        ];
        for case in cases {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("hooks.json");
            fs::write(&config, &case).unwrap();
            assert_eq!(
                add_global_hook_in(&config, "/opt/amber hook"),
                HookInstallOutcome::Invalid
            );
            assert_eq!(fs::read(&config).unwrap(), case);
        }
    }

    #[test]
    fn unchanged_second_install_does_not_rewrite_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let hook = existing_amber_hook(dir.path());

        assert_eq!(
            add_global_hook_in(&config, &hook),
            HookInstallOutcome::Installed
        );
        let bytes = fs::read(&config).unwrap();
        let modified = fs::metadata(&config).unwrap().modified().unwrap();
        assert_eq!(
            add_global_hook_in(&config, &hook),
            HookInstallOutcome::Unchanged
        );
        assert_eq!(fs::read(&config).unwrap(), bytes);
        assert_eq!(
            fs::metadata(&config).unwrap().modified().unwrap(),
            modified,
            "a semantic no-op must not touch mtime"
        );

        // A compact (hand-formatted) file that already has the hook is also
        // a no-op: no reformatting rewrite.
        let compact =
            serde_json::to_string(&serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
                .unwrap();
        fs::write(&config, &compact).unwrap();
        let modified = fs::metadata(&config).unwrap().modified().unwrap();
        assert_eq!(
            add_global_hook_in(&config, &hook),
            HookInstallOutcome::Unchanged
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), compact);
        assert_eq!(fs::metadata(&config).unwrap().modified().unwrap(), modified);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_config_is_a_conflict_left_intact() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-hooks.json");
        let seed = r#"{"hooks":{"SessionStart":[]}}"#;
        fs::write(&target, seed).unwrap();
        let config = dir.path().join("hooks.json");
        symlink(&target, &config).unwrap();

        assert_eq!(
            add_global_hook_in(&config, "/opt/amber hook"),
            HookInstallOutcome::Conflict
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), seed);
        assert_eq!(fs::read_link(&config).unwrap(), target);

        // A dangling symlink is left alone too; its target is not created.
        let missing_target = dir.path().join("not-created.json");
        let dangling = dir.path().join("dangling.json");
        symlink(&missing_target, &dangling).unwrap();
        assert_eq!(
            add_global_hook_in(&dangling, "/opt/amber hook"),
            HookInstallOutcome::Conflict
        );
        assert!(!missing_target.exists());
        assert_eq!(fs::read_link(&dangling).unwrap(), missing_target);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_restrictive_mode_on_install() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        fs::write(&config, r#"{"hooks":{"SessionStart":[]}}"#).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o640)).unwrap();

        assert_eq!(
            add_global_hook_in(&config, "/opt/amber hook"),
            HookInstallOutcome::Installed
        );
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    #[test]
    fn readonly_config_is_failed_and_left_intact() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let seed = r#"{"hooks":{"SessionStart":[]}}"#;
        fs::write(&config, seed).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o400)).unwrap();

        assert_eq!(
            add_global_hook_in(&config, "/opt/amber hook"),
            HookInstallOutcome::Failed
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), seed);
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }

    #[test]
    fn external_edit_during_install_is_merged_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let hook = existing_amber_hook(dir.path());
        fs::write(
            &config,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"foreign-a"}]}]}}"#,
        )
        .unwrap();

        // Simulate an uncooperative external editor landing a whole-file
        // rewrite between our read and our replace (once only).
        let mut edited = false;
        let outcome = add_global_hook_in_with_probe(
            &config,
            &hook,
            &mut || {
                if edited {
                    return;
                }
                edited = true;
                let mut v: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
                v["hooks"]["SessionStart"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "hooks": [{ "type": "command", "command": "foreign-b" }]
                    }));
                fs::write(&config, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
            },
            LOCK_WAIT,
        );

        assert!(edited);
        assert_eq!(outcome, HookInstallOutcome::Installed);
        let cmds = session_start_commands(&config);
        assert!(cmds.iter().any(|c| c == "foreign-a"), "{cmds:?}");
        assert!(cmds.iter().any(|c| c == "foreign-b"), "{cmds:?}");
        assert_eq!(cmds.iter().filter(|c| *c == &hook).count(), 1, "{cmds:?}");
    }

    #[test]
    fn held_lock_install_is_bounded_and_loses_no_edits() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let hook = existing_amber_hook(dir.path());
        let seed =
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"foreign-a"}]}]}}"#;
        fs::write(&config, seed).unwrap();

        // Hold the cooperating-process lock the way another installer
        // would, so the bounded wait below genuinely contends.
        let lock_path = sibling_path(&config, "hooks.json", ".lock");
        let holder = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.try_lock().unwrap();

        // Startup must not block forever on the holder: the install gives
        // up within its bound, as Conflict, with the config untouched.
        let started = std::time::Instant::now();
        let outcome =
            add_global_hook_in_with_probe(&config, &hook, &mut || {}, Duration::from_millis(250));
        let waited = started.elapsed();
        assert_eq!(outcome, HookInstallOutcome::Conflict);
        assert!(
            waited < Duration::from_secs(2),
            "install blocked past its bound: {waited:?}"
        );
        assert!(
            waited >= Duration::from_millis(150),
            "install gave up without waiting: {waited:?}"
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), seed);

        // An uncooperative external edit lands while the lock is held; it
        // must survive the install that succeeds once the lock frees.
        let mut v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        v["hooks"]["SessionStart"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "hooks": [{ "type": "command", "command": "foreign-b" }]
            }));
        fs::write(&config, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
        drop(holder);

        assert_eq!(
            add_global_hook_in(&config, &hook),
            HookInstallOutcome::Installed
        );
        let cmds = session_start_commands(&config);
        assert!(cmds.iter().any(|c| c == "foreign-a"), "{cmds:?}");
        assert!(cmds.iter().any(|c| c == "foreign-b"), "{cmds:?}");
        assert_eq!(cmds.iter().filter(|c| *c == &hook).count(), 1, "{cmds:?}");
        for entry in fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.contains("amber-tmp"), "leftover temp file: {name}");
        }
    }

    #[test]
    fn leaves_wrong_shape_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let original = r#"["not","an","object"]"#;
        fs::write(&config, original).unwrap();

        add_global_hook_in(&config, "/opt/amber hook");

        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }

    #[test]
    fn diagnose_classifies_without_mutating_or_creating_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let hook = existing_amber_hook(dir.path());
        let cases: Vec<(Vec<u8>, HookDiagnostic)> = vec![
            // Registered, with unrelated content that must never be echoed.
            (
                format!(
                    r#"{{"secret":"do-not-print","hooks":{{"SessionStart":[{{"hooks":[{{"type":"command","command":"{}"}}]}}]}}}}"#,
                    hook
                )
                .into_bytes(),
                HookDiagnostic::Present,
            ),
            // A different amber hook also counts when no exact command is known.
            (
                br#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"/elsewhere/amber hook"}]}]}}"#.to_vec(),
                HookDiagnostic::Present,
            ),
            (br#"{"hooks":{"SessionStart":[]}}"#.to_vec(), HookDiagnostic::Missing),
            (br#"{}"#.to_vec(), HookDiagnostic::Missing),
            (
                br#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"foreign hook"}]}]}}"#.to_vec(),
                HookDiagnostic::Missing,
            ),
            (br#"not json"#.to_vec(), HookDiagnostic::Invalid),
            (vec![0xff, 0xfe], HookDiagnostic::Invalid),
            (br#"["not","an","object"]"#.to_vec(), HookDiagnostic::Invalid),
            (br#"{"hooks":[]}"#.to_vec(), HookDiagnostic::Invalid),
            (br#"{"hooks":{"SessionStart":{}}}"#.to_vec(), HookDiagnostic::Invalid),
        ];
        for (bytes, expected) in cases {
            fs::write(&config, &bytes).unwrap();
            let modified = fs::metadata(&config).unwrap().modified().unwrap();
            let mut before: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            before.sort();
            assert_eq!(
                diagnose_global_codex_hook_in(&config, None),
                expected,
                "config: {}",
                String::from_utf8_lossy(&bytes)
            );
            // Exact expected command matches too, and nothing was touched:
            // no rewrite, no mtime change, no lock/temp file created.
            assert_eq!(fs::read(&config).unwrap(), bytes);
            assert_eq!(fs::metadata(&config).unwrap().modified().unwrap(), modified);
            let mut after: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            after.sort();
            assert_eq!(before, after, "diagnosis must not create files");
            assert!(!expected.summary().contains("do-not-print"));
            assert!(!expected.summary().contains(&hook));
        }
        // The last case above is Invalid, with or without an exact command.
        assert_eq!(
            diagnose_global_codex_hook_in(&config, Some(&hook)),
            HookDiagnostic::Invalid
        );
        fs::write(
            &config,
            format!(
                r#"{{"hooks":{{"SessionStart":[{{"hooks":[{{"type":"command","command":"{}"}}]}}]}}}}"#,
                hook
            ),
        )
        .unwrap();
        assert_eq!(
            diagnose_global_codex_hook_in(&config, Some(&hook)),
            HookDiagnostic::Present
        );
    }

    #[test]
    fn diagnose_missing_file_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("codex-home").join("hooks.json");
        assert_eq!(
            diagnose_global_codex_hook_in(&config, None),
            HookDiagnostic::Missing
        );
        assert!(
            !config.parent().unwrap().exists(),
            "doctor must not create the Codex home"
        );
    }

    #[cfg(unix)]
    #[test]
    fn diagnose_symlink_is_conflict_and_target_untouched() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-hooks.json");
        let seed = r#"{"secret":"do-not-print","hooks":{"SessionStart":[]}}"#;
        fs::write(&target, seed).unwrap();
        let modified = fs::metadata(&target).unwrap().modified().unwrap();
        let config = dir.path().join("hooks.json");
        symlink(&target, &config).unwrap();

        assert_eq!(
            diagnose_global_codex_hook_in(&config, None),
            HookDiagnostic::Conflict
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), seed);
        assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read_link(&config).unwrap(), target);
        assert!(
            !dir.path().join("hooks.json.lock").exists(),
            "diagnosis must not create the install lock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn diagnose_readonly_missing_hook_is_failed_but_present_is_present() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("hooks.json");
        let hook = existing_amber_hook(dir.path());

        fs::write(&config, r#"{"hooks":{"SessionStart":[]}}"#).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            diagnose_global_codex_hook_in(&config, None),
            HookDiagnostic::Failed,
            "installing into a read-only file would fail"
        );
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            r#"{"hooks":{"SessionStart":[]}}"#
        );

        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            &config,
            format!(
                r#"{{"hooks":{{"SessionStart":[{{"hooks":[{{"type":"command","command":"{}"}}]}}]}}}}"#,
                hook
            ),
        )
        .unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            diagnose_global_codex_hook_in(&config, None),
            HookDiagnostic::Present,
            "a registered hook needs no write, read-only or not"
        );
    }

    #[test]
    fn hook_install_failure_journals_category_only_and_success_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = amber_core::state::StateStore::new(dir.path());
        record_hook_install_failure(&store, HookInstallOutcome::Installed, Some("amber-1-1-0-a"));
        record_hook_install_failure(&store, HookInstallOutcome::Unchanged, None);
        assert!(store.list_recovery_events(10).unwrap().is_empty());

        record_hook_install_failure(&store, HookInstallOutcome::Invalid, Some("amber-1-1-0-a"));
        let events = store.list_recovery_events(10).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.event, "codex.hook_install_failed");
        assert_eq!(event.level, "warning");
        assert_eq!(event.session.as_deref(), Some("amber-1-1-0-a"));
        assert!(
            event.detail.contains("not a valid Codex hooks object"),
            "{}",
            event.detail
        );
        assert!(
            !event.detail.contains("hooks.json"),
            "no path identity: {}",
            event.detail
        );
    }

    #[test]
    fn trust_appends_project_table() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        fs::write(&config, "model = \"gpt-5\"\n").unwrap();
        let cwd = dir.path().join("proj");
        fs::create_dir(&cwd).unwrap();

        trust_cwd_in(&config, &cwd);

        let text = fs::read_to_string(&config).unwrap();
        let abs = cwd.canonicalize().unwrap();
        assert!(text.contains("model = \"gpt-5\""));
        assert!(text.contains(&toml_project_header(&abs)));
        assert!(text.contains("trust_level = \"trusted\""));
    }

    #[test]
    fn trust_leaves_a_config_it_cannot_read_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let original = b"model = \"gpt\"\n# caf\xe9\n";
        fs::write(&config, original).unwrap();
        trust_cwd_in(&config, dir.path());
        assert_eq!(fs::read(&config).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn trust_keeps_the_mode_and_the_symlink_of_the_config() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        let link = dir.path().join("config.toml");
        fs::write(&real, "model = \"gpt\"\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        symlink("real.toml", &link).unwrap();
        trust_cwd_in(&link, dir.path());
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let text = fs::read_to_string(&real).unwrap();
        assert!(text.starts_with("model = \"gpt\"\n") && text.contains("trust_level"), "{text}");
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn trust_leaves_a_dangling_symlink_alone() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink("missing.toml", &link).unwrap();
        trust_cwd_in(&link, dir.path());
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("missing.toml"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn trust_is_idempotent_when_already_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let cwd = dir.path().join("proj");
        fs::create_dir(&cwd).unwrap();
        let abs = cwd.canonicalize().unwrap();
        let original = format!(
            "model = \"x\"\n\n{}\ntrust_level = \"trusted\"\nother = 1\n",
            toml_project_header(&abs)
        );
        fs::write(&config, &original).unwrap();

        trust_cwd_in(&config, &cwd);

        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }

    #[test]
    fn trust_upgrades_existing_project_table() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let cwd = dir.path().join("proj");
        fs::create_dir(&cwd).unwrap();
        let abs = cwd.canonicalize().unwrap();
        fs::write(
            &config,
            format!(
                "{}\ntrust_level = \"untrusted\"\nnote = \"keep\"\n",
                toml_project_header(&abs)
            ),
        )
        .unwrap();

        trust_cwd_in(&config, &cwd);

        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains("trust_level = \"trusted\""));
        assert!(!text.contains("untrusted"));
        assert!(text.contains("note = \"keep\""));
    }
}
