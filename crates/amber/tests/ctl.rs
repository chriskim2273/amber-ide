//! `amber ctl install` wiring: the subcommand must resolve the repo's
//! `infra/daemon/install.sh` (dry-run proves the wiring without touching
//! systemd/launchd), and the script itself must be syntactically valid.

use std::process::Command;

const SKILL_WARNING: &str =
    "amber: ~/.agents/skills/claude-handoff exists but is not Amber-owned; leaving it unchanged";

#[test]
fn ctl_install_dry_run_resolves_the_install_script() {
    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "install", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ctl install --dry-run failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let path = stdout
        .lines()
        .find_map(|l| l.strip_prefix("would run: bash "))
        .unwrap_or_else(|| panic!("no 'would run: bash <script>' line in: {stdout}"));
    assert!(path.ends_with("infra/daemon/install.sh"), "{path}");
    assert!(std::path::Path::new(path).is_file(), "{path} does not exist");
}

#[test]
fn ctl_uninstall_dry_run_resolves_the_install_script() {
    // Symmetric to install: uninstall delegates to the same install.sh, passing
    // an `uninstall` subcommand plus the purge flags. Dry-run proves the arg
    // plumbing without touching systemd/launchd or removing anything.
    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "uninstall", "--dry-run", "--purge-binary", "--purge-state"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ctl uninstall --dry-run failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.starts_with("would run: bash "))
        .unwrap_or_else(|| panic!("no 'would run: bash ...' line in: {stdout}"));
    assert!(line.contains("infra/daemon/install.sh"), "{line}");
    assert!(line.contains(" uninstall"), "{line}");
    assert!(line.contains("--purge-binary"), "{line}");
    assert!(line.contains("--purge-state"), "{line}");
}

#[test]
fn ctl_install_web_flag_reaches_the_install_script() {
    // `--web` opts into the `amber web` boot unit (systemd user unit /
    // launchd agent). Dry-run proves the flag is plumbed through.
    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "install", "--dry-run", "--web"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(" install --web"), "{stdout}");

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "uninstall", "--dry-run", "--web"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("uninstall") && stdout.contains("--web"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn install_script_passes_bash_syntax_check() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../infra/daemon/install.sh");
    let status = Command::new("bash").args(["-n", script]).status().unwrap();
    assert!(status.success(), "bash -n rejected {script}");
}

#[test]
fn linux_web_upgrade_restarts_an_already_running_service() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../infra/daemon/install.sh");
    let text = std::fs::read_to_string(script).unwrap();
    let start = text.find("install_web_linux() {").unwrap();
    let end = text[start..].find("install_web_macos() {").unwrap() + start;
    let body = &text[start..end];

    assert!(body.contains("systemctl --user enable amber-web.service"));
    assert!(body.contains("systemctl --user restart amber-web.service"));
    assert!(
        !body.contains("enable --now amber-web.service"),
        "enable --now leaves an old running amber-web binary resident during upgrade"
    );
}

#[test]
fn codex_skill_maintenance_commands_respect_ownership() {
    let home = tempfile::tempdir().unwrap();
    let amber = env!("CARGO_BIN_EXE_amber");
    let install = Command::new(amber)
        .args(["ctl", "install-codex-skill"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    let file = home.path().join(".agents/skills/claude-handoff/SKILL.md");
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .contains("<!-- amber-owned-skill -->"));

    std::fs::write(&file, "user-owned\n").unwrap();
    let conflict = Command::new(amber)
        .args(["ctl", "purge-codex-skill"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(conflict.status.success());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "user-owned\n");
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("not Amber-owned"));
}

#[test]
fn codex_skill_invalid_utf8_conflict_exits_cleanly() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(".agents/skills/claude-handoff/SKILL.md");
    let bytes = b"user-owned\xff\n";
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, bytes).unwrap();

    let conflict = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "install-codex-skill"])
        .env("HOME", home.path())
        .output()
        .unwrap();

    assert!(conflict.status.success());
    assert_eq!(std::fs::read(file).unwrap(), bytes);
    assert_eq!(
        String::from_utf8_lossy(&conflict.stderr).trim(),
        "amber: ~/.agents/skills/claude-handoff exists but is not Amber-owned; leaving it unchanged"
    );
}

#[test]
fn codex_skill_marker_bearing_invalid_utf8_conflicts_cleanly() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join(".agents/skills/claude-handoff/SKILL.md");
    let bytes = b"<!-- amber-owned-skill -->\n\xff";
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, bytes).unwrap();

    for action in ["install-codex-skill", "purge-codex-skill"] {
        let conflict = Command::new(env!("CARGO_BIN_EXE_amber"))
            .args(["ctl", action])
            .env("HOME", home.path())
            .output()
            .unwrap();

        assert!(conflict.status.success());
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        assert_eq!(
            String::from_utf8_lossy(&conflict.stderr).trim(),
            SKILL_WARNING
        );
    }
}

#[cfg(unix)]
#[test]
fn codex_skill_ancestor_symlink_conflicts_exit_cleanly() {
    use std::os::unix::fs::symlink;

    for action in ["install-codex-skill", "purge-codex-skill"] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let outside = root.path().join("user-owned");
        std::fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        std::fs::write(&sentinel, "unchanged\n").unwrap();
        symlink(&outside, home.join(".agents")).unwrap();

        let out = Command::new(env!("CARGO_BIN_EXE_amber"))
            .args(["ctl", action])
            .env("HOME", &home)
            .output()
            .unwrap();

        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), SKILL_WARNING);
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "unchanged\n");
    }
}

