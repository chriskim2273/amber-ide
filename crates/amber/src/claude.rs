//! Claude supervision helpers: build the resume/continue argv, generate the
//! per-session settings file with the SessionStart hook, record the rotating
//! session id from hook input, and resolve the claude binary via a login shell
//! (spec §6.2, §8). Pure/testable; the supervisor loop lives in `supervisor`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use amber_core::state::{ClaudeMeta, StateStore};

/// How to start `claude`: resume a specific recorded conversation, continue the
/// most recent one in the cwd, or start a brand-new one. A never-run session
/// must start `Fresh` — `--continue` on it prints "No conversation to continue"
/// and exits, which would burn the supervisor's retry budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeStart {
    Resume(String),
    Continue,
    Fresh,
}

/// Build claude's argument vector (excluding the program itself) for the given
/// start mode.
pub fn claude_argv(start: &ClaudeStart, settings_path: &Path) -> Vec<String> {
    let mut argv = vec!["--dangerously-skip-permissions".to_string()];
    match start {
        ClaudeStart::Resume(id) => {
            argv.push("--resume".to_string());
            argv.push(id.clone());
        }
        ClaudeStart::Continue => argv.push("--continue".to_string()),
        ClaudeStart::Fresh => {}
    }
    argv.push("--settings".to_string());
    argv.push(settings_path.to_string_lossy().to_string());
    argv
}

/// Opt-in tool-selection profile for a Claude launch (M2 experiment).
/// `Standard` is the production default and keeps [`claude_argv`] output
/// byte-identical. `Lean` is experimental and private-fixture only: no
/// production launch path selects it, and native Claude support for the
/// emitted strict empty MCP config is NOT established — evidence so far
/// comes from a fake CLI, which alone is insufficient to claim the
/// installed client enforces the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    #[default]
    Standard,
    Lean,
}

/// Literal inline MCP config for a lean launch: a config naming no
/// servers, passed as ONE argv element after `--mcp-config` — never via a
/// shell, a copied credential file, or the user's own MCP file.
pub const LEAN_MCP_CONFIG: &str = "{\"mcpServers\":{}}";

/// Build claude's argv for `profile`. Lean argv is exactly the standard
/// argv plus `--strict-mcp-config --mcp-config {"mcpServers":{}}`
/// appended, so the resume/continue selection, the `--settings` hook
/// path, and `--dangerously-skip-permissions` are preserved verbatim.
pub fn claude_argv_for_profile(
    start: &ClaudeStart,
    settings_path: &Path,
    profile: ToolProfile,
) -> Vec<String> {
    let mut argv = claude_argv(start, settings_path);
    if profile == ToolProfile::Lean {
        argv.push("--strict-mcp-config".to_string());
        argv.push("--mcp-config".to_string());
        argv.push(LEAN_MCP_CONFIG.to_string());
    }
    argv
}

/// Verdict of the user-policy gate for a lean launch. Lean is available
/// only on `Allowed`; `Unknown` (unverifiable CLI/policy) and
/// `RequiredControl` (a managed server, MCP-backed permission prompt, or
/// plugin MCP override that the strict empty config would omit) both
/// mark lean unavailable. Callers must surface that explicitly — never
/// silently substitute a different tool set or privilege level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeanPolicyAssessment {
    Allowed,
    Unknown,
    RequiredControl(String),
}

impl LeanPolicyAssessment {
    pub fn lean_allowed(&self) -> bool {
        matches!(self, LeanPolicyAssessment::Allowed)
    }
}

/// Caller-observed inputs to [`assess_lean_policy`]. The builder itself
/// reads no configuration and launches nothing; the caller supplies what
/// it verified (offline) about the effective policy.
pub struct LeanPolicyInputs<'a> {
    /// `Some(true)` only when the target CLI is verified to support
    /// `--strict-mcp-config`/`--mcp-config`; `Some(false)` is an
    /// incompatible CLI, `None` is unverified — both assess `Unknown`.
    pub cli_supports_strict_mcp_config: Option<bool>,
    /// Managed MCP servers that must stay available on this launch.
    pub required_managed_servers: &'a [&'a str],
    pub mcp_backed_permission_prompts: bool,
    pub plugin_mcp_overrides: bool,
}

/// Assess whether a lean launch may proceed without omitting a required
/// control or relying on unverified CLI support.
pub fn assess_lean_policy(inputs: &LeanPolicyInputs<'_>) -> LeanPolicyAssessment {
    if !inputs.required_managed_servers.is_empty() {
        return LeanPolicyAssessment::RequiredControl(format!(
            "required managed MCP server(s) would be omitted: {}",
            inputs.required_managed_servers.join(", ")
        ));
    }
    if inputs.mcp_backed_permission_prompts {
        return LeanPolicyAssessment::RequiredControl(
            "MCP-backed permission prompt(s) would be omitted".to_string(),
        );
    }
    if inputs.plugin_mcp_overrides {
        return LeanPolicyAssessment::RequiredControl(
            "plugin MCP override(s) would be omitted".to_string(),
        );
    }
    if inputs.cli_supports_strict_mcp_config != Some(true) {
        return LeanPolicyAssessment::Unknown;
    }
    LeanPolicyAssessment::Allowed
}

/// [`claude_argv_for_profile`] gated by [`assess_lean_policy`]: returns
/// `None` for a lean launch whose policy is not `Allowed` (no fallback
/// argv is substituted). Standard launches are unaffected by the gate.
pub fn claude_argv_for_profile_checked(
    start: &ClaudeStart,
    settings_path: &Path,
    profile: ToolProfile,
    policy: &LeanPolicyAssessment,
) -> Option<Vec<String>> {
    if profile == ToolProfile::Lean && !policy.lean_allowed() {
        return None;
    }
    Some(claude_argv_for_profile(start, settings_path, profile))
}

/// Path of a session's generated claude settings file.
pub fn settings_path(root: &Path, session_name: &str) -> PathBuf {
    root.join("claude").join(format!("{session_name}.settings.json"))
}