#[test]
fn codex_skill_ancestor_file_conflicts_exit_cleanly() {
    for action in ["install-codex-skill", "purge-codex-skill"] {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".agents");
        std::fs::write(&agents, "user-owned ancestor\n").unwrap();

        let out = Command::new(env!("CARGO_BIN_EXE_amber"))
            .args(["ctl", action])
            .env("HOME", home.path())
            .output()
            .unwrap();

        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), SKILL_WARNING);
        assert_eq!(std::fs::read_to_string(agents).unwrap(), "user-owned ancestor\n");
    }
}

#[cfg(unix)]
#[test]
fn ctl_status_offline_shows_advisory_snapshot_health_and_leftover_temps() {
    // No daemon on the socket: status must still surface last-known on-disk
    // snapshot health, labelled advisory, plus leftover-temp aggregates —
    // without deleting anything or leaking temp names/contents.
    let xdg = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = xdg.path().join("amber-ide");
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let health = format!(
        r#"{{"updated":{},"failures":4,"sessions":{{"amber-1-1-0-a":{}}},"components":{{"amber-1-1-0-a":{{"metadata":{},"history":{},"recording":0,"error":"history: No space left on device (os error 28)"}}}},"health_write_failures":1,"last_pass_failed_sessions":["amber-1-1-0-a"]}}"#,
        now - 5,
        now - 5,
        now - 6,
        now - 3_600
    );
    std::fs::write(root.join("snapshot-health.json"), health).unwrap();
    let tmp = sessions.join("secret-marker.json.999.1.tmp");
    std::fs::write(&tmp, "secret-contents").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "status", "--socket"])
        .arg(xdg.path().join("missing.sock"))
        .env("XDG_STATE_HOME", xdg.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "offline status exits 1");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("daemon: unreachable"), "{stdout}");
    assert!(stdout.contains("currently failing to persist: amber-1-1-0-a"), "{stdout}");
    assert!(stdout.contains("(failing: history)"), "{stdout}");
    assert!(stdout.contains("on-disk advisory only"), "{stdout}");
    assert!(stdout.contains("history: 4 session write failure(s)"), "{stdout}");
    assert!(stdout.contains("leftover temp files: 1"), "{stdout}");
    assert!(stdout.contains("never deleted"), "{stdout}");
    assert!(stdout.contains("volume:") && stdout.contains("available"), "{stdout}");
    assert!(stdout.contains("amber ctl snapshot-now"), "retry guidance: {stdout}");
    assert!(!stdout.contains("secret-marker"), "temp names must not leak: {stdout}");
    assert!(!stdout.contains("secret-contents"), "temp contents must not leak: {stdout}");
    assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "secret-contents", "doctor/status never delete leftovers");
}

#[cfg(unix)]
#[test]
fn ctl_doctor_reports_codex_hook_without_mutating_it() {
    use std::os::unix::fs::symlink;

    // A failing login shell stands in for resolver outages: every agent is
    // "not found", claude's absence still exits 1, but the read-only Codex
    // hook diagnostic must still be printed — without installing anything,
    // following the symlinked hooks file, or leaking its contents.
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let codex_home = home.join(".codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    let target = codex_home.join("real-hooks.json");
    let seed = r#"{"secret":"do-not-print","hooks":{"SessionStart":[]}}"#;
    std::fs::write(&target, seed).unwrap();
    let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
    let hooks = codex_home.join("hooks.json");
    symlink(&target, &hooks).unwrap();
    let state = root.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.toml"),
        "snapshot_interval_secs = 10\nscrollback_bytes = 2048\n[memory]\nsession_high_mb = 12288\npause_below_pct = 300\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "doctor", "--root"])
        .arg(root.path().join("state"))
        .env("HOME", &home)
        .env("SHELL", "/bin/false")
        .env_remove("CODEX_HOME")
        .output()
        .unwrap();
    assert!(!out.status.success(), "missing claude still fails doctor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("codex-hook: ⚠ unsafe or conflicting"),
        "{stdout}"
    );
    assert!(stdout.contains("\nsession_high_mb is no longer used; panes now have a hard limit"), "{stdout}");
    assert!(stdout.contains("\npane limits: "), "{stdout}");
    assert!(stdout.contains("\nconfig: [memory] pause_below_pct = 300 can't be used, using 8\n"), "{stdout}");
    assert!(
        !stdout.contains("do-not-print"),
        "hooks contents must not leak: {stdout}"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), seed);
    assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), modified);
    assert_eq!(std::fs::read_link(&hooks).unwrap(), target);
    assert!(
        !codex_home.join("hooks.json.lock").exists(),
        "doctor must not create the install lock"
    );

    // An invalid (non-symlink) hooks file is reported too, byte-identical.
    std::fs::remove_file(&hooks).unwrap();
    let invalid = br#"{"secret":"do-not-print","hooks":["#.to_vec();
    std::fs::write(&hooks, &invalid).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(["ctl", "doctor", "--root"])
        .arg(root.path().join("state"))
        .env("HOME", &home)
        .env("SHELL", "/bin/false")
        .env_remove("CODEX_HOME")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("codex-hook: ⚠ not a valid Codex hooks object"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("do-not-print"),
        "hooks contents must not leak: {stdout}"
    );
    assert_eq!(std::fs::read(&hooks).unwrap(), invalid);
}