/// Write the per-session settings file whose `SessionStart` hook runs
/// `hook_command` (which records the rotating session id). Returns its path.
pub fn write_settings(root: &Path, session_name: &str, hook_command: &str) -> anyhow::Result<PathBuf> {
    let path = settings_path(root, session_name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let settings = serde_json::json!({
        "hooks": {
            "SessionStart": [
                { "hooks": [ { "type": "command", "command": hook_command } ] }
            ]
        }
    });
    std::fs::write(&path, serde_json::to_vec_pretty(&settings)?)?;
    Ok(path)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn refreshed_updated(previous: Option<u64>, current: u64) -> u64 {
    previous.map_or(current, |updated| current.max(updated.saturating_add(1)))
}

/// Record the session id from a SessionStart hook's stdin JSON. Fires on every
/// hook invocation — ids rotate on resume/clear/compaction, last write wins.
///
/// `amber run` spawns claude with `AMBER_SESSION` set and no `env_clear()`, so
/// every descendant of that claude process inherits it too — including a
/// nested `claude` invocation (the pane's own Bash tool, or anything else
/// launched from inside it) in a totally unrelated project. The GLOBAL
/// SessionStart hook (`ensure_global_claude_hook`) fires for that nested
/// claude as well, with the SAME `AMBER_SESSION`, so an unguarded "last write
/// wins" lets an unrelated conversation silently clobber this pane's real
/// resume id. Once a pane is an established agent session — `kind.is_agent()`
/// (claude/grok created as such) or `resume_as_claude` (a hand-started claude
/// already detected) — a hook report whose cwd doesn't match is refused: the
/// pane's OWN claude always fires SessionStart from the exact directory
/// `amber run` launched it in, so this has no legitimate false positive in
/// steady state. (One accepted false-positive window: a shell that goes
/// straight from claude-quit back to a hand-started claude elsewhere, faster
/// than `CLAUDE_ABSENT_THRESHOLD` downgrades `resume_as_claude` — see
/// `record_session_may_reject_a_fast_legitimate_recovery` below.)
pub fn record_session(store: &StateStore, session_name: &str, hook_stdin: &str) -> anyhow::Result<()> {
    let v: serde_json::Value = serde_json::from_str(hook_stdin)?;
    if v.get("agent_kind").and_then(|kind| kind.as_str()) == Some("pi") {
        anyhow::bail!("Pi hooks must be recorded through the daemon");
    }
    let session_id = v
        .get("session_id")
        .and_then(|s| s.as_str())
        .ok_or_else(|| anyhow::anyhow!("hook input missing session_id"))?
        .to_string();
    let cwd = v
        .get("cwd")
        .and_then(|s| s.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    if let Ok(Some(meta)) = store.read_session(session_name) {
        if (meta.kind.is_agent() || meta.resume_as_claude) && cwd != meta.cwd {
            anyhow::bail!(
                "hook cwd {} does not match session {session_name}'s cwd {} — refusing to record \
                 (likely a nested/unrelated claude sharing an inherited AMBER_SESSION)",
                cwd.display(),
                meta.cwd.display()
            );
        }
    }

    let previous = store.read_claude(session_name)?;
    let updated = refreshed_updated(previous.as_ref().map(|meta| meta.updated), now());
    store.write_claude(
        session_name,
        &ClaudeMeta {
            session_id,
            cwd,
            updated,
            session_file: None,
            agent_kind: None,
        },
    )
}

/// Resolve the claude binary through a shell, using an explicit env overlay
/// (tests inject `PATH`). `login` selects `-lic` (user's real PATH) vs `-c`.
pub fn resolve_claude_with(shell: &str, login: bool, extra_env: &[(String, String)]) -> Option<PathBuf> {
    resolve_bin_with(shell, login, "claude", extra_env)
}

/// Resolve an agent binary by name through a shell. Shared by claude/grok/codex:
/// both must be found on the USER's PATH, not the daemon's (spec §8).
pub fn resolve_bin_with(
    shell: &str,
    login: bool,
    bin: &str,
    extra_env: &[(String, String)],
) -> Option<PathBuf> {
    let flag = if login { "-lic" } else { "-c" };
    crate::platform::ask_shell(shell.as_ref(), flag, &format!("command -v {bin}"), extra_env)
        .map(PathBuf::from)
}

/// Resolve an executable from PATH with Windows `PATHEXT` semantics. The
/// Windows branch also checks the native and npm installer locations that are
/// commonly absent from a daemon-launched PATH.
#[cfg(windows)]
pub fn resolve_bin_windows(bin: &str) -> Option<PathBuf> {
    let has_extension = Path::new(bin).extension().is_some();
    let extensions: Vec<String> = if has_extension {
        vec![String::new()]
    } else {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| extension.to_string())
            .collect()
    };
    let probe = |dir: &Path| {
        extensions.iter().find_map(|extension| {
            let candidate = dir.join(format!("{bin}{extension}"));
            candidate.is_file().then_some(candidate)
        })
    };
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if let Some(found) = path_dirs.iter().find_map(|dir| probe(dir)) {
        return Some(found);
    }
    let user_profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
    user_profile
        .as_deref()
        .map(|home| home.join(".local").join("bin"))
        .into_iter()
        .chain(app_data.as_deref().map(|app_data| app_data.join("npm")))
        .find_map(|dir| probe(&dir))
}

/// Resolve claude via the user's login shell (the distribution-safe path — see
/// spec §8; never trusts the daemon's own PATH).
pub fn resolve_claude() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let shell = crate::platform::default_shell();
        resolve_claude_with(&shell.to_string_lossy(), true, &[])
    }
    #[cfg(windows)]
    {
        resolve_bin_windows("claude")
    }
}

pub const HANDOFF_PROMPT: &str = "Create a concise provider-neutral Markdown handoff for another coding agent. Include: goal; latest user request and latest relevant user/assistant messages; decisions and constraints; completed work and changed files; commands/tests and results; blockers; exact next action. Do not expose secrets, credentials, system or developer prompts, or raw tool-output blobs. Output only the handoff Markdown. Do not perform any new work.";

pub fn is_claude_session_id(id: &str) -> bool {
    if id.len() != 36 {
        return false;
    }
    id.bytes().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    })
}

pub fn handoff_argv(id: &str) -> anyhow::Result<Vec<String>> {
    if !is_claude_session_id(id) {
        anyhow::bail!("handoff requires a valid Claude session UUID");
    }
    Ok([
        "--print",
        "--resume",
        id,
        "--fork-session",
        "--no-session-persistence",
        "--safe-mode",
        "--tools",
        "",
        "--output-format",
        "json",
        HANDOFF_PROMPT,
    ]
    .into_iter()
    .map(str::to_string)
    .collect())
}

pub fn create_handoff_with(claude: &Path, id: &str) -> anyhow::Result<String> {
    let output = Command::new(claude).args(handoff_argv(id)?).output()?;
    if !output.status.success() {
        anyhow::bail!("Claude handoff failed with {}", output.status);
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| anyhow::anyhow!("Claude handoff returned invalid JSON"))?;
    let result = value
        .get("result")
        .and_then(serde_json::Value::as_str)
        .filter(|result| !result.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("Claude handoff returned no result"))?;
    Ok(result.to_string())
}

pub fn create_handoff(id: &str) -> anyhow::Result<String> {
    if !is_claude_session_id(id) {
        anyhow::bail!("handoff requires a valid Claude session UUID");
    }
    let claude = resolve_claude()
        .ok_or_else(|| anyhow::anyhow!("Claude executable not found via login shell"))?;
    create_handoff_with(&claude, id)
}

/// Pre-accept claude's interactive folder-trust dialog for `cwd`. A claude
/// session runs detached in the daemon's pty with no client necessarily
/// attached; an untrusted cwd makes claude block forever on the "trust this
/// folder?" prompt, so the session never starts and its SessionStart hook never
/// records the resume id. Setting `projects.<cwd>.hasTrustDialogAccepted=true`
/// in `~/.claude.json` is exactly what accepting the dialog does. Best-effort:
/// any failure leaves claude to prompt as usual.
pub fn ensure_cwd_trusted(cwd: &Path) {
    if let Some(home) = crate::platform::user_home() {
        trust_cwd_in(&home.join(".claude.json"), cwd);
    }
}

/// Ensure a GLOBAL claude `SessionStart` hook running `hook_command` exists in
/// `~/.claude/settings.json`, so a claude the user starts by hand inside an
/// amber shell also records its resume id (the per-session `--settings` hook
/// only covers amber-launched claude). Idempotent and merge-preserving.
pub fn ensure_global_claude_hook(hook_command: &str) {
    if let Some(home) = crate::platform::user_home() {
        add_global_hook_in(&home.join(".claude").join("settings.json"), hook_command);
    }
}

/// True for `"<path> hook"` where `<path>` is an amber binary that is NOT on
/// disk any more — i.e. a hook left behind by an amber that has been deleted
/// (typically a dev build in a removed git worktree). Deliberately narrow: the
/// command must end in exactly ` hook`; its path is either one unquoted word or
/// one double-quoted path, and its filename must be one amber is built or
/// installed as (see [`is_amber_executable_name`]).
/// Shared with the codex global-hook installer.
pub(crate) fn is_dangling_amber_hook(command: &str) -> bool {
    let Some(raw_path) = command.strip_suffix(" hook") else {
        return false;
    };
    let path = match raw_path.strip_prefix('"').and_then(|path| path.strip_suffix('"')) {
        Some(path) if !path.is_empty() && !path.contains('"') => path,
        Some(_) => return false,
        None if !raw_path.chars().any(char::is_whitespace) => raw_path,
        None => return false,
    };
    let is_amber = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_amber_executable_name);
    is_amber && !Path::new(path).exists()
}

/// File names the amber CLI is installed under or built as. The longer names
/// are the artifacts `scripts/dist.sh` writes; a daemon run straight from
/// `dist/` registers its hook under that name. Exact names only, so
/// `amber-router` and unrelated `amber-*` programs never match.
pub(crate) fn is_amber_executable_name(name: &str) -> bool {
    [
        "amber",
        "amber.exe",
        "amber-linux-x86_64",
        "amber-macos-universal",
        "amber-x86_64-apple-darwin",
        "amber-windows-x86_64.exe",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
}

fn add_global_hook_in(config: &Path, hook_command: &str) {
    // Absent or empty file -> start fresh (created below). Anything else that
    // is not a JSON object (a comment or a trailing comma is enough) must be
    // left untouched: warn and continue rather than clobbering the user's
    // settings.
    let parsed = match std::fs::read_to_string(config) {
        Ok(text) if text.trim().is_empty() => Ok(serde_json::json!({})),
        Ok(text) => serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::json!({})),
        Err(e) => Err(e.to_string()),
    };
    let mut root = match parsed {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            eprintln!(
                "amber: {} has a non-object root; skipping global SessionStart hook install",
                config.display()
            );
            return;
        }
        Err(e) => {
            eprintln!(
                "amber: cannot read {} as JSON ({e}); skipping global SessionStart hook install",
                config.display()
            );
            return;
        }
    };

    let obj = root.as_object_mut().expect("root is an object here");
    let hooks = obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        eprintln!(
            "amber: {} key `hooks` is not an object; skipping global SessionStart hook install",
            config.display()
        );
        return;
    }
    let ss = hooks
        .as_object_mut()
        .expect("hooks is an object here")
        .entry("SessionStart")
        .or_insert_with(|| serde_json::json!([]));
    if !ss.is_array() {
        eprintln!(
            "amber: {} key `hooks.SessionStart` is not an array; skipping global SessionStart hook install",
            config.display()
        );
        return;
    }
    let arr = ss.as_array_mut().expect("SessionStart is an array here");

    // Garbage-collect DANGLING amber hooks first. Dedup below is by exact
    // command string, so every distinct binary path installs its own entry —
    // a dev build run out of a git worktree adds one, and deleting that
    // worktree leaves a hook claude fails on at EVERY session start ("hook
    // error ... not found") until the user hand-edits this file. Self-heal
    // instead: drop `<path> hook` entries whose `<path>` is an amber binary
    // that no longer exists. Anything that isn't ours, and any amber binary
    // still on disk, is left strictly alone.
    let mut pruned = false;
    for group in arr.iter_mut() {
        let Some(hooks) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) else { continue };
        let before = hooks.len();
        hooks.retain(|h| {
            let Some(cmd) = h.get("command").and_then(|c| c.as_str()) else { return true };
            !is_dangling_amber_hook(cmd)
        });
        pruned |= hooks.len() != before;
    }
    // A group emptied by that sweep was ours alone — drop the husk.
    arr.retain(|group| {
        group
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hs| !hs.is_empty())
            .unwrap_or(true)
    });

    // Already installed? Don't duplicate, but still save what was pruned.
    let present = arr.iter().any(|group| {
        group
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hs| hs.iter().any(|h| h.get("command").and_then(|c| c.as_str()) == Some(hook_command)))
            .unwrap_or(false)
    });
    if present && !pruned {
        return;
    }
    if !present {
        arr.push(serde_json::json!({ "hooks": [ { "type": "command", "command": hook_command } ] }));
    }

    if let Ok(out) = serde_json::to_string_pretty(&root) {
        crate::codex::replace_user_config(config, out.as_bytes());
    }
}

fn trust_cwd_in(config: &Path, cwd: &Path) {
    let Ok(text) = std::fs::read_to_string(config) else { return };
    let Ok(mut root) = serde_json::from_str::<serde_json::Value>(&text) else { return };
    // A non-object root would panic on `root["projects"] = ...` (serde_json
    // IndexMut). Leave any wrong-shaped file untouched: warn and continue.
    let Some(obj) = root.as_object_mut() else {
        eprintln!(
            "amber: {} has a non-object root; skipping folder-trust pre-accept",
            config.display()
        );
        return;
    };
    match obj.get("projects") {
        None => {
            obj.insert("projects".to_string(), serde_json::json!({}));
        }
        Some(p) if p.is_object() => {}
        Some(_) => {
            eprintln!(
                "amber: {} key `projects` is not an object; skipping folder-trust pre-accept",
                config.display()
            );
            return;
        }
    }
    let key = cwd.to_string_lossy().to_string();
    let projects = root["projects"].as_object_mut().expect("projects is an object");
    let entry = projects.entry(key).or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    // Already trusted -> don't rewrite (avoids clobbering claude's own writes).
    if entry.get("hasTrustDialogAccepted").and_then(|v| v.as_bool()) == Some(true) {
        return;
    }
    entry["hasTrustDialogAccepted"] = serde_json::Value::Bool(true);
    if let Ok(out) = serde_json::to_string(&root) {
        crate::codex::replace_user_config(config, out.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amber_core::state::{SessionKind, SessionMeta, StateStore};
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn argv_resumes_a_recorded_id() {
        let argv = claude_argv(&ClaudeStart::Resume("sid-123".into()), Path::new("/s/set.json"));
        assert_eq!(argv[0], "--dangerously-skip-permissions");
        assert!(argv.iter().any(|a| a == "--resume"));
        assert!(argv.iter().any(|a| a == "sid-123"));
        assert!(!argv.iter().any(|a| a == "--continue"));
        let i = argv.iter().position(|a| a == "--settings").unwrap();
        assert_eq!(argv[i + 1], "/s/set.json");
    }

    #[test]
    fn argv_continue_mode() {
        let argv = claude_argv(&ClaudeStart::Continue, Path::new("/s/set.json"));
        assert!(argv.iter().any(|a| a == "--continue"));
        assert!(!argv.iter().any(|a| a == "--resume"));
    }

    #[test]
    fn argv_fresh_has_no_resume_or_continue() {
        // A brand-new session must start clean: no --resume and no --continue.
        let argv = claude_argv(&ClaudeStart::Fresh, Path::new("/s/set.json"));
        assert!(!argv.iter().any(|a| a == "--continue"));
        assert!(!argv.iter().any(|a| a == "--resume"));
        assert!(argv.iter().any(|a| a == "--settings"));
    }

    #[test]
    fn standard_argv_is_unchanged() {
        // The pre-profile production argv, byte for byte, for every start
        // mode — ToolProfile::Standard must reproduce it exactly.
        let settings = Path::new("/s/set.json");
        let owned = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        assert_eq!(
            claude_argv(&ClaudeStart::Fresh, settings),
            owned(&["--dangerously-skip-permissions", "--settings", "/s/set.json"])
        );
        assert_eq!(
            claude_argv(&ClaudeStart::Continue, settings),
            owned(&["--dangerously-skip-permissions", "--continue", "--settings", "/s/set.json"])
        );
        assert_eq!(
            claude_argv(&ClaudeStart::Resume("sid-123".into()), settings),
            owned(&[
                "--dangerously-skip-permissions",
                "--resume",
                "sid-123",
                "--settings",
                "/s/set.json",
            ])
        );
        for start in [
            ClaudeStart::Fresh,
            ClaudeStart::Continue,
            ClaudeStart::Resume("sid-123".into()),
        ] {
            assert_eq!(
                claude_argv_for_profile(&start, settings, ToolProfile::Standard),
                claude_argv(&start, settings),
                "standard profile must not alter argv for {start:?}"
            );
            assert_eq!(ToolProfile::default(), ToolProfile::Standard);
        }
    }

    #[test]
    fn lean_argv_preserves_exact_resume_and_hook() {
        // Same settings path (same cwd) under both profiles: lean is the
        // standard argv with ONLY the two strict-MCP flags appended. The
        // path carries a space to prove it stays one argv element, and a
        // rotated recording must resume the NEW id exactly.
        let settings = Path::new("/tmp/my dir/set.json");
        let starts = [
            ClaudeStart::Fresh,
            ClaudeStart::Continue,
            ClaudeStart::Resume("id-before-rotation".into()),
            ClaudeStart::Resume("id-after-rotation".into()),
        ];
        assert_eq!(LEAN_MCP_CONFIG, "{\"mcpServers\":{}}");
        for start in &starts {
            let standard = claude_argv(start, settings);
            let lean = claude_argv_for_profile(start, settings, ToolProfile::Lean);
            assert_eq!(
                &lean[..standard.len()],
                &standard[..],
                "lean must preserve every standard element verbatim for {start:?}"
            );
            assert_eq!(lean.len(), standard.len() + 3, "only the two config flags added");
            assert_eq!(
                &lean[standard.len()..],
                &[
                    "--strict-mcp-config".to_string(),
                    "--mcp-config".to_string(),
                    "{\"mcpServers\":{}}".to_string(),
                ][..]
            );
            assert_eq!(lean[0], "--dangerously-skip-permissions");
            assert_eq!(lean.iter().filter(|a| *a == "--strict-mcp-config").count(), 1);
            assert_eq!(lean.iter().filter(|a| *a == "--mcp-config").count(), 1);
            let settings_at = lean.iter().position(|a| a == "--settings").unwrap();
            assert_eq!(lean[settings_at + 1], "/tmp/my dir/set.json");
            // Building lean for one profile leaves the standard argv intact.
            assert_eq!(claude_argv(start, settings), standard);
            assert!(!standard.iter().any(|a| a == "--strict-mcp-config" || a == "--mcp-config"));
        }
        // Exact resume id: its own element, immediately after --resume,
        // exactly once — for the rotated recording too.
        let rotated = claude_argv_for_profile(
            &ClaudeStart::Resume("id-after-rotation".into()),
            settings,
            ToolProfile::Lean,
        );
        let resume_at = rotated.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(rotated[resume_at + 1], "id-after-rotation");
        assert_eq!(rotated.iter().filter(|a| *a == "id-after-rotation").count(), 1);
        assert!(!rotated.iter().any(|a| a == "--continue"));
    }

    #[test]
    fn lean_unavailable_when_policy_unknown_or_required_without_fallback() {
        let settings = Path::new("/s/set.json");
        let start = ClaudeStart::Resume("sid-123".into());
        let clean = |supports: Option<bool>| LeanPolicyInputs {
            cli_supports_strict_mcp_config: supports,
            required_managed_servers: &[],
            mcp_backed_permission_prompts: false,
            plugin_mcp_overrides: false,
        };

        // Verified support + no required controls -> lean allowed, exact argv.
        let allowed = assess_lean_policy(&clean(Some(true)));
        assert_eq!(allowed, LeanPolicyAssessment::Allowed);
        assert!(allowed.lean_allowed());
        assert_eq!(
            claude_argv_for_profile_checked(&start, settings, ToolProfile::Lean, &allowed),
            Some(claude_argv_for_profile(&start, settings, ToolProfile::Lean))
        );

        // Unverified and incompatible CLIs both assess Unknown -> lean
        // unavailable. None (not a standard argv) proves no silent fallback
        // to a different tool set.
        for supports in [None, Some(false)] {
            let unknown = assess_lean_policy(&clean(supports));
            assert_eq!(
                unknown,
                LeanPolicyAssessment::Unknown,
                "supports={supports:?}"
            );
            assert!(!unknown.lean_allowed());
            assert_eq!(
                claude_argv_for_profile_checked(&start, settings, ToolProfile::Lean, &unknown),
                None
            );
            // Standard launches are unaffected by the gate.
            assert_eq!(
                claude_argv_for_profile_checked(&start, settings, ToolProfile::Standard, &unknown),
                Some(claude_argv(&start, settings))
            );
        }

        // Each required control that the strict empty config would omit
        // blocks lean by name, even on a verified CLI.
        let managed = assess_lean_policy(&LeanPolicyInputs {
            required_managed_servers: &["managed-tools"],
            ..clean(Some(true))
        });
        assert!(
            matches!(&managed, LeanPolicyAssessment::RequiredControl(reason) if reason.contains("managed-tools")),
            "required managed server must block lean, got {managed:?}"
        );
        let prompts = assess_lean_policy(&LeanPolicyInputs {
            mcp_backed_permission_prompts: true,
            ..clean(Some(true))
        });
        assert!(
            matches!(&prompts, LeanPolicyAssessment::RequiredControl(reason) if reason.contains("permission")),
            "MCP-backed permission prompts must block lean, got {prompts:?}"
        );
        let plugins = assess_lean_policy(&LeanPolicyInputs {
            plugin_mcp_overrides: true,
            ..clean(Some(true))
        });
        assert!(
            matches!(&plugins, LeanPolicyAssessment::RequiredControl(reason) if reason.contains("plugin")),
            "plugin MCP overrides must block lean, got {plugins:?}"
        );
        for blocked in [managed, prompts, plugins] {
            assert!(!blocked.lean_allowed());
            assert_eq!(
                claude_argv_for_profile_checked(&start, settings, ToolProfile::Lean, &blocked),
                None,
                "lean must be unavailable (not fall back) when {blocked:?}"
            );
        }
    }

    #[test]
    fn record_session_writes_claude_meta() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let hook_json = r#"{"session_id":"sid-1","cwd":"/tmp/proj","hook_event_name":"SessionStart"}"#;
        record_session(&store, "work", hook_json).unwrap();
        let meta = store.read_claude("work").unwrap().unwrap();
        assert_eq!(meta.session_id, "sid-1");
        assert_eq!(meta.cwd, Path::new("/tmp/proj"));
    }

    #[test]
    fn record_session_last_write_wins() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        record_session(&store, "w", r#"{"session_id":"first","cwd":"/a"}"#).unwrap();
        record_session(&store, "w", r#"{"session_id":"second","cwd":"/a"}"#).unwrap();
        assert_eq!(store.read_claude("w").unwrap().unwrap().session_id, "second");
    }

    #[test]
    fn record_session_refreshes_same_id_within_the_same_second() {
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        let previous_updated = now().saturating_add(3_600);
        store
            .write_claude(
                "w",
                &ClaudeMeta { session_file: None, agent_kind: None,
                    session_id: "same-id".into(),
                    cwd: "/a".into(),
                    updated: previous_updated,
                },
            )
            .unwrap();

        record_session(&store, "w", r#"{"session_id":"same-id","cwd":"/a"}"#).unwrap();

        assert_eq!(
            store.read_claude("w").unwrap().unwrap(),
            ClaudeMeta { session_file: None, agent_kind: None,
                session_id: "same-id".into(),
                cwd: "/a".into(),
                updated: previous_updated + 1,
            }
        );
    }

    #[test]
    fn record_session_refuses_a_hook_fired_outside_an_established_sessions_cwd() {
        // `amber run` spawns claude with `AMBER_SESSION` in its environment and
        // no `env_clear()`, so every descendant of that claude process inherits
        // it too — including a nested `claude` invocation (e.g. via the pane's
        // own Bash tool) in a totally unrelated project. The GLOBAL SessionStart
        // hook fires for that nested claude as well, and `run_hook` trusts
        // `AMBER_SESSION` blindly — so without this guard, the nested session's
        // id silently clobbers this pane's real resume id (reproduces amber
        // session 17, 2026-08-03: its recorded id turned out to belong to an
        // unrelated `agentic-employee` conversation).
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "work".to_string(),
                cwd: PathBuf::from("/home/u/amber-ide"),
                kind: SessionKind::Shell,
                updated: 0,
                title: None,
                resume_as_claude: true,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        record_session(&store, "work", r#"{"session_id":"real-id","cwd":"/home/u/amber-ide"}"#)
            .unwrap();

        let result = record_session(
            &store,
            "work",
            r#"{"session_id":"intruder-id","cwd":"/home/u/other-project"}"#,
        );
        assert!(result.is_err(), "a hook fired outside the session's cwd must be refused");

        let meta = store.read_claude("work").unwrap().unwrap();
        assert_eq!(meta.session_id, "real-id", "the real resume id must survive");
    }

    #[test]
    fn record_session_accepts_a_matching_cwd_on_an_established_session() {
        // The pane's OWN claude firing SessionStart again (resume/compaction)
        // must keep working — it always reports the same cwd it was launched
        // with.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "work".to_string(),
                cwd: PathBuf::from("/home/u/amber-ide"),
                kind: SessionKind::Shell,
                updated: 0,
                title: None,
                resume_as_claude: true,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        record_session(&store, "work", r#"{"session_id":"first","cwd":"/home/u/amber-ide"}"#)
            .unwrap();
        record_session(&store, "work", r#"{"session_id":"rotated","cwd":"/home/u/amber-ide"}"#)
            .unwrap();
        assert_eq!(store.read_claude("work").unwrap().unwrap().session_id, "rotated");
    }

    #[test]
    fn record_session_untracked_session_is_unguarded() {
        // No `SessionMeta` on disk (e.g. a hand-started claude in a plain shell
        // pane, before the periodic snapshot has even created one) — nothing to
        // compare against, so the write must go through as before.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        record_session(&store, "untracked", r#"{"session_id":"x","cwd":"/anywhere"}"#).unwrap();
        assert_eq!(store.read_claude("untracked").unwrap().unwrap().session_id, "x");
    }

    #[test]
    fn record_session_guards_a_kind_claude_pane_even_before_resume_as_claude_flips() {
        // `supervisor.rs` sets `AMBER_SESSION` on the grok launch path too (grok's
        // id lives in this same file), and a pane created directly as
        // `kind: Claude`/`Grok` never has `resume_as_claude` set at all —
        // `persist_live_cwd` only touches `Shell`-kind sessions. Gating solely on
        // `resume_as_claude` would leave both unguarded from the moment they're
        // created.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "agent".to_string(),
                cwd: PathBuf::from("/home/u/amber-ide"),
                kind: SessionKind::Grok,
                updated: 0,
                title: None,
                resume_as_claude: false,
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        record_session(&store, "agent", r#"{"session_id":"real-id","cwd":"/home/u/amber-ide"}"#)
            .unwrap();

        let result =
            record_session(&store, "agent", r#"{"session_id":"intruder","cwd":"/elsewhere"}"#);
        assert!(result.is_err(), "an agent-kind pane must be guarded from creation, not just detection");
        assert_eq!(store.read_claude("agent").unwrap().unwrap().session_id, "real-id");
    }

    #[test]
    fn record_session_may_reject_a_fast_legitimate_recovery() {
        // Accepted tradeoff, documented rather than fixed: if a shell drops to a
        // bare shell (claude quit/crashed) and the user `cd`s + hand-starts
        // claude again in a NEW directory faster than
        // `CLAUDE_ABSENT_THRESHOLD` downgrades `resume_as_claude` back to
        // false (~20 s at the default snapshot cadence), the hook's report of
        // the new — genuinely correct — cwd still doesn't match the
        // still-stale `meta.cwd`, and this guard refuses it exactly like it
        // would refuse an intruder. `run_hook` swallows the error to stderr,
        // so this surfaces one restart later as the same "conversation
        // couldn't be found" symptom this fix targets. Rare (requires a
        // sub-20s reaction) and one-directional (only ever loses a fresh
        // relocation, never resurrects an intruder), so left as a known gap
        // rather than adding cross-referencing against `claude_absent`
        // streak state that only `SessionManager` has.
        let dir = tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store
            .write_session(&SessionMeta {
                name: "work".to_string(),
                cwd: PathBuf::from("/home/u/old-project"),
                kind: SessionKind::Shell,
                updated: 0,
                title: None,
                resume_as_claude: true, // downgrade hasn't happened yet
                resume_as_muse: false,
                resume_as_codex: false,
                resume_as_opencode: false,
                run_state: None,
                slot: 1,
                protected: false,
                memory_limit_mb: None,
            })
            .unwrap();
        let result =
            record_session(&store, "work", r#"{"session_id":"new-real-id","cwd":"/home/u/new-project"}"#);
        assert!(result.is_err(), "documents the accepted false-positive window");
    }

    #[test]
    fn write_settings_embeds_sessionstart_hook() {
        let dir = tempdir().unwrap();
        let path = write_settings(dir.path(), "work", "/usr/bin/amber hook").unwrap();
        assert!(path.exists());
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let cmd = &v["hooks"]["SessionStart"][0]["hooks"][0]["command"];
        assert_eq!(cmd, "/usr/bin/amber hook");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_finds_claude_on_path() {
        let dir = tempdir().unwrap();
        // fake executable named `claude`
        let fake = dir.path().join("claude");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_env = format!("{}:/bin:/usr/bin", dir.path().display());
        let resolved =
            resolve_claude_with("sh", false, &[("PATH".to_string(), path_env)]).unwrap();
        assert_eq!(resolved, fake);
    }

    /// A home folder with a fake `claude` on PATH and `startup` as `.profile`.
    #[cfg(unix)]
    fn resolve_from_login_shell(startup: &str) -> (Option<PathBuf>, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let home = tempdir().unwrap();
        let fake = home.path().join("claude");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let profile = format!("PATH={}:/bin:/usr/bin\n{startup}\n", home.path().display());
        std::fs::write(home.path().join(".profile"), profile).unwrap();
        let env = [("HOME".to_string(), home.path().display().to_string())];
        (resolve_claude_with("sh", true, &env), fake)
    }

    #[cfg(unix)]
    #[test]
    fn resolve_ignores_what_the_startup_files_print() {
        for startup in [
            "echo 'Welcome back!'; echo",
            "printf 'no line end> '",
            "trap 'echo goodbye' EXIT",
        ] {
            let (resolved, fake) = resolve_from_login_shell(startup);
            assert_eq!(resolved, Some(fake), "startup file: {startup}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_is_none_when_the_startup_files_end_the_shell() {
        let (resolved, _) = resolve_from_login_shell("echo 'Welcome back!'; exit 0");
        assert_eq!(resolved, None);
    }

    #[test]
    fn trust_cwd_sets_flag_and_preserves_other_config() {
        let dir = tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        std::fs::write(
            &config,
            r#"{"numStartups":5,"projects":{"/existing":{"hasTrustDialogAccepted":true}}}"#,
        )
        .unwrap();
        trust_cwd_in(&config, Path::new("/home/u/proj"));
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(v["projects"]["/home/u/proj"]["hasTrustDialogAccepted"], serde_json::json!(true));
        // Unrelated keys and existing projects survive the rewrite.
        assert_eq!(v["numStartups"], serde_json::json!(5));
        assert_eq!(v["projects"]["/existing"]["hasTrustDialogAccepted"], serde_json::json!(true));
    }

    #[test]
    fn add_global_hook_prunes_amber_hooks_whose_binary_is_gone() {
        // Every distinct amber binary path appends its OWN SessionStart entry
        // (dedup is by exact command string). A dev build run from a git
        // worktree therefore leaves a dangling hook behind once that worktree
        // is deleted, and claude then reports a failed SessionStart hook on
        // every session start until the user hand-edits their settings.
        // Installing must clean those up.
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let gone = dir.path().join("worktree/target/debug/amber");
        std::fs::write(
            &config,
            serde_json::to_string(&serde_json::json!({
                "hooks": { "SessionStart": [
                    { "hooks": [ { "type": "command", "command": "~/.claude/hooks/unrelated" } ] },
                    { "hooks": [ { "type": "command", "command": format!("{} hook", gone.display()) } ] }
                ] } }))
            .unwrap(),
        )
        .unwrap();

        add_global_hook_in(&config, "/usr/local/bin/amber hook");

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let cmds: Vec<String> = after["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().clone())
            .map(|h| h["command"].as_str().unwrap().to_string())
            .collect();
        assert!(
            !cmds.iter().any(|c| c.starts_with(&gone.display().to_string())),
            "the dangling amber hook must be pruned, got {cmds:?}"
        );
        assert!(cmds.iter().any(|c| c == "/usr/local/bin/amber hook"), "the new hook is installed");
        assert!(
            cmds.iter().any(|c| c == "~/.claude/hooks/unrelated"),
            "a hook that is not ours is never touched, got {cmds:?}"
        );
    }

    #[test]
    fn add_global_hook_saves_the_cleanup_when_the_current_hook_is_already_installed() {
        // The usual state: the installed amber's hook is present and a build
        // from a since-deleted worktree left a second one behind.
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let gone = dir.path().join("worktree/dist/amber-linux-x86_64");
        std::fs::write(
            &config,
            serde_json::to_string(&serde_json::json!({
                "hooks": { "SessionStart": [
                    { "hooks": [ { "type": "command", "command": "/usr/local/bin/amber-current hook" } ] },
                    { "hooks": [ { "type": "command", "command": format!("{} hook", gone.display()) } ] }
                ] } }))
            .unwrap(),
        )
        .unwrap();

        add_global_hook_in(&config, "/usr/local/bin/amber-current hook");

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after["hooks"]["SessionStart"],
            serde_json::json!([
                { "hooks": [ { "type": "command", "command": "/usr/local/bin/amber-current hook" } ] }
            ])
        );
    }

    #[test]
    fn dangling_hook_recognizes_release_artifact_names_only() {
        let dir = tempdir().unwrap();
        let hook = |name: &str| format!("{} hook", dir.path().join("gone").join(name).display());
        for name in [
            "amber",
            "amber-linux-x86_64",
            "amber-macos-universal",
            "amber-x86_64-apple-darwin",
            "amber-windows-x86_64.exe",
        ] {
            assert!(is_dangling_amber_hook(&hook(name)), "{name} is an amber build");
        }
        for name in ["amber-router-linux-x86_64", "amber-notes", "ambergris"] {
            assert!(!is_dangling_amber_hook(&hook(name)), "{name} is not ours to remove");
        }
    }

    #[test]
    fn dangling_hook_recognizes_quoted_windows_cli_path() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("Ada Lovelace").join("amber.exe");
        let command = format!(r#""{}" hook"#, missing.display());
        assert!(is_dangling_amber_hook(&command));
    }

    #[test]
    fn add_global_hook_keeps_amber_hooks_whose_binary_still_exists() {
        // Only MISSING binaries are pruned — a second, live amber install
        // (say ~/.local/bin plus a dev build) is the user's business.
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let live = dir.path().join("amber");
        std::fs::write(&live, "#!/bin/sh\n").unwrap();
        std::fs::write(
            &config,
            serde_json::to_string(&serde_json::json!({
                "hooks": { "SessionStart": [
                    { "hooks": [ { "type": "command", "command": format!("{} hook", live.display()) } ] }
                ] } }))
            .unwrap(),
        )
        .unwrap();

        add_global_hook_in(&config, "/usr/local/bin/amber hook");

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let cmds: Vec<String> = after["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().clone())
            .map(|h| h["command"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(cmds.len(), 2, "the live existing hook and the new one both remain: {cmds:?}");
    }

    #[test]
    fn global_hook_merges_preserves_and_is_idempotent() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        std::fs::write(
            &config,
            r#"{"theme":"dark","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"other"}]}]}}"#,
        )
        .unwrap();
        add_global_hook_in(&config, "/x/amber hook");
        add_global_hook_in(&config, "/x/amber hook"); // idempotent
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(v["theme"], serde_json::json!("dark")); // unrelated key preserved
        let arr = v["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 2, "existing hook group preserved, amber added once");
        let amber = arr
            .iter()
            .filter(|g| g["hooks"][0]["command"] == serde_json::json!("/x/amber hook"))
            .count();
        assert_eq!(amber, 1, "amber hook present exactly once");
    }

    #[test]
    fn global_hook_creates_missing_config() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("nested").join("settings.json");
        add_global_hook_in(&config, "/x/amber hook");
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert_eq!(
            v["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            serde_json::json!("/x/amber hook")
        );
    }

    #[test]
    fn global_hook_leaves_a_config_it_cannot_parse_untouched() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let broken: [&[u8]; 4] = [
            b"{\n  // my note\n  \"model\": \"opus\"\n}\n",
            b"{ \"model\": \"opus\", }",
            b"{ \"model\": \"op",
            b"{ \"model\": \"\xff\" }",
        ];
        for original in broken {
            std::fs::write(&config, original).unwrap();
            add_global_hook_in(&config, "/x/amber hook");
            assert_eq!(std::fs::read(&config).unwrap(), original);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn global_hook_fills_an_empty_config() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        std::fs::write(&config, " \n").unwrap();
        add_global_hook_in(&config, "/x/amber hook");
        assert!(std::fs::read_to_string(&config).unwrap().contains("/x/amber hook"));
    }

    #[cfg(unix)]
    #[test]
    fn rewriting_a_config_keeps_its_mode_and_its_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        for mode in [0o600, 0o640, 0o664] {
            let dir = tempdir().unwrap();
            let dotfiles = dir.path().join("dotfiles");
            std::fs::create_dir(&dotfiles).unwrap();
            for name in ["settings.json", ".claude.json"] {
                let real = dotfiles.join(name);
                std::fs::write(&real, r#"{"keep":1}"#).unwrap();
                std::fs::set_permissions(&real, std::fs::Permissions::from_mode(mode)).unwrap();
                let link = dir.path().join(name);
                symlink(Path::new("dotfiles").join(name), &link).unwrap();
                if name == "settings.json" {
                    add_global_hook_in(&link, "/x/amber hook");
                } else {
                    trust_cwd_in(&link, Path::new("/home/u/proj"));
                }
                assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
                let text = std::fs::read_to_string(&real).unwrap();
                assert!(text.contains("keep"), "{text}");
                assert!(text.contains("amber hook") || text.contains("hasTrustDialogAccepted"), "{text}");
                let now = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
                assert_eq!(now, mode, "{name}: {now:o}");
            }
            assert_eq!(std::fs::read_dir(&dotfiles).unwrap().count(), 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn global_hook_creates_a_private_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let config = dir.path().join(".claude").join("settings.json");
        add_global_hook_in(&config, "/x/amber hook");
        assert_eq!(std::fs::metadata(&config).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn trust_cwd_missing_config_is_a_noop() {
        let dir = tempdir().unwrap();
        let config = dir.path().join("absent.json");
        trust_cwd_in(&config, Path::new("/x")); // must not panic or create
        assert!(!config.exists());
    }

    #[test]
    fn global_hook_leaves_array_root_untouched() {
        // settings.json whose root is a JSON array (wrong shape) must be left
        // byte-identical, not clobbered into an object.
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let original = r#"[1,2,3]"#;
        std::fs::write(&config, original).unwrap();
        add_global_hook_in(&config, "/x/amber hook"); // must not panic
        let after = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after, original, "array-root settings.json must be untouched");
    }

    #[test]
    fn global_hook_leaves_array_hooks_untouched() {
        // `"hooks": []` (array instead of object) must be left byte-identical.
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let original = r#"{"theme":"dark","hooks":[]}"#;
        std::fs::write(&config, original).unwrap();
        add_global_hook_in(&config, "/x/amber hook"); // must not panic
        let after = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after, original, "array `hooks` must be untouched");
    }

    #[test]
    fn global_hook_leaves_object_sessionstart_untouched() {
        // `SessionStart` as an object instead of an array must be left as-is.
        let dir = tempdir().unwrap();
        let config = dir.path().join("settings.json");
        let original = r#"{"hooks":{"SessionStart":{"oops":true}}}"#;
        std::fs::write(&config, original).unwrap();
        add_global_hook_in(&config, "/x/amber hook"); // must not panic
        let after = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after, original, "object `SessionStart` must be untouched");
    }

    #[test]
    fn trust_cwd_leaves_string_projects_untouched() {
        // `"projects": "..."` (string instead of object) must be left as-is.
        let dir = tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        let original = r#"{"numStartups":5,"projects":"not-an-object"}"#;
        std::fs::write(&config, original).unwrap();
        trust_cwd_in(&config, Path::new("/home/u/proj")); // must not panic
        let after = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after, original, "string `projects` must be untouched");
    }

    #[test]
    fn trust_cwd_leaves_array_root_untouched() {
        // `.claude.json` whose root is a JSON array is the one shape that truly
        // panics today (serde_json IndexMut on `root["projects"]`). Must be a
        // no-op leaving the file byte-identical.
        let dir = tempdir().unwrap();
        let config = dir.path().join(".claude.json");
        let original = r#"[1,2,3]"#;
        std::fs::write(&config, original).unwrap();
        trust_cwd_in(&config, Path::new("/home/u/proj")); // must not panic
        let after = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after, original, "array-root .claude.json must be untouched");
    }

    #[test]
    fn resolve_returns_none_when_absent() {
        let dir = tempdir().unwrap(); // empty PATH dir, no claude
        let path_env = format!("{}:/bin:/usr/bin", dir.path().display());
        let resolved = resolve_claude_with("sh", false, &[("PATH".to_string(), path_env)]);
        assert!(resolved.is_none());
    }

    #[test]
    fn handoff_accepts_only_canonical_claude_uuids() {
        assert!(is_claude_session_id("91b9f942-914d-4ea0-8c29-cef2c8b3b984"));
        assert!(is_claude_session_id("91B9F942-914D-4EA0-8C29-CEF2C8B3B984"));
        for id in [
            "",
            "latest",
            "../91b9f942-914d-4ea0-8c29-cef2c8b3b984",
            "--continue",
            "91b9f942914d4ea08c29cef2c8b3b984",
            "91b9f942-914d-4ea0-8c29-cef2c8b3b98z",
        ] {
            assert!(!is_claude_session_id(id), "accepted {id:?}");
        }
    }

    #[test]
    fn handoff_argv_is_read_only_and_non_persistent() {
        let id = "91b9f942-914d-4ea0-8c29-cef2c8b3b984";
        assert_eq!(
            handoff_argv(id).unwrap(),
            vec![
                "--print", "--resume", id, "--fork-session",
                "--no-session-persistence", "--safe-mode", "--tools", "",
                "--output-format", "json", HANDOFF_PROMPT,
            ]
        );
    }
}
