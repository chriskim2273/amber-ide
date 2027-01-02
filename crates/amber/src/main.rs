//! `amber` CLI: busybox-style subcommands over the daemon's unix socket
//! (spec §2).

use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use amber::attach;
use amber::claude;
use amber::supervisor;
use amber::transport::{self, LocalStream};
use amber_core::proto::{self, ControlMsg, Decoded, Decoder, Frame, ProviderUsage};
use amber_core::state::StateStore;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "amber", about = "amber session daemon + CLI")]
struct Cli {
    /// With no subcommand, `amber` is the tmux reflex: create a fresh shell
    /// session in the current directory and attach to it.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the daemon (the boot unit runs this).
    Daemon {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Read the machine's free memory from here instead (for tests).
        #[arg(long, hide = true, default_value = "/proc/meminfo")]
        meminfo: PathBuf,
    },
    /// Raw-mode terminal client — the `tmux attach` replacement. Detach with
    /// the prefix key then `d` (default `Ctrl-b`; remap via `AMBER_PREFIX=C-a`,
    /// or disable interception with `--no-prefix`). With no <name>, attaches
    /// the most-recently-updated live session.
    Attach {
        /// Session to attach: a name, or the slot number `amber ls` prints
        /// (stable — it does not change when another session dies). Omit to
        /// attach the newest live session.
        name: Option<String>,
        /// Disable detach-prefix interception; forward stdin fully raw.
        #[arg(long)]
        no_prefix: bool,
        /// Disable the bottom status bar (the terminal title still shows).
        #[arg(long)]
        no_status: bool,
        /// Attach even when already inside an amber session (allow nesting).
        #[arg(long)]
        force: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// List live sessions.
    Ls {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Create a new session.
    Create {
        name: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long, default_value = "shell")]
        kind: String,
        /// Optional friendly title shown by `amber ls` and the app.
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Kill (destroy) a session.
    Kill {
        /// Session to kill: a name, or the slot number `amber ls` prints.
        name: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Freeze an agent session (kill the child to free RAM; the pane stays).
    Freeze {
        /// Session to freeze: a name, or the slot number `amber ls` prints.
        name: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Unfreeze a previously frozen agent session (resume the same conversation).
    Unfreeze {
        /// Session to unfreeze: a name, or the slot number `amber ls` prints.
        name: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Protect a session from automatic suspension and from being paused when
    /// memory runs low. A manual freeze and the pane's memory limit still apply.
    Protect {
        /// Session to protect: a name, or the slot number `amber ls` prints.
        name: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Show or change a pane's hard memory limit. A pane that reaches it loses
    /// its biggest job instead of slowing down the whole machine.
    Limit {
        /// Pane: a name, or the slot number `amber ls` prints.
        name: String,
        /// `12G`, `1536M`, or `default`. Leave out to show the current limit.
        size: Option<String>,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Show what every pane uses, and end single processes.
    Top {
        /// Print one table and exit.
        #[arg(long, conflicts_with = "json")]
        once: bool,
        /// Print one report with all processes and exit.
        #[arg(long)]
        json: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Clear a session's automatic-suspend protection.
    Unprotect {
        /// Session to unprotect: a name, or the slot number `amber ls` prints.
        name: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Rename a session (spec §2). Because a pane's workspace/tab is encoded in
    /// its session name, this is also how a pane moves between tabs. A shell is
    /// renamed in place (same child); a claude session is respawned under the
    /// new name and resumes the same conversation.
    Rename {
        from: String,
        to: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Set or clear a session's friendly title without renaming its identity.
    #[command(name = "title", visible_alias = "set-title")]
    Title {
        /// Session name or stable slot number from `amber ls`.
        name: String,
        /// New title. Omit with --clear to remove the title.
        title: Option<String>,
        /// Clear the current friendly title.
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Serve the mobile web UI for live sessions on 127.0.0.1 (spec
    /// `2026-07-19-amber-web-mobile-design.md`). A long-lived daemon CLIENT —
    /// it never binds another interface; reach it from a phone by fronting it
    /// with `tailscale serve`.
    Web {
        /// Port on 127.0.0.1.
        #[arg(long, default_value_t = 7717)]
        port: u16,
        /// Rotate the web token, invalidating existing QR links.
        #[arg(long)]
        new_token: bool,
        /// Print the tokenised URL and exit (does not serve).
        #[arg(long)]
        print_url: bool,
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Supervise an agent session inside its pty (spawned by the daemon as the
    /// agent session's child process; not meant to be run directly by users).
    Run {
        name: String,
        /// Which agent to supervise: `claude` (default), `grok`, `codex`,
        /// `opencode`, `hermes`, `pi`, or `muse`. Passed by the daemon rather than read from the store,
        /// which the spawn races.
        #[arg(long, default_value = "claude")]
        kind: String,
        #[arg(long, hide = true, value_parser = parse_slot)]
        slot: Option<u32>,
    },
    #[command(name = "__cgroup-exec", hide = true)]
    CgroupExec {
        #[arg(long, value_parser = parse_slot)]
        slot: u32,
        #[arg(long)]
        role: CgroupRoleArg,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Session hook target invoked by claude/codex/opencode/hermes/pi; records the
    /// session id from stdin (`AMBER_SESSION`/`AMBER_STATE_DIR` env, spec §6.2).
    Hook,
    /// Print a read-only Claude-session handoff for the current Codex session.
    Handoff {
        /// Claude Code session UUID.
        session_id: String,
    },
    /// Diagnostics + lifecycle helpers.
    Ctl {
        #[command(subcommand)]
        action: CtlAction,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum CgroupRoleArg {
    Supervisor,
    Workload,
}

impl From<CgroupRoleArg> for amber::cgroup::CgroupRole {
    fn from(role: CgroupRoleArg) -> Self {
        match role {
            CgroupRoleArg::Supervisor => Self::Supervisor,
            CgroupRoleArg::Workload => Self::Workload,
        }
    }
}

fn parse_slot(value: &str) -> Result<u32, String> {
    value
        .parse::<u32>()
        .ok()
        .filter(|slot| *slot > 0)
        .ok_or_else(|| "slot must be at least 1".to_string())
}

#[derive(Subcommand)]
enum CtlAction {
    /// Resolve agent binaries (claude, grok, codex, opencode, hermes, pi, muse) via your
    /// login shell and record them in config (the distribution-safe path —
    /// never the daemon's own PATH; spec §8).
    Doctor {
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Report each agent provider's plan quota (5h window and weekly).
    Usage {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Report whether the daemon is reachable and how many sessions it holds.
    Status {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// View or change amber's aggregate memory budget — the soft ceiling the
    /// guardian enforces by parking agent panes under real pressure. Changes
    /// persist to config and take effect immediately (no restart). A single
    /// pane's own limit is `amber limit`.
    ///
    /// The budget cannot exceed systemd's limit on `amber.service`
    /// (`MemoryMax`, 85% of RAM as shipped); pass --systemd to raise that too.
    Budget {
        /// New budget: `20G`, `1536M`, a bare MiB count like `20480`, or
        /// `auto` (half of physical RAM, capped by the service). Omit to
        /// view the current state.
        set: Option<String>,
        /// ALSO raise `amber.service`'s `MemoryMax` when it is below the
        /// budget, and remove a `MemoryHigh` set by an older version, live +
        /// persistently (`systemctl --user set-property`). Without it, a
        /// budget above the existing cap is silently clamped to the cap.
        #[arg(long)]
        systemd: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Report detailed per-session memory (explicit, read-only, cached
    /// 10 s by the daemon). Requires a B1-capable daemon; an older daemon
    /// is reported as unsupported instead of silently returning nothing.
    /// `--summary` (default) prints totals; `--details` also prints one
    /// row per session; `--json` prints the wire report.
    Memory {
        #[arg(long, conflicts_with = "details")]
        summary: bool,
        #[arg(long)]
        details: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Resume every pane that was paused for lack of memory. Works without the
    /// daemon, so it helps when that is what went wrong.
    ThawAll,
    /// Ask the running daemon to flush a snapshot to the state store now.
    SnapshotNow {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Ensure or inspect the resident Electron browser host used by Pi tools.
    BrowserHost {
        #[command(subcommand)]
        action: BrowserHostAction,
        /// Override the state root (primarily for isolated validation).
        #[arg(long, global = true)]
        root: Option<PathBuf>,
        /// Override the readiness socket (primarily for isolated validation).
        #[arg(long, global = true)]
        socket: Option<PathBuf>,
        /// Emit machine-readable JSON for status.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Control the `amber web` browser/mobile server: service lifecycle, the
    /// phone URL, tailscale mapping, and live status. `--json` is the contract
    /// the desktop app consumes; the human output is for people only.
    Web {
        #[command(subcommand)]
        action: WebAction,
        // `global = true` so these may follow the leaf subcommand
        // (`ctl web status --json`), which is how a human and the app both
        // type it. Without it clap rejects the flag as unexpected.
        /// Port the service listens on (must match the installed unit).
        #[arg(long, default_value_t = 7717, global = true)]
        port: u16,
        /// Emit machine-readable JSON.
        #[arg(long, global = true)]
        json: bool,
        #[arg(long, global = true)]
        root: Option<PathBuf>,
    },
    /// Control the `amber-router` local OpenAI-compatible proxy: service
    /// lifecycle, slot listing, and live status. `--json` is the contract the
    /// desktop app consumes.
    Router {
        #[command(subcommand)]
        action: RouterAction,
        /// Port the service listens on (must match the installed unit).
        #[arg(long, default_value_t = amber::routerctl::DEFAULT_PORT, global = true)]
        port: u16,
        /// Emit machine-readable JSON.
        #[arg(long, global = true)]
        json: bool,
        #[arg(long, global = true)]
        root: Option<PathBuf>,
    },
    /// Build + install the amber binary and boot unit (systemd user unit on
    /// Linux, launchd agent on macOS) by running the repo's install script.
    Install {
        /// Resolve and print what would run, without running it.
        #[arg(long)]
        dry_run: bool,
        /// Also install the `amber web` boot unit (mobile web UI on
        /// 127.0.0.1:7717). Opt-in: it opens a local port.
        #[arg(long)]
        web: bool,
    },
    /// Symmetric to `install`: stop + disable + remove the boot unit (systemd
    /// user unit on Linux, launchd agent on macOS). Keeps the installed binary
    /// and the state store by default; opt into removing them with the flags.
    /// Idempotent — running it twice is not an error.
    Uninstall {
        /// Resolve and print what would run, without running it.
        #[arg(long)]
        dry_run: bool,
        /// Also remove the installed binary copy (`~/.local/bin/amber`).
        #[arg(long)]
        purge_binary: bool,
        /// Also remove the state store (sessions snapshot); destroys history.
        #[arg(long)]
        purge_state: bool,
        /// Also remove the `amber web` boot unit.
        #[arg(long)]
        web: bool,
    },
    #[command(hide = true)]
    InstallCodexSkill,
    #[command(hide = true)]
    PurgeCodexSkill,
    /// Install or repair Amber's global Pi session-id extension.
    InstallPiExtension,
}

fn resolve_socket(explicit: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    explicit.map_or_else(amber::platform::socket_name, Ok)
}

#[derive(clap::Subcommand, Debug)]
enum BrowserHostAction {
    /// Start the registered host if necessary and wait for readiness.
    Ensure,
    /// Report registration, inhibit and readiness state.
    Status,
    /// Clear the durable explicit-stop inhibit. Does not start the app.
    Enable,
}

#[derive(clap::Subcommand, Debug)]
enum WebAction {
    /// Report unit state, tailscale state, URL and connected clients.
    Status,
    Start,
    Stop,
    Restart,
    /// Install + enable the boot unit (opt-in: it opens a local port), then
    /// map it with `tailscale serve`.
    Enable,
    /// Stop + disable the boot unit. Leaves the tailscale mapping alone.
    Disable,
    /// Print the tokenised phone URL.
    Url,
    /// Regenerate the token, invalidating every existing link and cookie.
    RotateToken,
}

#[derive(Subcommand, Clone, Debug)]
enum RouterAction {
    /// Report unit state, port, slots (keys masked) and live key health.
    Status,
    Start,
    Stop,
    Restart,
    /// Install + enable the boot unit.
    Enable,
    /// Stop + disable the boot unit.
    Disable,
    /// Print the loopback base URL agents should point at.
    Url,
    /// Regenerate the inbound token. Restarts the service to invalidate it.
    RotateToken,
    /// Write amber's own provider entry into Pi's models.json.
    InstallPiProvider,
    /// Print the slot list as JSON, keys masked.
    Slots,
    /// Replace the slot list from a JSON document on stdin.
    ///
    /// The app calls this instead of talking to the admin API itself, so the
    /// router's bearer token never enters the desktop process or an IPC trace.
    SetSlots,
    /// Print one slot's plaintext API key. Deliberate user gesture only.
    Key { name: String },
    /// Rewrite a prompt via the router's `auto` alias. Reads
    /// `{"prompt": "..."}` on stdin, prints `{"text": "..."}`.
    ///
    /// The app calls this instead of talking to `/v1/chat/completions`
    /// itself, so the router's Bearer token never enters the desktop
    /// process or an IPC trace.
    Complete,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        return run_new(&resolve_socket(None)?);
    };
    match command {
        Command::Daemon { root, socket, meminfo } => amber::daemon_main(root, socket, meminfo),
        Command::Attach { name, no_prefix, no_status, force, socket } => {
            run_attach(&resolve_socket(socket)?, name, no_prefix, no_status, force)
        }
        Command::Ls { socket } => run_ls(&resolve_socket(socket)?),
        Command::Create { name, cwd, kind, title, socket } => {
            run_create(&resolve_socket(socket)?, &name, &cwd, &kind, title.as_deref())
        }
        Command::Kill { name, socket } => run_kill(&resolve_socket(socket)?, &name),
        Command::Freeze { name, socket } => run_suspend(&resolve_socket(socket)?, &name, true),
        Command::Unfreeze { name, socket } => run_suspend(&resolve_socket(socket)?, &name, false),
        Command::Protect { name, socket } => run_protect(&resolve_socket(socket)?, &name, true),
        Command::Limit { name, size, socket } => {
            run_limit(&resolve_socket(socket)?, &name, size.as_deref())
        }
        Command::Top { once, json, socket } => run_top(&resolve_socket(socket)?, once, json),
        Command::Unprotect { name, socket } => run_protect(&resolve_socket(socket)?, &name, false),
        Command::Rename { from, to, socket } => {
            run_rename(&resolve_socket(socket)?, &from, &to)
        }
        Command::Title { name, title, clear, socket } => {
            run_title(&resolve_socket(socket)?, &name, title.as_deref(), clear)
        }
        Command::Web { port, new_token, print_url, root, socket } => {
            run_web(root, socket, port, new_token, print_url)
        }
        Command::Run { name, kind, slot } => run_supervisor(&name, &kind, slot),
        Command::CgroupExec { slot, role, command } => {
            Ok(amber::cgroup::exec_current_into(slot, role.into(), command)?)
        }
        Command::Hook => run_hook(),
        Command::Handoff { session_id } => run_handoff(&session_id),
        Command::Ctl { action } => match action {
            CtlAction::Doctor { root } => run_doctor(root),
            CtlAction::Status { socket } => run_status(&resolve_socket(socket)?),
            CtlAction::Usage { json, socket } => run_usage(json, &resolve_socket(socket)?),
            CtlAction::Budget { set, systemd, socket } => {
                run_budget(set.as_deref(), systemd, &resolve_socket(socket)?)
            }
            CtlAction::Memory { summary: _, details, json, socket } => {
                run_memory(details, json, &resolve_socket(socket)?)
            }
            CtlAction::ThawAll => run_thaw_all(),
            CtlAction::SnapshotNow { socket } => run_snapshot_now(&resolve_socket(socket)?),
            CtlAction::Install { dry_run, web } => run_install(dry_run, web),
            CtlAction::Uninstall { dry_run, purge_binary, purge_state, web } => {
                run_uninstall(dry_run, purge_binary, purge_state, web)
            }
            CtlAction::BrowserHost { action, root, socket, json } => {
                run_ctl_browser_host(action, root, socket, json)
            }
            CtlAction::Web { action, port, json, root } => {
                run_ctl_web(action, port, json, root)
            }
            CtlAction::Router { action, port, json, root } => {
                run_ctl_router(action, port, json, root)
            }
            CtlAction::InstallCodexSkill => run_install_codex_skill(),
            CtlAction::PurgeCodexSkill => run_purge_codex_skill(),
            CtlAction::InstallPiExtension => run_install_pi_extension(),
        },
    }
}

fn run_thaw_all() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let group = show_service(&["ControlGroup"])?.remove(0);
        let thawed = amber::cgroup::thaw_service(Path::new("/sys/fs/cgroup"), &group)?;
        println!("thawed {thawed} pane(s)");
    }
    #[cfg(not(target_os = "linux"))]
    println!("nothing to thaw on this system");
    Ok(())
}

/// Resolve the agent binaries via the login shell and persist their paths in
/// config, so the daemon (whose own PATH is stripped) always finds them. Fixes
/// the exact class of bug that motivated this rearchitecture.
fn run_doctor(root: Option<PathBuf>) -> anyhow::Result<()> {
    let root = amber::platform::resolve_state_root(root)?;
    std::fs::create_dir_all(&root)?;
    let store = StateStore::new(&root);
    // Asked first: saving the settings below drops the key when nobody chose it.
    let old_soft_limit = store.sets_unused_soft_limit();
    let unusable_settings = store.unusable_memory_settings();

    // grok/codex/opencode/hermes/pi/muse are optional: a machine with only claude installed is
    // a working amber, so a missing optional agent is reported but never fails
    // the doctor.
    if let Some(path) = amber::muse::resolve_muse() {
        let mut cfg = store.load_config()?;
        cfg.muse_path = Some(path.clone());
        store.save_config(&cfg)?;
        println!("muse:   {} (recorded in config)", path.display());
    } else {
        println!("muse:   not found via your login shell (muse panes will fall back to a shell)");
    }
    if let Some(path) = amber::grok::resolve_grok() {
        let mut cfg = store.load_config()?;
        cfg.grok_path = Some(path.clone());
        store.save_config(&cfg)?;
        println!("grok:   {} (recorded in config)", path.display());
    } else {
        println!("grok:   not found via your login shell (grok panes will fall back to a shell)");
    }
    if let Some(path) = amber::codex::resolve_codex() {
        let mut cfg = store.load_config()?;
        cfg.codex_path = Some(path.clone());
        store.save_config(&cfg)?;
        println!("codex:  {} (recorded in config)", path.display());
    } else {
        println!("codex:  not found via your login shell (codex panes will fall back to a shell)");
    }
    print_codex_hook_diagnostic();
    if let Some(path) = amber::opencode::resolve_opencode() {
        let mut cfg = store.load_config()?;
        cfg.opencode_path = Some(path.clone());
        store.save_config(&cfg)?;
        println!("opencode: {} (recorded in config)", path.display());
    } else {
        println!("opencode: not found via your login shell (opencode panes will fall back to a shell)");
    }
    if let Some(path) = amber::hermes::resolve_hermes() {
        let mut cfg = store.load_config()?;
        cfg.hermes_path = Some(path.clone());
        store.save_config(&cfg)?;
        amber::hermes::ensure_global_hermes_plugin(&path);
        println!("hermes: {} (recorded in config)", path.display());
    } else {
        println!("hermes: not found via your login shell (hermes panes will fall back to a shell)");
    }
    if let Some(path) = amber::pi::resolve_pi() {
        let mut cfg = store.load_config()?;
        cfg.pi_path = Some(path.clone());
        store.save_config(&cfg)?;
        println!("pi:     {} (recorded in config)", path.display());
    } else {
        println!("pi:     not found via your login shell (pi panes will fall back to a shell)");
    }

    print_snapshot_health(&store, &root, None);
    for line in unusable_settings {
        println!("config: {line}");
    }
    for line in memory_doctor_lines(
        old_soft_limit,
        &store.load_config()?.memory,
        amber::procinfo::total_memory_kb(),
        service_controls_memory(),
    ) {
        println!("{line}");
    }

    match claude::resolve_claude() {
        Some(path) => {
            let mut cfg = store.load_config()?;
            cfg.claude_path = Some(path.clone());
            store.save_config(&cfg)?;
            println!("claude: {} (recorded in config)", path.display());
            Ok(())
        }
        None => {
            println!("claude: NOT FOUND via your login shell — install it or add it to PATH");
            std::process::exit(1);
        }
    }
}

fn memory_doctor_lines(
    old_soft_limit: bool,
    memory: &amber_core::state::MemoryConfig,
    physical_kb: Option<u64>,
    service: Result<(), String>,
) -> Vec<String> {
    let limit = if !memory.pane_limit {
        Err("switched off with pane_limit = false".to_string())
    } else {
        service.and_then(|()| {
            amber::pane_limit::configured_pane_max_kb(memory, physical_kb)
                .ok_or_else(|| "cannot read how much memory this machine has".to_string())
        })
    };
    let mut lines = Vec::new();
    if old_soft_limit {
        lines.push("session_high_mb is no longer used; panes now have a hard limit (amber limit)".into());
    }
    lines.push(match limit {
        Ok(kb) => format!("pane limits: {} default", amber::pane_limit::format_memory(kb)),
        Err(reason) => format!("pane limits: unavailable ({reason})"),
    });
    lines
}

/// Whether Amber may set memory limits below its own service.
#[cfg(target_os = "linux")]
fn service_controls_memory() -> Result<(), String> {
    let group = show_service(&["ControlGroup"]).map_err(|e| e.to_string())?.remove(0);
    if group.is_empty() {
        return Err("amber.service is not running".into());
    }
    let controllers = Path::new("/sys/fs/cgroup")
        .join(group.trim_start_matches('/'))
        .join("cgroup.controllers");
    match std::fs::read_to_string(controllers) {
        Ok(names) if names.split_whitespace().any(|name| name == "memory") => Ok(()),
        _ => Err("amber.service needs Delegate=cpu memory".into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn service_controls_memory() -> Result<(), String> {
    Err("Linux only".into())
}

/// Properties of `amber.service` as systemd prints them, in the order asked.
#[cfg(target_os = "linux")]
fn show_service(properties: &[&str]) -> anyhow::Result<Vec<String>> {
    let output = std::process::Command::new("systemctl")
        .args(["--user", "show", "amber.service"])
        .args(properties.iter().flat_map(|property| ["-p", property]))
        .output()
        .map_err(|e| anyhow::anyhow!("could not run systemctl: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("systemctl: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(properties
        .iter()
        .map(|property| {
            let value = text.lines().find_map(|line| line.strip_prefix(property)?.strip_prefix('='));
            value.unwrap_or_default().to_string()
        })
        .collect())
}

/// Read-only Codex hook diagnostic for doctor: classifies the hooks file
/// without installing, creating parent/lock/temp files, following a
/// symlinked hooks file, or printing its contents, the hook command, or any
/// credentials. Advisory only — it never changes the doctor's exit status.
fn print_codex_hook_diagnostic() {
    match amber::codex::hooks_path() {
        Some(path) => {
            // The exact command this binary would install; when the exe
            // cannot be resolved (an outage), any amber hook still counts.
            let expected = amber::manager::resolve_command_exe()
                .ok()
                .map(|exe| amber::manager::hook_command(&exe));
            let diagnostic =
                amber::codex::diagnose_global_codex_hook_in(&path, expected.as_deref());
            println!("{}", codex_hook_diagnostic_line(&path, diagnostic));
        }
        None => println!("codex-hook: ⚠ could not locate the Codex hooks file"),
    }
}

fn codex_hook_diagnostic_line(path: &Path, diagnostic: amber::codex::HookDiagnostic) -> String {
    match diagnostic {
        amber::codex::HookDiagnostic::Present => {
            format!("codex-hook: {} ({})", diagnostic.summary(), path.display())
        }
        _ => format!(
            "codex-hook: ⚠ {} ({})",
            diagnostic.summary(),
            path.display()
        ),
    }
}

fn codex_skill_home() -> anyhow::Result<PathBuf> {
    amber::platform::user_home()
        .ok_or_else(|| anyhow::anyhow!("amber ctl: HOME or USERPROFILE must be set and non-empty"))
}

fn codex_skill_conflict_warning() {
    eprintln!(
        "amber: ~/.agents/skills/claude-handoff exists but is not Amber-owned; leaving it unchanged"
    );
}

fn run_install_codex_skill() -> anyhow::Result<()> {
    let home = codex_skill_home()?;
    let file = amber::codex_skill::skill_file(&home);
    match amber::codex_skill::install(&home)? {
        amber::codex_skill::InstallOutcome::Installed => println!("installed {}", file.display()),
        amber::codex_skill::InstallOutcome::Updated => println!("updated {}", file.display()),
        amber::codex_skill::InstallOutcome::Conflict => codex_skill_conflict_warning(),
    }
    Ok(())
}

fn run_purge_codex_skill() -> anyhow::Result<()> {
    let home = codex_skill_home()?;
    let file = amber::codex_skill::skill_file(&home);
    match amber::codex_skill::remove(&home)? {
        amber::codex_skill::RemoveOutcome::Removed => println!("removed {}", file.display()),
        amber::codex_skill::RemoveOutcome::Missing => {}
        amber::codex_skill::RemoveOutcome::Conflict => codex_skill_conflict_warning(),
    }
    Ok(())
}

fn run_install_pi_extension() -> anyhow::Result<()> {
    let path = amber::pi::install_global_pi_extension()?;
    println!("installed {}", path.display());
    Ok(())
}

/// Report snapshot health from `snapshot-health.json`: current failures
/// (outstanding errors, last-pass failures, stale records/health) separate
/// from history (counters since daemon start). Advisory only. `live` names
/// come from the daemon (status); without them the stored/on-disk flavour
/// is labelled as such — it never proves a running daemon is healthy.
fn print_snapshot_health(store: &StateStore, root: &Path, live: Option<&[String]>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let tmp = scan_state_temps(root, now);
    for line in snapshot_health_lines(store, root, live, now, volume_space(root), &tmp) {
        println!("{line}");
    }
}

fn snapshot_health_lines(
    store: &StateStore,
    root: &Path,
    live: Option<&[String]>,
    now: u64,
    volume: Option<(u64, Option<u64>)>,
    tmp: &StateTmpStats,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let advisory = if live.is_some() {
        "live session names from the daemon; counters from the on-disk advisory file"
    } else {
        "stored session records; on-disk advisory only — may not reflect a running daemon"
    };
    let Some(health) = store.read_snapshot_health() else {
        lines.push("snapshot: no snapshot has completed yet (no readable snapshot-health.json)".into());
        lines.push(format!("snapshot: ({advisory})"));
        push_volume_tmp_lines(&mut lines, volume, tmp);
        if let Some(line) = low_space_guidance(volume, tmp) { lines.push(line); }
        lines.push("snapshot: next: once the daemon is running, `amber ctl snapshot-now` records the first health file".into());
        return lines;
    };
    let interval = store.load_config().map(|cfg| cfg.snapshot_interval_secs).unwrap_or(10);
    let threshold = interval.saturating_mul(3).saturating_add(5);
    let names: Vec<String> = match live {
        Some(names) => names.to_vec(),
        None => store.list_sessions().map(|m| m.into_iter().map(|meta| meta.name).collect()).unwrap_or_default(),
    };
    // Offline with no stored list: fall back to last-known names in health.
    let shown: Vec<String> = if names.is_empty() {
        let mut known: Vec<String> = health.sessions.keys().chain(health.components.keys()).cloned().collect();
        known.sort(); known.dedup(); known
    } else { names.clone() };
    let stale = health.stale_sessions(&shown, now, threshold);
    let health_age = (health.updated > 0).then(|| now.saturating_sub(health.updated));
    let health_stale = health_age.is_none_or(|age| age > threshold);
    let failing: Vec<String> = shown.iter().filter(|n| health.components.get(n.as_str()).and_then(|c| c.error.as_deref()).is_some()).cloned().collect();
    let last_failed: Vec<String> = shown.iter().filter(|n| health.last_pass_failed_sessions.contains(n)).cloned().collect();
    let current_problem = !failing.is_empty() || !last_failed.is_empty() || !stale.is_empty() || health_stale;
    let last_capture = shown.iter().filter_map(|n| health.sessions.get(n)).max();
    if current_problem {
        let headline = if health_stale {
            format!("snapshot: ⚠ on-disk snapshot health is stale (updated {} ago) — last-known state, not live proof", health_age.map(fmt_age).as_deref().unwrap_or("unknown"))
        } else if !failing.is_empty() {
            format!("snapshot: ⚠ currently failing to persist: {}", failing.join(", "))
        } else if !stale.is_empty() {
            format!("snapshot: ⚠ stale record(s) for: {}", stale.join(", "))
        } else {
            format!("snapshot: ⚠ last snapshot pass failed for: {}", last_failed.join(", "))
        };
        lines.push(headline);
    } else if shown.is_empty() {
        lines.push("snapshot: no sessions to check".into());
    } else {
        lines.push(format!("snapshot: all {} session record(s) fresh (last successful capture {})", shown.len(), clock_age(now, last_capture.copied().unwrap_or(0))));
    }
    lines.push(format!("snapshot: ({advisory})"));
    if health.failures > 0 || health.health_write_failures > 0 {
        let pass = if health.last_pass_failed_sessions.is_empty() { "last pass clean — past failures only, no action needed unless they recur" } else { "last pass still failing (see current failures above)" };
        lines.push(format!("snapshot: history: {} session write failure(s), {} health-write failure(s) since daemon start (on-disk counters; {pass})", health.failures, health.health_write_failures));
    }
    let mut flagged: Vec<&String> = shown.iter().filter(|n| stale.contains(n) || failing.contains(n) || last_failed.contains(n)).collect();
    flagged.sort();
    for name in flagged { lines.push(component_line(&health, name, now, root)); }
    push_volume_tmp_lines(&mut lines, volume, tmp);
    if current_problem {
        if !failing.is_empty() || !stale.is_empty() || !last_failed.is_empty() {
            if let Some(line) = low_space_guidance(volume, tmp) { lines.push(line); }
            lines.push("snapshot: next: run `amber ctl snapshot-now`, then re-run `amber ctl doctor`; if it still fails, note the failing component above and check the daemon logs".into());
        }
        if health_stale && live.is_some() {
            lines.push("snapshot: next: the daemon is up but its health file is not updating — check state-volume permissions/space and recent daemon logs".into());
        } else if health_stale {
            lines.push("snapshot: next: start the daemon (snapshots resume automatically) so fresh health is recorded".into());
        }
    }
    lines
}

/// Per-session detail for a flagged session. Component clocks stamp their
/// last *write*, so a verified-unchanged component reads "never" yet may be
/// durable; a missing entry reads "unknown".
fn component_line(health: &amber_core::state::SnapshotHealth, name: &str, now: u64, root: &Path) -> String {
    let session = clock_age(now, health.sessions.get(name).copied().unwrap_or(0));
    let Some(comp) = health.components.get(name) else {
        return format!("snapshot:   {name}: last full capture {session}; components unknown (no component record)");
    };
    let mut line = format!("snapshot:   {name}: last full capture {session}; metadata {}, history {}, recording {}", clock_age(now, comp.metadata), clock_age(now, comp.history), clock_age(now, comp.recording));
    if let Some(error) = &comp.error {
        let failing = failing_components(error);
        let label = if failing.is_empty() { "unknown".to_string() } else { failing.join(", ") };
        line.push_str(&format!(" — error: {} (failing: {label})", sanitize_error(error, root)));
    }
    line
}

fn failing_components(error: &str) -> Vec<String> {
    error
        .split(';')
        .filter_map(|part| {
            let label = part.trim().split(": ").next()?.trim();
            matches!(label, "metadata" | "recording" | "history")
                .then(|| label.to_string())
        })
        .collect()
}

/// Error text as shown to the user: one line, state-root paths masked,
/// length-capped. Contents and other paths in daemon errors must not leak.
fn sanitize_error(error: &str, root: &Path) -> String {
    let first = error.lines().next().unwrap_or_default();
    let root_str = root.display().to_string();
    let cleaned = if root_str.is_empty() {
        first.to_string()
    } else {
        first.replace(&root_str, "<state>")
    };
    let mut out: String = cleaned.chars().take(160).collect();
    if cleaned.chars().count() > 160 {
        out.push('…');
    }
    out
}

fn push_volume_tmp_lines(lines: &mut Vec<String>, volume: Option<(u64, Option<u64>)>, tmp: &StateTmpStats) {
    match volume {
        Some((avail, inodes)) => {
            let inode_text = inodes.map(|free| format!(" ({free} inodes free)")).unwrap_or_default();
            lines.push(format!("snapshot: volume: {} available{inode_text}", fmt_bytes(avail)));
        }
        None => lines.push("snapshot: volume: free space unavailable on this platform".into()),
    }
    if tmp.count > 0 {
        lines.push(format!("snapshot: leftover temp files: {} ({}; <1h: {}, 1-24h: {}, >24h: {}) — never deleted here{}", tmp.count, fmt_bytes(tmp.bytes), tmp.young, tmp.day, tmp.old, if tmp.truncated { " (scan capped)" } else { "" }));
    }
}

fn low_space_guidance(volume: Option<(u64, Option<u64>)>, tmp: &StateTmpStats) -> Option<String> {
    let (avail, _) = volume?;
    (avail < tmp.state_bytes || avail < 16 * 1024 * 1024).then(|| format!("snapshot: next: free space on the state volume first (only {} available vs ~{} of existing state files) — writes cannot succeed until then", fmt_bytes(avail), fmt_bytes(tmp.state_bytes)))
}

#[derive(Debug, Default)]
struct StateTmpStats {
    count: u64,
    bytes: u64,
    young: u64,
    day: u64,
    old: u64,
    /// Total bytes of regular files under the state root (depth-bounded):
    /// a rough proxy for what the next full snapshot needs to rewrite.
    state_bytes: u64,
    truncated: bool,
}

/// Aggregate leftover `*.tmp` files by count/bytes/age band, plus total
/// state bytes. Read-only; symlinks are never followed.
fn scan_state_temps(root: &Path, now: u64) -> StateTmpStats {
    let mut stats = StateTmpStats::default();
    let mut stack: Vec<(PathBuf, u32)> = vec![(root.to_path_buf(), 0)];
    let mut visited: u64 = 0;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 50_000 {
                stats.truncated = true;
                return stats;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if depth < 4 {
                    stack.push((entry.path(), depth + 1));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            stats.state_bytes = stats.state_bytes.saturating_add(meta.len());
            if entry.file_name().to_string_lossy().ends_with(".tmp") {
                stats.count += 1;
                stats.bytes = stats.bytes.saturating_add(meta.len());
                let age = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| now.saturating_sub(d.as_secs())).unwrap_or(0);
                match age {
                    0..=3_599 => stats.young += 1,
                    3_600..=86_399 => stats.day += 1,
                    _ => stats.old += 1,
                }
            }
        }
    }
    stats
}

/// Free bytes (and free inodes where the platform reports them) on the
/// state volume. `None` where unsupported or the query fails — callers
/// render that as unavailable, never as zero.
#[cfg(unix)]
fn volume_space(path: &Path) -> Option<(u64, Option<u64>)> {
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    let block = st.f_frsize as u64;
    #[cfg(not(target_os = "linux"))]
    let block = st.f_bsize as u64;
    #[cfg(target_os = "linux")]
    let inodes = Some(st.f_favail as u64);
    #[cfg(not(target_os = "linux"))]
    let inodes: Option<u64> = None;
    Some(((st.f_bavail as u64).saturating_mul(block), inodes))
}

#[cfg(not(unix))]
fn volume_space(_path: &Path) -> Option<(u64, Option<u64>)> {
    None
}

fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn clock_age(now: u64, clock: u64) -> String {
    if clock == 0 {
        "never".to_string()
    } else {
        format!("{} ago", fmt_age(now.saturating_sub(clock)))
    }
}

fn fmt_bytes(bytes: u64) -> String {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Print (and consume) `last-crash-report.json` if the last boot found the
/// previous shutdown unclean and lost sessions restoring. Best-effort: a
/// missing/corrupt report is silently skipped, never fatal to `status`.
fn print_crash_report() {
    let Ok(root) = amber::platform::state_root() else {
        return;
    };
    let path = root.join("last-crash-report.json");
    let Ok(body) = std::fs::read_to_string(&path) else { return };
    let _ = std::fs::remove_file(&path);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else { return };
    let lost = v["lost_sessions"].as_array().map(|a| a.len()).unwrap_or(0);
    if lost == 0 {
        return;
    }
    println!("⚠ last daemon start followed an unclean shutdown — {lost} session(s) lost:");
    if let Some(names) = v["lost_sessions"].as_array() {
        for name in names {
            if let Some(s) = name.as_str() {
                println!("    {s}");
            }
        }
    }
}

const DAEMON_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn read_daemon_reply_chunk(
    stream: &mut LocalStream,
    buf: &mut [u8],
    deadline: std::time::Instant,
) -> anyhow::Result<usize> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        anyhow::bail!("timed out waiting for the daemon's reply");
    }
    match stream.read_with_timeout(buf, remaining) {
        Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.kind() == std::io::ErrorKind::TimedOut =>
        {
            anyhow::bail!("timed out waiting for the daemon's reply")
        }
        result => Ok(result?),
    }
}

/// Connect to the daemon and report liveness + session count.
/// "in 4h 12m" / "in 6d" / "" when unknown.
fn until(resets_at: Option<i64>, now: i64) -> String {
    let Some(at) = resets_at else {
        return String::new();
    };
    let secs = at - now;
    if secs <= 0 {
        return String::new();
    }
    if secs >= 86_400 {
        format!("in {}d", secs / 86_400)
    } else {
        format!("in {}h {}m", secs / 3_600, (secs % 3_600) / 60)
    }
}

/// Human table. Remaining is the headline — it is the number the user asked
/// for. A non-`ok` provider prints its reason; it never prints a number, and
/// neither does a stale window (the one it measured no longer exists).
fn format_usage(rows: &[ProviderUsage], now: i64) -> String {
    let mut out = String::new();
    for row in rows {
        let plan = row
            .plan
            .as_deref()
            .map(|p| format!(" · {p}"))
            .unwrap_or_default();
        if row.state != "ok" {
            let why = row.detail.as_deref().unwrap_or(row.state.as_str());
            out.push_str(&format!("{}{plan}: {why}\n", row.provider));
            continue;
        }
        out.push_str(&format!("{}{plan}\n", row.provider));
        for g in &row.gauges {
            if g.stale {
                out.push_str(&format!(
                    "  {:<12} window rolled — reopen {}\n",
                    g.label, row.provider
                ));
                continue;
            }
            let left = (100.0 - g.percent).clamp(0.0, 100.0);
            out.push_str(&format!(
                "  {:<12} {left:.0}% left   {}\n",
                g.label,
                until(g.resets_at, now)
            ));
        }
    }
    out
}

/// Ask the daemon for its cached quota snapshot and print it.
fn run_usage(json: bool, socket: &Path) -> anyhow::Result<()> {
    let mut stream = transport::connect(socket)
        .map_err(|e| anyhow::anyhow!("daemon unreachable at {}: {e}", socket.display()))?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::GetUsage)))?;
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    let rows = loop {
        match decoder.next_frame()? {
            Some(Frame::Control(ControlMsg::Usage { providers })) => break providers,
            // An older daemon does not know GetUsage and replies Error.
            Some(Frame::Control(ControlMsg::Error { msg })) => anyhow::bail!("{msg}"),
            Some(_) => continue,
            None => {
                // A daemon that predates `GetUsage` does not reply at all: its
                // decoder rejects the unknown variant and the connection's
                // forward-compat path log-and-skips it (verified live against
                // the running 2026-08 daemon). So SILENCE, not an `Error`, is
                // the old-daemon signal, and the timeout has to say so — the
                // bare "timed out" reads as a broken daemon.
                let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline).map_err(|e| {
                    anyhow::anyhow!(
                        "{e}\nthis daemon predates usage reporting — restart it \
                         (`systemctl --user restart amber`, or the app's \
                         \"Restart amber daemon\")"
                    )
                })?;
                if n == 0 {
                    anyhow::bail!(
                        "daemon closed the connection before replying \
                         (restart it to pick up usage support)"
                    );
                }
                decoder.feed(&buf[..n]);
            }
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print!("{}", format_usage(&rows, amber::usage::now_secs()));
    }
    Ok(())
}

fn run_status(socket: &Path) -> anyhow::Result<()> {
    match transport::connect(socket) {
        Ok(mut stream) => {
            stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions)))?;
            let mut decoder = Decoder::new();
            let mut buf = [0u8; 8192];
            let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
            loop {
                if let Some(Frame::Control(ControlMsg::SessionList { names })) =
                    decoder.next_frame()?
                {
                    println!("daemon: up ({}) — {} session(s)", socket.display(), names.len());
                    if let Ok(root) = amber::platform::state_root() {
                        print_snapshot_health(&StateStore::new(&root), &root, Some(&names));
                    }
                    print_crash_report();
                    return Ok(());
                }
                let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
                if n == 0 {
                    anyhow::bail!("daemon closed the connection before replying");
                }
                decoder.feed(&buf[..n]);
            }
        }
        Err(_) => {
            println!("daemon: unreachable at {}", socket.display());
            // Offline triage: last-known on-disk health, labelled advisory
            // inside — never presented as live daemon health.
            if let Ok(root) = amber::platform::state_root() {
                print_snapshot_health(&StateStore::new(&root), &root, None);
            }
            print_crash_report();
            std::process::exit(1);
        }
    }
}

/// Locate the repo's `infra/daemon/install.sh`: walk up from the running
/// binary (covers `target/{debug,release}/amber` in a checkout) and from this
/// crate's manifest dir (covers `cargo run` / test builds).
fn find_install_script() -> Option<PathBuf> {
    let mut starts: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        starts.push(exe);
    }
    starts.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    for start in starts {
        for dir in start.ancestors() {
            let candidate = dir.join("infra/daemon/install.sh");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `ctl install`: thin wrapper over `infra/daemon/install.sh` (which builds
/// the release binary, installs it, and enables the boot unit).
fn run_install(dry_run: bool, web: bool) -> anyhow::Result<()> {
    let Some(script) = find_install_script() else {
        eprintln!(
            "amber ctl install: could not locate infra/daemon/install.sh \
             relative to this binary.\nRun it from a checkout instead:\n\n    \
             bash <amber-repo>/infra/daemon/install.sh\n"
        );
        anyhow::bail!("install script not found");
    };
    let args: Vec<String> = if web {
        vec!["install".to_string(), "--web".to_string()]
    } else {
        Vec::new()
    };
    if dry_run {
        println!("{}", format!("would run: bash {} {}", script.display(), args.join(" ")).trim_end());
        return Ok(());
    }
    let status = std::process::Command::new("bash").arg(&script).args(&args).status()?;
    if !status.success() {
        anyhow::bail!("install script failed with {status}");
    }
    Ok(())
}

/// `ctl uninstall`: symmetric to `install`, delegating to the same
/// `infra/daemon/install.sh` via its `uninstall` subcommand. Stops + disables +
/// removes the boot unit; `--purge-binary`/`--purge-state` opt into removing
/// the installed binary and the state store (both kept by default).
fn run_uninstall(
    dry_run: bool,
    purge_binary: bool,
    purge_state: bool,
    web: bool,
) -> anyhow::Result<()> {
    let Some(script) = find_install_script() else {
        eprintln!(
            "amber ctl uninstall: could not locate infra/daemon/install.sh \
             relative to this binary.\nRun it from a checkout instead:\n\n    \
             bash <amber-repo>/infra/daemon/install.sh uninstall\n"
        );
        anyhow::bail!("install script not found");
    };
    let mut args: Vec<String> = vec!["uninstall".to_string()];
    if purge_binary {
        args.push("--purge-binary".to_string());
    }
    if purge_state {
        args.push("--purge-state".to_string());
    }
    if web {
        args.push("--web".to_string());
    }
    if dry_run {
        println!("would run: bash {} {}", script.display(), args.join(" "));
        return Ok(());
    }
    let status = std::process::Command::new("bash")
        .arg(&script)
        .args(&args)
        .status()?;
    if !status.success() {
        anyhow::bail!("uninstall script failed with {status}");
    }
    Ok(())
}

/// Ask the daemon for an immediate snapshot and wait for the ack.
fn run_snapshot_now(socket: &Path) -> anyhow::Result<()> {
    let mut stream = transport::connect(socket)
        .map_err(|e| anyhow::anyhow!("daemon unreachable at {}: {e}", socket.display()))?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::Snapshot)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        match decoder.next_frame()? {
            Some(Frame::Control(ControlMsg::SnapshotOk)) => {
                println!("snapshot written");
                return Ok(());
            }
            Some(Frame::Control(ControlMsg::Error { msg })) => {
                anyhow::bail!("snapshot failed: {msg}");
            }
            _ => {}
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// Parse a human budget size into MiB. Binary units: `20G`, `1536M`, `512K`,
/// `1T`, a bare number is MiB, and `auto` clears the override. Pure.
fn parse_size_mb(text: &str) -> anyhow::Result<Option<u64>> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let (digits, unit) = trimmed.split_at(trimmed.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(trimmed.len()));
    let value: u64 = digits
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("bad size {text:?}: expected like 20G, 1536M or auto"))?;
    let mb = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "m" => value,
        "g" => value.checked_mul(1024).ok_or_else(|| anyhow::anyhow!("size too large"))?,
        "t" => value
            .checked_mul(1024 * 1024)
            .ok_or_else(|| anyhow::anyhow!("size too large"))?,
        "k" => (value / 1024).max(if value > 0 { 1 } else { 0 }),
        other => anyhow::bail!("unknown size unit {other:?} in {text:?}"),
    };
    Ok(Some(mb))
}

/// Parse what `amber limit` accepts. `None` means the default limit.
fn parse_pane_limit(text: &str) -> anyhow::Result<Option<u64>> {
    if text.trim().eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    let size = parse_size_mb(text)
        .map_err(|_| anyhow::anyhow!("bad size {text:?}: use a size like 12G or 1536M, or \"default\""))?;
    match size {
        None | Some(0) => {
            anyhow::bail!("use \"default\" to go back to the automatic limit")
        }
        size => Ok(size),
    }
}

fn render_pane_limit(s: &proto::SessionInfo, used_kb: Option<u64>) -> String {
    let label = s.title.as_deref().unwrap_or(&s.name);
    if s.memory_limit_kb == 0 {
        return format!("#{} {label}: limit unavailable", s.slot);
    }
    let origin = if s.memory_limit_custom { "custom" } else { "default" };
    let used = used_kb
        .map(|kb| format!(", using {}", amber::pane_limit::format_memory(kb)))
        .unwrap_or_default();
    format!(
        "#{} {label}: {} ({origin}){used}",
        s.slot,
        amber::pane_limit::format_memory(s.memory_limit_kb)
    )
}

/// What to change on `amber.service` so that a budget of `wanted_mb` fits,
/// given its `MemoryHigh` and `MemoryMax` as systemd prints them. Never lowers
/// the hard limit. A soft limit only stalls the machine, so one that is still
/// there from an older version goes.
#[cfg(any(target_os = "linux", test))]
fn service_cap_changes(high: &str, max: &str, wanted_mb: u64) -> Vec<String> {
    let mut changes = Vec::new();
    if high.parse::<u64>().is_ok() {
        changes.push("MemoryHigh=infinity".to_string());
    }
    if max.parse::<u64>().is_ok_and(|bytes| bytes >> 20 < wanted_mb) {
        changes.push(format!("MemoryMax={}", format_mb_for_systemctl(wanted_mb)));
    }
    changes
}

/// Render MiB the way systemctl accepts sizes (binary units).
#[cfg(any(target_os = "linux", test))]
fn format_mb_for_systemctl(mb: u64) -> String {
    if mb.is_multiple_of(1024 * 1024) && mb > 0 {
        format!("{}T", mb / (1024 * 1024))
    } else if mb.is_multiple_of(1024) && mb > 0 {
        format!("{}G", mb / 1024)
    } else {
        format!("{mb}M")
    }
}

/// The human-readable view both the get path and the set path print.
fn render_budget(
    configured_mb: Option<u64>,
    effective_kb: Option<u64>,
    cgroup_limit_kb: Option<u64>,
    session_high_kb: u64,
    physical_kb: Option<u64>,
) -> String {
    let fmt_gib = |kb: u64| {
        if kb.is_multiple_of(1024 * 1024) && kb > 0 {
            format!("{} GiB", kb / (1024 * 1024))
        } else {
            format!("{} MiB", kb / 1024)
        }
    };
    let mut lines = Vec::new();
    lines.push(match configured_mb {
        Some(mb) => format!("configured budget : {} MiB", mb),
        None => "configured budget : auto (half of physical RAM)".to_string(),
    });
    if let Some(kb) = effective_kb {
        lines.push(format!("effective budget  : {}", fmt_gib(kb)));
    } else {
        lines.push("effective budget  : none — automatic parking disabled".to_string());
    }
    if let Some(kb) = physical_kb {
        lines.push(format!("physical RAM      : {}", fmt_gib(kb)));
    }
    match cgroup_limit_kb {
        Some(kb) => lines.push(format!(
            "service cap       : {} (systemd's limit on amber.service)",
            fmt_gib(kb)
        )),
        None => lines.push("service cap       : none".to_string()),
    }
    lines.push(match session_high_kb {
        0 => "per-pane limit    : off".to_string(),
        kb => format!("per-pane limit    : {}", fmt_gib(kb)),
    });
    if let (Some(effective), Some(limit)) = (effective_kb, cgroup_limit_kb) {
        if effective == limit {
            lines.push(
                "note: the budget is clamped by the service cap; raise it with \
                 `amber ctl budget <size> --systemd`"
                    .to_string(),
            );
        }
    }
    lines.join("\n")
}

fn run_budget(set: Option<&str>, systemd: bool, socket: &Path) -> anyhow::Result<()> {
    // Parse first so a typo never half-applies anything.
    let requested = set.map(parse_size_mb).transpose()?;

    // --systemd moves the OS-level cap FIRST, so the daemon's live re-derive
    // below sees the new limit rather than clamping the ask to the old one.
    if systemd {
        #[cfg(target_os = "linux")]
        {
            let target_mib = match requested {
                Some(Some(mb)) => mb,
                // "auto": the same half-of-physical the daemon derives.
                Some(None) | None => {
                    amber::procinfo::total_memory_kb()
                        .map(|kb| kb / 2 / 1024)
                        .filter(|_| requested.is_some())
                        .ok_or_else(|| {
                            anyhow::anyhow!("--systemd needs a size, or resolvable physical RAM for 'auto'")
                        })?
                }
            };
            let now = show_service(&["MemoryHigh", "MemoryMax"])?;
            let changes = service_cap_changes(&now[0], &now[1], target_mib);
            if changes.is_empty() {
                println!("amber.service already has room for this budget");
            } else {
                let status = std::process::Command::new("systemctl")
                    .args(["--user", "set-property", "amber.service"])
                    .args(&changes)
                    .status()
                    .map_err(|e| anyhow::anyhow!("could not run systemctl: {e}"))?;
                if !status.success() {
                    anyhow::bail!("systemctl set-property failed with {status}");
                }
                println!("amber.service: {} (now and after a restart)", changes.join(", "));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("warning: --systemd has no effect off-Linux");
        }
    }

    // View asks the daemon for its LIVE truth (it knows its real cap); a set
    // goes through the daemon so config persistence, session leaves, and the
    // guardian's budget handle all move together. "auto" is mb=0 on the wire.
    let mut stream = transport::connect(socket)
        .map_err(|e| anyhow::anyhow!("daemon unreachable at {}: {e}", socket.display()))?;
    let request = match set {
        None => ControlMsg::GetMemoryBudget,
        Some(_) => ControlMsg::SetMemoryBudget { mb: requested.and_then(|r| r).unwrap_or(0) },
    };
    stream.write_all(&proto::encode(&Frame::Control(request)))?;

    match read_budget_reply(&mut stream, std::time::Duration::from_secs(5))? {
        ControlMsg::BudgetApplied { mb, effective_budget_kb, cgroup_limit_kb, session_high_kb } => {
            if set.is_some() {
                println!("budget saved; live immediately (no restart)");
            }
            println!(
                "{}",
                render_budget(
                    (mb != 0).then_some(mb),
                    (effective_budget_kb != 0).then_some(effective_budget_kb),
                    (cgroup_limit_kb != 0).then_some(cgroup_limit_kb),
                    session_high_kb,
                    amber::procinfo::total_memory_kb(),
                )
            );
            Ok(())
        }
        ControlMsg::Error { msg } => anyhow::bail!("{msg}"),
        _ => unreachable!("read_budget_reply only yields BudgetApplied/Error"),
    }
}

/// Wait for the BudgetApplied/Error reply to a budget request.
fn read_budget_reply(
    stream: &mut LocalStream,
    timeout: std::time::Duration,
) -> anyhow::Result<ControlMsg> {
    let deadline = std::time::Instant::now() + timeout;
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    loop {
        match decoder.next_frame()? {
            Some(Frame::Control(msg @ ControlMsg::BudgetApplied { .. }))
            | Some(Frame::Control(msg @ ControlMsg::Error { .. })) => return Ok(msg),
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for the daemon's reply — is it older than this command? restart amber and retry");
        }
        match stream.read_with_timeout(&mut buf, remaining) {
            Ok(0) => anyhow::bail!(
                "no reply from the daemon — is it older than this command? restart amber and retry"
            ),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {
                anyhow::bail!("timed out waiting for the daemon's reply — is it older than this command? restart amber and retry")
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// `amber ctl memory`: capability-probe first (B1), then one solicited
/// detailed-memory request on the same connection. A daemon that never
/// answers the probe is a legacy daemon — report that explicitly instead
/// of printing empty/zero numbers.
fn run_memory(details: bool, json: bool, socket: &Path) -> anyhow::Result<()> {
    let mut stream = transport::connect(socket)
        .map_err(|e| anyhow::anyhow!("daemon unreachable at {}: {e}", socket.display()))?;
    let report = fetch_memory_report(
        &mut stream,
        std::time::Duration::from_secs(3),
        std::time::Duration::from_secs(10),
    )?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else if details {
        println!(
            "{}",
            render_memory_details(&report, amber::memory_details::now_ms())
        );
    } else {
        println!(
            "{}",
            render_memory_summary(&report, amber::memory_details::now_ms())
        );
    }
    Ok(())
}

/// Probe-then-fetch over one connection: `GetCapabilities` first; only a
/// reply advertising `memory-details` earns the `GetMemoryDetails` request.
/// Silence (legacy daemon), a reply without the feature, and `Error` all
/// fail explicitly — the CLI never prints invented numbers for them.
fn fetch_memory_report(
    stream: &mut LocalStream,
    probe_timeout: std::time::Duration,
    reply_timeout: std::time::Duration,
) -> anyhow::Result<proto::MemoryDetailsReport> {
    let features = fetch_features(stream, probe_timeout)?;
    if !features.iter().any(|f| f == proto::FEATURE_MEMORY_DETAILS) {
        anyhow::bail!(
            "this daemon does not advertise `{}` (legacy daemon?) — restart amber to use `ctl memory`",
            proto::FEATURE_MEMORY_DETAILS
        );
    }
    stream.write_all(&proto::encode(&Frame::Control(
        ControlMsg::GetMemoryDetails,
    )))?;
    match read_memory_reply(stream, reply_timeout, &["MemoryDetails", "Error"])? {
        ControlMsg::MemoryDetails { report } => Ok(report),
        ControlMsg::Error { msg } => anyhow::bail!("{msg}"),
        other => anyhow::bail!("unexpected reply to memory-details request: {other:?}"),
    }
}

fn fetch_features(
    stream: &mut LocalStream,
    timeout: std::time::Duration,
) -> anyhow::Result<Vec<String>> {
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::GetCapabilities)))?;
    match read_memory_reply(stream, timeout, &["Capabilities", "Error"])? {
        ControlMsg::Capabilities { features } => Ok(features),
        ControlMsg::Error { msg } => anyhow::bail!("daemon refused capability probe: {msg}"),
        other => anyhow::bail!("unexpected reply to capability probe: {other:?}"),
    }
}

/// Read frames until one whose variant `kind` is in `want` (or Error);
/// other frames are skipped. Timeout/EOF is an error the caller maps to
/// the legacy-daemon case — probe replies are solicited, so silence is
/// meaningful, never retried.
fn read_memory_reply(
    stream: &mut LocalStream,
    timeout: std::time::Duration,
    want: &[&str],
) -> anyhow::Result<ControlMsg> {
    fn kind_of(msg: &ControlMsg) -> &'static str {
        match msg {
            ControlMsg::Capabilities { .. } => "Capabilities",
            ControlMsg::MemoryDetails { .. } => "MemoryDetails",
            ControlMsg::Sessions { .. } => "Sessions",
            ControlMsg::Tasks { .. } => "Tasks",
            ControlMsg::Error { .. } => "Error",
            _ => "",
        }
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(Frame::Control(msg)) = decoder.next_frame()? {
            if want.contains(&kind_of(&msg)) {
                return Ok(msg);
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for the daemon's reply — is it older than this command? restart amber and retry");
        }
        match stream.read_with_timeout(&mut buf, remaining) {
            Ok(0) => anyhow::bail!(
                "no reply from the daemon — is it older than this command? restart amber and retry"
            ),
            Ok(n) => decoder.feed(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                anyhow::bail!("timed out waiting for the daemon's reply — is it older than this command? restart amber and retry")
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn fmt_kib(value: Option<u64>) -> String {
    match value {
        Some(kib) if kib.is_multiple_of(1024 * 1024) && kib > 0 => {
            format!("{} GiB", kib / (1024 * 1024))
        }
        Some(kib) => format!("{} MiB", kib / 1024),
        None => "—".to_string(),
    }
}

/// One-line-per-counter totals block shared by summary and details views.
/// Absent counters render `—` (unknown), never 0.
fn memory_totals(report: &proto::MemoryDetailsReport) -> Vec<String> {
    vec![
        format!("source          : {}", report.source),
        format!("current (charged): {}", fmt_kib(report.charged_kib)),
        format!("anon            : {}", fmt_kib(report.anon_kib)),
        format!("file            : {}", fmt_kib(report.file_kib)),
        format!("kernel          : {}", fmt_kib(report.kernel_kib)),
        format!("swap            : {}", fmt_kib(report.swap_kib)),
        format!("rss (fallback)  : {}", fmt_kib(report.rss_kib)),
    ]
}

fn memory_age_ms(report: &proto::MemoryDetailsReport, now_ms: u64) -> u64 {
    now_ms.saturating_sub(report.sampled_at_ms)
}

fn render_memory_summary(report: &proto::MemoryDetailsReport, now_ms: u64) -> String {
    let mut lines = memory_totals(report);
    lines.push(format!(
        "sessions        : {} of {} reported",
        report.sessions.len(),
        report.sessions_total
    ));
    lines.push(format!("sample age      : {} ms", memory_age_ms(report, now_ms)));
    if report.partial {
        lines.push(
            "note: partial sample — some counters/sessions unavailable (see --details)"
                .to_string(),
        );
    }
    if report.source == proto::MEMORY_SOURCE_PROCESS_TREE_RSS {
        lines.push(
            "note: process-tree RSS estimate (no delegated cgroup containment); \
             anon/file/kernel/swap unavailable"
                .to_string(),
        );
    }
    lines.join("\n")
}

fn render_memory_details(report: &proto::MemoryDetailsReport, now_ms: u64) -> String {
    let mut lines = memory_totals(report);
    lines.push(format!(
        "sessions        : {} of {} reported (sample age {} ms)",
        report.sessions.len(),
        report.sessions_total,
        memory_age_ms(report, now_ms)
    ));
    if report.partial {
        lines.push("note: partial sample".to_string());
    }
    lines.push(String::new());
    lines.push(format!(
        "{:<22} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}  source/flags",
        "session", "current", "anon", "file", "kernel", "swap", "rss"
    ));
    for row in &report.sessions {
        let mib = |v: Option<u64>| match v {
            Some(kib) => (kib / 1024).to_string(),
            None => "—".to_string(),
        };
        let flags = if row.partial { "partial" } else { "" };
        lines.push(format!(
            "{:<22} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}  {} {}",
            row.name,
            mib(row.charged_kib),
            mib(row.anon_kib),
            mib(row.file_kib),
            mib(row.kernel_kib),
            mib(row.swap_kib),
            mib(row.rss_kib),
            row.source,
            flags,
        ));
    }
    lines.join("\n")
}

/// Root used by `run`/`hook`: `AMBER_STATE_DIR` if set (the daemon sets it
/// when spawning this binary as a session's supervisor), else the same
/// default the daemon itself uses.
fn supervisor_root() -> anyhow::Result<PathBuf> {
    amber::platform::resolve_state_root(std::env::var_os("AMBER_STATE_DIR").map(PathBuf::from))
}

/// Socket the supervisor reports its run-state to. The daemon passes its actual
/// socket via `AMBER_SOCK` when spawning `amber run`; absent that (a
/// hand-started supervisor), fall back to the same default the daemon derives
/// from the state root.
fn supervisor_socket(root: &Path) -> anyhow::Result<PathBuf> {
    let explicit = std::env::var_os("AMBER_SOCK")
        .filter(|socket| !socket.is_empty())
        .map(PathBuf::from);
    explicit.map_or_else(|| amber::platform::socket_name_for_root(root), Ok)
}

fn run_supervisor(name: &str, kind: &str, slot: Option<u32>) -> anyhow::Result<()> {
    let root = supervisor_root()?;
    let socket = supervisor_socket(&root)?;
    supervisor::run_session(&root, name, &socket, kind, slot)
}

#[derive(serde::Deserialize)]
struct HookInput {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    agent_kind: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    session_file: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[cfg(not(unix))]
    #[serde(default)]
    pid: Option<u32>,
}

/// `SessionStart`/`session_shutdown` hook: legacy agents retain their existing
/// direct JSON recording, while Pi sends an exact file + process identity to
/// the daemon. A hook failure must never crash an agent, so errors are reported
/// to stderr and swallowed (always exit 0).
fn run_hook() -> anyhow::Result<()> {
    let name = std::env::var("AMBER_SESSION").unwrap_or_default();
    // No AMBER_SESSION => a global hook fired outside an amber pane. Nothing to
    // record; exit cleanly.
    if name.is_empty() {
        return Ok(());
    }

    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("amber hook: failed to read stdin: {e}");
        return Ok(());
    }
    let parsed: HookInput = match serde_json::from_str(&input) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("amber hook: invalid hook JSON: {error}");
            return Ok(());
        }
    };

    if parsed.agent_kind.as_deref() == Some("pi") {
        let root = supervisor_root()?;
        let pid = {
            #[cfg(unix)]
            {
                // The hook payload's pid is only informational. The process
                // that actually launched `amber hook` is the OS parent; using
                // getppid prevents a forged JSON field from naming another Pi.
                // SAFETY: getppid has no preconditions and cannot fail.
                unsafe { libc::getppid() as u32 }
            }
            #[cfg(not(unix))]
            {
                parsed.pid.unwrap_or(0)
            }
        };
        let pid_start_time = amber::procinfo::process_start_time(pid).unwrap_or(0);
        let hook = ControlMsg::PiHook {
            name,
            event: parsed.event.unwrap_or_else(|| "start".to_string()),
            session_id: parsed.session_id.unwrap_or_default(),
            session_file: parsed.session_file,
            cwd: parsed.cwd.unwrap_or_default(),
            pid,
            pid_start_time,
        };
        if let Err(error) = report_pi_hook(&root, hook) {
            eprintln!("amber hook: Pi recording rejected: {error}");
        }
        return Ok(());
    }

    // Old Pi extensions (and other agent hooks inside Pi workers) still send
    // untagged JSON. Never let those bypass primary-process validation and
    // overwrite the shared file through the legacy Claude path.
    #[cfg(unix)]
    {
        let parent = unsafe { libc::getppid() as u32 };
        if amber::procinfo::argv0_basename(parent).as_deref() == Some("pi") {
            eprintln!("amber hook: ignored legacy Pi hook; reload the Amber extension");
            return Ok(());
        }
    }
    if amber::pty::started_by_another_agent(
        &amber::procinfo::process_table_lite(),
        std::process::id(),
    ) {
        eprintln!("amber hook: {name} keeps its conversation; this agent was started by another agent");
        return Ok(());
    }
    let root = supervisor_root()?;
    let store = StateStore::new(root.clone());
    if store.read_claude(&name)?.is_some_and(|recording| recording.agent_kind == Some(amber_core::state::SessionKind::Pi)) {
        eprintln!("amber hook: legacy hook cannot replace a validated Pi recording");
        return Ok(());
    }
    match claude::record_session(&store, &name, &input) {
        Ok(()) => {
            // The recording is on disk, but which agent a reboot restores is
            // the daemon's flag, set by its snapshot. Ask it to capture this
            // session NOW and wait for the ack, so a reboot seconds after
            // this hook cannot resurrect the previous agent. Best-effort: a
            // hook must never fail the agent, and an older daemon simply
            // never acks (the periodic snapshot remains its backstop).
            if let Err(e) = report_agent_hook(&root, &name) {
                eprintln!("amber hook: event snapshot not confirmed for {name}: {e}");
            }
        }
        Err(e) => eprintln!("amber hook: failed to record session: {e}"),
    }
    Ok(())
}

/// Send `AgentHook` for `name` and wait until the daemon confirms the
/// per-session snapshot landed (`SnapshotOk`). Bounded: a hook that hangs
/// would hang the agent's startup.
fn report_agent_hook(root: &Path, name: &str) -> anyhow::Result<()> {
    let socket = supervisor_socket(root)?;
    let mut stream = transport::connect(&socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let frame = proto::encode(&Frame::Control(ControlMsg::AgentHook { name: name.to_string() }));
    stream.write_all(&frame)?;
    stream.flush()?;

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 4096];
    loop {
        while let Some(decoded) = decoder.next_decoded()? {
            match decoded {
                Decoded::Frame(Frame::Control(ControlMsg::SnapshotOk)) => return Ok(()),
                Decoded::Frame(Frame::Control(ControlMsg::Error { msg })) => {
                    anyhow::bail!("daemon rejected agent hook: {msg}")
                }
                Decoded::Frame(_) | Decoded::UndecodableControl(_) => {}
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for agent hook acknowledgement");
        }
        let n = stream.read_with_timeout(&mut buf, remaining)?;
        if n == 0 {
            anyhow::bail!("daemon closed agent hook connection");
        }
        decoder.feed(&buf[..n]);
    }
}

/// Send one Pi hook to the daemon and retry only while the just-created
/// supervisor has not entered the manager's live table. No Pi hook ever writes
/// state directly, so daemon ownership and rename/remove serialization remain
/// authoritative.
fn report_pi_hook(root: &Path, hook: ControlMsg) -> anyhow::Result<()> {
    const RETRY_WINDOW: Duration = Duration::from_secs(2);
    const RETRY_DELAY: Duration = Duration::from_millis(25);
    let socket = supervisor_socket(root)?;
    let deadline = std::time::Instant::now() + RETRY_WINDOW;
    loop {
        match try_report_pi_hook(&socket, &hook) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let message = error.to_string();
                if !message.contains("Pi hook session is not registered yet")
                    && !message.contains("timed out")
                    && !message.contains("No such file")
                    && !message.contains("Connection refused")
                {
                    return Err(error);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(error);
                }
                std::thread::sleep(RETRY_DELAY);
            }
        }
    }
}

fn try_report_pi_hook(socket: &Path, hook: &ControlMsg) -> anyhow::Result<()> {
    let mut stream = transport::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let frame = proto::encode(&Frame::Control(hook.clone()));
    stream.write_all(&frame)?;
    stream.flush()?;

    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 4096];
    loop {
        while let Some(decoded) = decoder.next_decoded()? {
            match decoded {
                Decoded::Frame(Frame::Control(ControlMsg::PiHookAck { .. })) => return Ok(()),
                Decoded::Frame(Frame::Control(ControlMsg::Error { msg })) => {
                    anyhow::bail!("daemon rejected Pi hook: {msg}")
                }
                Decoded::Frame(_) | Decoded::UndecodableControl(_) => {}
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for Pi hook acknowledgement");
        }
        let n = stream.read_with_timeout(&mut buf, remaining)?;
        if n == 0 {
            anyhow::bail!("daemon closed Pi hook connection");
        }
        decoder.feed(&buf[..n]);
    }
}

fn run_handoff(session_id: &str) -> anyhow::Result<()> {
    let handoff = claude::create_handoff(session_id)?;
    print!("{handoff}");
    if !handoff.ends_with('\n') {
        println!();
    }
    Ok(())
}

fn browser_host_socket(explicit: Option<PathBuf>) -> PathBuf {
    amber::browser_host_ctl::socket_path(explicit)
}

fn run_ctl_browser_host(
    action: BrowserHostAction,
    root: Option<PathBuf>,
    socket: Option<PathBuf>,
    json: bool,
) -> anyhow::Result<()> {
    let root = amber::platform::resolve_state_root(root)?;
    let socket = browser_host_socket(socket);
    match action {
        BrowserHostAction::Ensure => {
            amber::browser_host_ctl::ensure(&root, &socket, Duration::from_secs(10))?;
            if json {
                println!("{}", serde_json::to_string(&amber::browser_host_ctl::status(&root, &socket))?);
            } else {
                println!("browser host ready");
            }
        }
        BrowserHostAction::Status => {
            let status = amber::browser_host_ctl::status(&root, &socket);
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                println!("browser host: {:?}", status.state);
                if let Some(detail) = status.detail { println!("{detail}"); }
            }
        }
        BrowserHostAction::Enable => {
            amber::browser_host_ctl::enable(&root)?;
            if json { println!("{{\"enabled\":true}}"); } else { println!("browser host auto-start enabled"); }
        }
    }
    Ok(())
}

/// `amber ctl web <action>` — the desktop app's controller surface (spec §9).
///
/// Two rules live here and are load-bearing:
///
/// 1. **The token appears only in `url`.** `status` is polled every few
///    seconds by the Remote access dialog; a token in that payload would sit
///    in renderer memory and every IPC trace continuously. `status` therefore
///    reports `has_token` and a token-FREE url, and the tokenised one is
///    fetched on demand.
/// 2. **`/api/status` gets exactly ONE auth attempt.** `Auth::throttled`
///    buckets by peer IP, and behind `tailscale serve` every peer is
///    127.0.0.1, so a retry loop would burn the 8-failure budget and lock the
///    PHONE out for 60 s.
fn run_ctl_web(
    action: WebAction,
    port: u16,
    json: bool,
    root: Option<PathBuf>,
) -> anyhow::Result<()> {
    #[cfg(windows)]
    if !matches!(&action, WebAction::Status | WebAction::Url) {
        anyhow::bail!(
            "managed amber web lifecycle is not supported on Windows; run `amber web` manually"
        );
    }
    let root = amber::platform::resolve_state_root(root)?;
    std::fs::create_dir_all(&root)?;
    let home = amber::platform::user_home().unwrap_or_else(|| PathBuf::from("."));
    let unit = amber::webctl::unit_path(&home);

    match action {
        WebAction::Url => {
            let token = amber::web::load_or_create_token(&root, false)?;
            println!("{}", login_url(&amber::tailscale::detect(port), port, &token));
            Ok(())
        }
        WebAction::RotateToken => {
            amber::web::load_or_create_token(&root, true)?;
            // Rotation only bites once the server re-reads the file, and live
            // cookie sessions are held in the server's memory — so restarting
            // it IS the invalidation.
            let _ = run_web_argv(&amber::webctl::restart_argv(), &unit);
            if json {
                println!("{}", serde_json::json!({ "ok": true }));
            } else {
                println!("token rotated; every existing link and device is logged out");
            }
            Ok(())
        }
        WebAction::Enable => {
            let bin = std::env::current_exe()?;
            if let Some(parent) = unit.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let body = if cfg!(target_os = "macos") {
                amber::webctl::render_launchd_plist(&bin, port)
            } else {
                amber::webctl::render_systemd_unit(&bin, port)
            };
            std::fs::write(&unit, body)?;
            for a in amber::webctl::enable_argv() {
                run_web_argv(&a, &unit)?;
            }
            // Best effort: the unit is up either way, and the tailscale state
            // is reported by `status` with a named reason.
            let tail_err = amber::tailscale::enable_serve(port).err();
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "unit": unit.display().to_string(),
                        "tailscale_error": tail_err,
                    })
                );
            } else {
                println!("amber web enabled at boot ({})", unit.display());
                if let Some(e) = tail_err {
                    println!("tailscale serve failed: {e}");
                }
            }
            Ok(())
        }
        WebAction::Disable => {
            for a in amber::webctl::disable_argv() {
                let _ = run_web_argv(&a, &unit);
            }
            if json {
                println!("{}", serde_json::json!({ "ok": true }));
            } else {
                println!("amber web disabled");
            }
            Ok(())
        }
        WebAction::Start | WebAction::Stop | WebAction::Restart => {
            let argv = match action {
                WebAction::Start => amber::webctl::start_argv(),
                WebAction::Stop => amber::webctl::stop_argv(),
                _ => amber::webctl::restart_argv(),
            };
            let out = run_web_argv(&argv, &unit)?;
            if json {
                println!("{}", serde_json::json!({ "ok": out.status.success() }));
            } else if !out.status.success() {
                println!("{}", String::from_utf8_lossy(&out.stderr).trim());
            }
            if out.status.success() {
                Ok(())
            } else {
                anyhow::bail!("{} failed", argv.cmd)
            }
        }
        WebAction::Status => {
            #[cfg(windows)]
            let unit_state = "unsupported";
            #[cfg(not(windows))]
            let unit_state = match run_web_argv(&amber::webctl::is_active_argv(), &unit) {
                Ok(o) if o.status.success() => "active",
                Ok(_) => "inactive",
                Err(_) => "unknown",
            };
            let tail = amber::tailscale::detect(port);
            // READ-ONLY: `load_or_create_token` would mint a credential as a
            // side effect of a status query.
            let token = amber::web::load_token(&root);
            let host = tail.host().to_string();
            // NO token in this URL — see rule 1 above.
            let url = public_url(&tail, port);
            let live = token.as_deref().and_then(|t| fetch_web_status(port, t));
            if json {
                let mut out = serde_json::json!({
                    "unit": unit_state,
                    "port": port,
                    "url": url,
                    "has_token": token.is_some(),
                    "tailscale": tail.label(),
                    "host": host,
                    "error": serde_json::Value::Null,
                });
                match live {
                    Some(v) => {
                        for key in ["clients", "sessions", "uptime_secs"] {
                            out[key] = v.get(key).cloned().unwrap_or(serde_json::Value::Null);
                        }
                    }
                    None => {
                        out["error"] = serde_json::Value::String("server unreachable".into());
                    }
                }
                println!("{out}");
            } else {
                println!("unit:      {unit_state}");
                println!("port:      {port}");
                println!("tailscale: {} {}", tail.label(), host);
                println!("url:       {url}  (login url: `amber ctl web url`)");
                match live {
                    Some(v) => println!(
                        "server:    up {}s, {} sessions, {} clients",
                        v.get("uptime_secs").and_then(|x| x.as_u64()).unwrap_or(0),
                        v.get("sessions").and_then(|x| x.as_u64()).unwrap_or(0),
                        v.get("clients").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                    ),
                    None => println!("server:    unreachable"),
                }
            }
            Ok(())
        }
    }
}

/// `amber ctl router …` — the service-control half of the router feature.
///
/// Security shape, same as `run_ctl_web`: the token grants full use of the
/// user's provider credentials, so `status` NEVER carries it (the app polls
/// status; a token there would sit in renderer memory and every IPC trace).
/// `url` prints the token-free base URL; the token is written only into Pi's
/// config, and only as a command that reads the 0600 file at call time.
fn run_ctl_router(
    action: RouterAction,
    port: u16,
    json: bool,
    root: Option<PathBuf>,
) -> anyhow::Result<()> {
    #[cfg(windows)]
    if !matches!(&action, RouterAction::Status | RouterAction::Url) {
        anyhow::bail!(
            "managed amber-router lifecycle is not supported on Windows; run `amber-router serve` manually"
        );
    }
    let root = amber::platform::resolve_state_root(root)?;
    std::fs::create_dir_all(&root)?;
    let home = amber::platform::user_home().unwrap_or_else(|| PathBuf::from("."));
    let unit = amber::routerctl::unit_path(&home);
    let base = format!("http://127.0.0.1:{port}/v1");

    match action {
        RouterAction::Url => {
            println!("{base}");
            Ok(())
        }
        RouterAction::Slots => {
            let token = router_token(&root)?;
            let (status, body) = router_request(port, &token, "GET", "/admin/slots", None)?;
            if status != 200 {
                anyhow::bail!("router returned {status}: {body}");
            }
            println!("{body}");
            Ok(())
        }
        RouterAction::SetSlots => {
            use std::io::Read;
            let mut doc = String::new();
            std::io::stdin().read_to_string(&mut doc)?;
            // Fail fast on malformed input rather than letting the router
            // answer 422 to something the app never meant to send.
            let _: serde_json::Value = serde_json::from_str(&doc)
                .map_err(|e| anyhow::anyhow!("stdin is not valid JSON: {e}"))?;
            let token = router_token(&root)?;
            let (status, body) = router_request(port, &token, "PUT", "/admin/slots", Some(&doc))?;
            if status != 200 {
                anyhow::bail!("{}", extract_error(&body).unwrap_or(body));
            }
            // Slot names are the model ids Pi advertises, so a slot change
            // makes a registered provider entry stale unless we refresh it.
            if !matches!(amber::router_pi::state(&root, port), amber::router_pi::PiState::NoConfig)
            {
                let _ = amber::router_pi::install(&root, port);
            }
            println!("{body}");
            Ok(())
        }
        RouterAction::Key { name } => {
            let token = router_token(&root)?;
            let (status, body) = router_request(
                port,
                &token,
                "GET",
                &format!("/admin/slots/{name}/key"),
                None,
            )?;
            if status != 200 {
                anyhow::bail!("{}", extract_error(&body).unwrap_or(body));
            }
            let key = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("api_key").and_then(|k| k.as_str()).map(str::to_string))
                .unwrap_or_default();
            println!("{key}");
            Ok(())
        }
        RouterAction::Complete => {
            use std::io::Read;
            let mut doc = String::new();
            std::io::stdin().read_to_string(&mut doc)?;
            let prompt = amber::router_ops::parse_enhance_prompt(&doc)
                .map_err(|e| anyhow::anyhow!("{}", e.message))?;
            let text = amber::router_ops::complete_prompt(&root, port, &prompt)
                .map_err(|e| anyhow::anyhow!("{}", e.message))?;
            println!(
                "{}",
                serde_json::json!({ "text": text })
            );
            Ok(())
        }
        RouterAction::RotateToken => {
            amber::web::load_or_create_secret(&root, amber::router_pi::TOKEN_FILE, true)?;
            // The running service holds the OLD token in memory, so the
            // restart IS the invalidation. If it did not happen, say so:
            // silence here leaves a router serving the old token while Pi
            // already reads the new one, and every request 401s with no
            // visible cause.
            let restarted = run_web_argv(&amber::routerctl::restart_argv(), &unit)
                .map(|o| o.status.success())
                .unwrap_or(false);
            if json {
                println!("{}", serde_json::json!({ "ok": true, "restarted": restarted }));
            } else if restarted {
                println!("router token rotated; the service was restarted");
            } else {
                println!(
                    "router token rotated, but the service could not be restarted — a running \
                     router still accepts the OLD token; restart it yourself"
                );
            }
            Ok(())
        }
        RouterAction::InstallPiProvider => {
            let outcome = amber::router_pi::install(&root, port)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "path": outcome.path.display().to_string(),
                        "changed": outcome.changed,
                        "models": outcome.models,
                    })
                );
            } else {
                println!(
                    "{} {} ({} model(s))",
                    if outcome.changed { "wrote" } else { "already current in" },
                    outcome.path.display(),
                    outcome.models.len()
                );
            }
            Ok(())
        }
        RouterAction::Enable => {
            let bin = amber::routerctl::sibling_binary(&std::env::current_exe()?);
            if !bin.exists() {
                anyhow::bail!(
                    "no amber-router binary beside this one at {}; reinstall amber",
                    bin.display()
                );
            }
            if let Some(parent) = unit.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let body = if cfg!(target_os = "macos") {
                amber::routerctl::render_launchd_plist(&bin, port)
            } else {
                amber::routerctl::render_systemd_unit(&bin, port)
            };
            std::fs::write(&unit, body)?;
            for a in amber::routerctl::enable_argv() {
                run_web_argv(&a, &unit)?;
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "ok": true, "unit": unit.display().to_string() })
                );
            } else {
                println!("amber-router enabled at boot ({})", unit.display());
            }
            Ok(())
        }
        RouterAction::Disable => {
            for a in amber::routerctl::disable_argv() {
                let _ = run_web_argv(&a, &unit);
            }
            if json {
                println!("{}", serde_json::json!({ "ok": true }));
            } else {
                println!("amber-router disabled");
            }
            Ok(())
        }
        RouterAction::Start | RouterAction::Stop | RouterAction::Restart => {
            let argv = match action {
                RouterAction::Start => amber::routerctl::start_argv(),
                RouterAction::Stop => amber::routerctl::stop_argv(),
                _ => amber::routerctl::restart_argv(),
            };
            let out = run_web_argv(&argv, &unit)?;
            if json {
                println!("{}", serde_json::json!({ "ok": out.status.success() }));
            } else if !out.status.success() {
                println!("{}", String::from_utf8_lossy(&out.stderr).trim());
            }
            if out.status.success() {
                Ok(())
            } else {
                anyhow::bail!("{} failed", argv.cmd)
            }
        }
        RouterAction::Status => {
            #[cfg(windows)]
            let unit_state = "unsupported";
            #[cfg(not(windows))]
            let unit_state = match run_web_argv(&amber::routerctl::is_active_argv(), &unit) {
                Ok(o) if o.status.success() => "active",
                Ok(_) => "inactive",
                Err(_) => "unknown",
            };
            // READ-ONLY: minting a token as a side effect of a status query is
            // exactly the bug `web::load_token` exists to avoid.
            let token = amber::web::read_secret(&root, amber::router_pi::TOKEN_FILE);
            let live = token.as_deref().and_then(|t| fetch_router_status(port, t));
            let pi = amber::router_pi::state(&root, port);
            if json {
                let mut out = serde_json::json!({
                    "managed": true,
                    "unit": unit_state,
                    "port": port,
                    "url": base,
                    "has_token": token.is_some(),
                    "pi": pi.label(),
                    "error": serde_json::Value::Null,
                });
                match live {
                    Some(v) => {
                        for key in ["uptime_secs", "slots", "keys", "alias", "queue_available"] {
                            out[key] = v.get(key).cloned().unwrap_or(serde_json::Value::Null);
                        }
                    }
                    None => {
                        out["error"] = serde_json::Value::String("router unreachable".into());
                    }
                }
                println!("{out}");
            } else {
                println!("unit:   {unit_state}");
                println!("url:    {base}");
                println!("pi:     {}", pi.label());
                match live {
                    Some(v) => println!(
                        "router: up {}s, {} slot(s), alias `{}`",
                        v.get("uptime_secs").and_then(|x| x.as_u64()).unwrap_or(0),
                        v.get("slots").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                        v.get("alias").and_then(|x| x.as_str()).unwrap_or("auto"),
                    ),
                    None => println!("router: unreachable"),
                }
            }
            Ok(())
        }
    }
}

/// One bearer-authed request to the router's loopback admin surface.
///
/// Hand-rolled over `TcpStream` in the `fetch_web_status` style rather than
/// pulling an HTTP client into `amber`: the router already owns that
/// dependency, and this side speaks to 127.0.0.1 only.
fn router_request(
    port: u16,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> anyhow::Result<(u16, String)> {
    use std::io::{Read, Write};
    let deadline = Duration::from_secs(10);
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| anyhow::anyhow!("router not reachable on 127.0.0.1:{port}: {e}"))?;
    s.set_read_timeout(Some(deadline))?;
    s.set_write_timeout(Some(deadline))?;
    let body = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes())?;
    let mut raw = String::new();
    s.read_to_string(&mut raw)?;
    let status = raw
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed response from the router"))?;
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    Ok((status, body))
}

/// Pull the human-readable message out of the router's JSON error envelope.
fn extract_error(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("error")?
        .get("message")?
        .as_str()
        .map(str::to_string)
}

/// The token, or a message naming what to do about its absence.
fn router_token(root: &Path) -> anyhow::Result<String> {
    amber::web::read_secret(root, amber::router_pi::TOKEN_FILE).ok_or_else(|| {
        anyhow::anyhow!("no router token yet — start the router once (`amber ctl router start`)")
    })
}

/// One bearer-authed GET to the router's loopback admin surface.
///
/// Every failure is `None` ("unreachable"), never a retry: the router throttles
/// nothing, but a status poll that hammers a down service is still noise.
fn fetch_router_status(port: u16, token: &str) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    let deadline = Duration::from_secs(3);
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(deadline)).ok()?;
    s.set_write_timeout(Some(deadline)).ok()?;
    let req = format!(
        "GET /admin/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut body = String::new();
    s.read_to_string(&mut body).ok()?;
    serde_json::from_str(body.split("\r\n\r\n").nth(1)?).ok()
}

/// The address a client should use, WITHOUT the token.
///
/// The tailnet host is claimed ONLY when `tailscale serve` actually proxies
/// THIS port. Live testing caught the alternative: with a tailnet present but
/// mapped to a different port, we happily printed
/// `https://<host>/app` — an address that reaches some other service, or
/// nothing, and sends the user hunting for a server fault that does not exist.
fn public_url(tail: &amber::tailscale::TailState, port: u16) -> String {
    match tail {
        amber::tailscale::TailState::Serving { host } => format!("https://{host}/app"),
        _ => format!("http://127.0.0.1:{port}/app"),
    }
}

/// The login URL: `public_url` plus the token in the FRAGMENT — never a query
/// string, which the server receives and logs.
fn login_url(tail: &amber::tailscale::TailState, port: u16, token: &str) -> String {
    format!("{}#t={token}", public_url(tail, port))
}

/// Run one `webctl::Argv`, substituting the placeholders those pure builders
/// deliberately leave for the caller (`__UNIT__`, `__UID__`).
fn run_web_argv(a: &amber::webctl::Argv, unit: &Path) -> anyhow::Result<std::process::Output> {
    let uid = current_uid();
    let args: Vec<String> = a
        .args
        .iter()
        .map(|s| s.replace("__UNIT__", &unit.display().to_string()).replace("__UID__", &uid))
        .collect();
    Ok(std::process::Command::new(&a.cmd).args(&args).output()?)
}

/// Only the launchd argv needs a uid, and `id -u` is portable to exactly the
/// platform that needs it. Shelling out here keeps the crate free of a libc
/// dependency for one number.
fn current_uid() -> String {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Token -> cookie -> `/api/status`, over plain TCP to 127.0.0.1.
///
/// ONE auth attempt, ever: see `run_ctl_web`'s rule 2. Every failure returns
/// `None` (reported as "server unreachable"), never a retry.
fn fetch_web_status(port: u16, token: &str) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    let deadline = Duration::from_secs(3);

    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(deadline)).ok()?;
    s.set_write_timeout(Some(deadline)).ok()?;
    let req = format!(
        "POST /api/auth HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{token}",
        token.len()
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut head = String::new();
    s.read_to_string(&mut head).ok()?;
    let cookie = head
        .lines()
        .find_map(|l| l.strip_prefix("Set-Cookie: "))
        .and_then(|c| c.split(';').next())?
        .to_string();

    let mut s2 = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    s2.set_read_timeout(Some(deadline)).ok()?;
    s2.set_write_timeout(Some(deadline)).ok()?;
    let req2 = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n\
         Connection: close\r\n\r\n"
    );
    s2.write_all(req2.as_bytes()).ok()?;
    let mut body = String::new();
    s2.read_to_string(&mut body).ok()?;
    let json = body.split("\r\n\r\n").nth(1)?;
    serde_json::from_str(json).ok()
}

/// `amber web`: serve the mobile UI on 127.0.0.1 as a long-lived daemon
/// client. The token lives in the state dir (0600) and rides the URL fragment,
/// which browsers never send to a server (spec §3.3).
fn run_web(
    root: Option<PathBuf>,
    socket: Option<PathBuf>,
    port: u16,
    new_token: bool,
    print_url: bool,
) -> anyhow::Result<()> {
    let (root, socket) = amber::platform::resolve_paths(root, socket)?;
    std::fs::create_dir_all(&root)?;
    let token = amber::web::load_or_create_token(&root, new_token)?;
    let url = format!("http://127.0.0.1:{port}/#t={token}");
    if print_url {
        println!("{url}");
        return Ok(());
    }
    let listener = amber::web::bind(port)?;
    eprintln!("amber web: listening on 127.0.0.1:{port} (daemon {})", socket.display());
    // The tokenized URL is printed ONLY to an interactive terminal. Run as a
    // service (`amber ctl install --web`) stderr goes to the journal / a log
    // file, and the token is long-lived (rotated only by `--new-token`) — the
    // whole point of carrying it in the URL fragment is that it never lands in
    // a log. Same TTY-only discipline as the attach banner.
    if std::io::stderr().is_terminal() {
        eprintln!("amber web: open {url}");
    } else {
        eprintln!("amber web: run `amber web --print-url` in a terminal for the login URL");
    }
    eprintln!("amber web: expose it to your tailnet with: tailscale serve --bg {port}");
    amber::web::serve(listener, socket, root, token)
}

/// `/home/me/proj` → `~/proj`, so the cwd column stays readable. Exact `$HOME`
/// becomes `~`; an unrelated path (or an empty `$HOME`) is left alone.
fn shorten_home(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_string();
    }
    if path == home {
        return "~".to_string();
    }
    match path.strip_prefix(home) {
        Some(rest) if rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// The trailing `(…)` note on an `amber ls` row — shown only when it says
/// something the `kind` column does not. A dead-but-unreaped session still
/// lists (that is what backs the app's "exited · close pane" overlay), so
/// without this a corpse and a live shell print identically.
fn ls_status(s: &proto::SessionInfo) -> String {
    if !s.alive {
        return "  (exited)".to_string();
    }
    let mut notes: Vec<&str> = Vec::new();
    if let Some(state) = &s.run_state {
        if *state != s.kind {
            notes.push(state.as_str());
        }
    }
    if s.paused.is_some() {
        notes.push("paused");
    }
    if s.protected {
        notes.push("protected");
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!("  ({})", notes.join(", "))
    }
}

fn run_ls(socket: &Path) -> anyhow::Result<()> {
    let mut stream = transport::connect(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        if let Some(Frame::Control(ControlMsg::Sessions { mut sessions })) = decoder.next_frame()? {
            // The printed number is the session's STABLE slot (`attach <n>`
            // resolves it directly), so it does not change when another session
            // dies. Listing ORDER stays by name — stable and readable — and the
            // slot column is width-padded to the widest slot.
            sessions.sort_by(|a, b| a.name.cmp(&b.name));
            let home = amber::platform::user_home()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            let w = sessions.iter().map(|s| s.slot).max().unwrap_or(0).to_string().len();
            let nw = sessions.iter().map(|s| s.name.len()).max().unwrap_or(0);
            let cwds: Vec<String> = sessions.iter().map(|s| shorten_home(&s.cwd, &home)).collect();
            let cw = cwds.iter().map(|c| c.len()).max().unwrap_or(0);
            for (s, cwd) in sessions.iter().zip(&cwds) {
                let status = ls_status(s);
                let title = s.title.as_deref().map(|title| format!("  [{title}]")).unwrap_or_default();
                println!(
                    "{:>w$}  {:<nw$}  {:<cw$}  {}{}{}",
                    s.slot,
                    s.name,
                    cwd,
                    s.kind,
                    status,
                    title,
                    w = w,
                    nw = nw,
                    cw = cw
                );
            }
            return Ok(());
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// `amber attach [name|slot]`: resolve the detach prefix (from `--no-prefix` and
/// `AMBER_PREFIX`) and the target session (the newest live one when no name is
/// given), then hand off to the raw-mode client.
fn run_attach(
    socket: &Path,
    name: Option<String>,
    no_prefix: bool,
    no_status: bool,
    force: bool,
) -> anyhow::Result<()> {
    // Refuse to nest inside another amber pane unless forced (--force or
    // AMBER_ALLOW_NEST): two stacked raw streams collide on the detach prefix.
    // An empty AMBER_SESSION is treated as unset.
    let force = force || std::env::var_os("AMBER_ALLOW_NEST").is_some();
    let amber_session = std::env::var("AMBER_SESSION").ok().filter(|s| !s.is_empty());
    if let Some(msg) = attach::nest_refusal(amber_session.as_deref(), force) {
        eprintln!("[amber] {msg}");
        std::process::exit(1);
    }

    let env = std::env::var("AMBER_PREFIX").ok();
    let res = attach::resolve_prefix(no_prefix, env.as_deref());
    if let Some(w) = &res.warning {
        eprintln!("[amber] {w}");
    }

    // Resolve the target session AND its kind in one detailed listing. The bar
    // is shown only for shell sessions: a full-screen TUI session (claude)
    // lives on the alt screen, which the raw client can't observe, so drawing a
    // bar over it would inject escapes into the TUI (and reserving a row is
    // pointless there).
    let (name, is_shell) = resolve_target(socket, name)?;
    let want_bar = !no_status && is_shell;
    attach::attach(socket, &name, res.prefix, want_bar)
}

/// Connect to the daemon, turning a bare ENOENT/ECONNREFUSED into the advice
/// the user actually needs. Every interactive path (attach, bare `amber`) goes
/// through it.
fn connect_daemon(socket: &Path) -> anyhow::Result<LocalStream> {
    transport::connect(socket).map_err(|e| {
        anyhow::anyhow!(
            "cannot reach the amber daemon at {} ({e}) — is it running? \
             start it with `amber daemon` or the systemd/launchd service",
            socket.display()
        )
    })
}

/// `amber` with no subcommand — the tmux reflex. Creates a shell session in the
/// current directory and attaches to it, so the muscle memory of typing `tmux`
/// works. Deliberately NOT "attach the newest session" (that is `amber attach`
/// with no name): bare `tmux` always makes a new one.
///
/// The session is named `s<n>`, outside the app's `amber-<ws>-<tab>-<ord>-<id>`
/// grammar, so it belongs to no workspace and no pane shows it — it is a CLI
/// session. The app's Sessions dialog lists it as `no pane` with an Adopt
/// button, which is the supported way to pull it onto the desktop.
fn run_new(socket: &Path) -> anyhow::Result<()> {
    // Same nesting guard as `attach`: two stacked raw clients fight over the
    // detach prefix, and a shell inside a pane already has a session.
    let force = std::env::var_os("AMBER_ALLOW_NEST").is_some();
    let amber_session = std::env::var("AMBER_SESSION").ok().filter(|s| !s.is_empty());
    if let Some(msg) = attach::nest_refusal(amber_session.as_deref(), force) {
        eprintln!("[amber] {msg}");
        std::process::exit(1);
    }

    let name = attach::next_session_name(&list_session_names(socket)?);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    create_session(socket, &name, &cwd, "shell")?;

    let env = std::env::var("AMBER_PREFIX").ok();
    let res = attach::resolve_prefix(false, env.as_deref());
    if let Some(w) = &res.warning {
        eprintln!("[amber] {w}");
    }
    // Always a shell, so the status bar applies (it is suppressed for the
    // full-screen TUI a claude session runs).
    attach::attach(socket, &name, res.prefix, true)
}

/// Every session name the daemon holds — the pool `next_session_name` avoids.
fn list_session_names(socket: &Path) -> anyhow::Result<Vec<String>> {
    let mut stream = connect_daemon(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        if let Some(Frame::Control(ControlMsg::SessionList { names })) = decoder.next_frame()? {
            return Ok(names);
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// Resolve the attach target and whether it is a shell session. With a name,
/// looks that session up (an unknown name is left for the daemon to reject, and
/// assumed shell); with no name, picks the most-recently-updated live session.
fn resolve_target(socket: &Path, name: Option<String>) -> anyhow::Result<(String, bool)> {
    let mut stream = connect_daemon(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        if let Some(Frame::Control(ControlMsg::Sessions { sessions })) = decoder.next_frame()? {
            return match name {
                // A pure-integer arg is a SLOT — the stable number `amber ls`
                // prints; anything else is a literal session name. amber session
                // names are `amber-…`, never bare integers, so there's no
                // practical ambiguity.
                Some(n) if n.parse::<u32>().is_ok() => {
                    let slot = n.parse::<u32>().unwrap();
                    match attach::pick_by_slot(&sessions, slot) {
                        Some(s) => Ok((s.name.clone(), s.kind == "shell")),
                        None => anyhow::bail!("no session with slot {slot} (see `amber ls`)"),
                    }
                }
                Some(n) => {
                    let is_shell =
                        sessions.iter().find(|s| s.name == n).is_none_or(|s| s.kind == "shell");
                    Ok((n, is_shell))
                }
                None => match attach::pick_newest(&sessions) {
                    Some(s) => Ok((s.name.clone(), s.kind == "shell")),
                    None => anyhow::bail!("no live sessions to attach"),
                },
            };
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// List every session the daemon currently holds (dead-but-unreaped included).
fn list_detailed(socket: &Path) -> anyhow::Result<Vec<amber_core::proto::SessionInfo>> {
    let mut stream = connect_daemon(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        if let Some(Frame::Control(ControlMsg::Sessions { sessions })) = decoder.next_frame()? {
            return Ok(sessions);
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// Resolve `amber title`'s target. Unlike attach/kill/freeze, a title update
/// first honors an exact session name even when it is numeric; only an unknown
/// numeric token falls back to the stable slot namespace.
fn resolve_title_target(
    arg: &str,
    sessions: &[amber_core::proto::SessionInfo],
) -> anyhow::Result<String> {
    if sessions.iter().any(|session| session.name == arg) {
        return Ok(arg.to_string());
    }
    if let Ok(slot) = arg.parse::<u32>() {
        return attach::pick_by_slot(sessions, slot)
            .map(|session| session.name.clone())
            .ok_or_else(|| anyhow::anyhow!("no session with slot {slot} (see `amber ls`)"));
    }
    anyhow::bail!("no such session: {arg}");
}

/// Resolve a CLI name-or-slot against the daemon's current listing. Missing
/// names and missing slots are both errors (see `amber ls`).
fn resolve_existing(socket: &Path, arg: &str) -> anyhow::Result<String> {
    let sessions = list_detailed(socket)?;
    attach::resolve_name_or_slot(arg, &sessions).map_err(|e| anyhow::anyhow!("{e}"))
}

/// `amber kill <name|slot>`: ask the daemon to destroy a session. The daemon
/// sends no reply to Kill (it only broadcasts to watchers), so we confirm
/// removal with a follow-up ListSessions on the same connection — the daemon
/// services frames in order, so the session is already gone by the time it
/// replies. A name or slot the daemon does not currently list is an error.
fn run_kill(socket: &Path, arg: &str) -> anyhow::Result<()> {
    let name = resolve_existing(socket, arg)?;
    let mut stream = transport::connect(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::Kill {
        name: name.clone(),
    })))?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessions)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        if let Some(Frame::Control(ControlMsg::SessionList { names })) = decoder.next_frame()? {
            if names.iter().any(|n| n == &name) {
                anyhow::bail!("kill failed: session {name} still present");
            }
            println!("killed {name}");
            return Ok(());
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// `amber freeze` / `amber unfreeze`: send Suspend/Resume. Success is
/// fire-and-forget (no ack); a failure comes back as `Error` before the
/// follow-up listing. A missing name/slot is refused before we send anything.
fn run_suspend(socket: &Path, arg: &str, freeze: bool) -> anyhow::Result<()> {
    let name = resolve_existing(socket, arg)?;
    let verb = if freeze { "freeze" } else { "unfreeze" };
    let ok = if freeze { "froze" } else { "unfroze" };
    let msg = if freeze {
        ControlMsg::Suspend { name: name.clone() }
    } else {
        ControlMsg::Resume { name: name.clone() }
    };
    let mut stream = transport::connect(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(msg)))?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let mut err = None;
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        while let Some(frame) = decoder.next_frame()? {
            match frame {
                Frame::Control(ControlMsg::Error { msg }) => {
                    err = Some(msg);
                }
                Frame::Control(ControlMsg::Sessions { sessions }) => {
                    if let Some(msg) = err {
                        anyhow::bail!("{verb} failed: {msg}");
                    }
                    if !sessions.iter().any(|s| s.name == name) {
                        anyhow::bail!("no such session: {name}");
                    }
                    println!("{ok} {name}");
                    return Ok(());
                }
                Frame::Control(_) => {}
                _ => {}
            }
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            if let Some(msg) = err {
                anyhow::bail!("{verb} failed: {msg}");
            }
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// `amber protect` / `amber unprotect`: send SetProtected. Success is
/// fire-and-forget (no ack); a failure comes back as `Error` before the
/// follow-up listing. A missing name/slot is refused before we send anything.
fn run_protect(socket: &Path, arg: &str, protect: bool) -> anyhow::Result<()> {
    let name = resolve_existing(socket, arg)?;
    let verb = if protect { "protect" } else { "unprotect" };
    let ok = if protect { "protected" } else { "unprotected" };
    let msg = ControlMsg::SetProtected { name: name.clone(), protected: protect };
    let mut stream = transport::connect(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(msg)))?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let mut err = None;
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        while let Some(frame) = decoder.next_frame()? {
            match frame {
                Frame::Control(ControlMsg::Error { msg }) => {
                    err = Some(msg);
                }
                Frame::Control(ControlMsg::Sessions { sessions }) => {
                    if let Some(msg) = err {
                        anyhow::bail!("{verb} failed: {msg}");
                    }
                    if !sessions.iter().any(|s| s.name == name) {
                        anyhow::bail!("no such session: {name}");
                    }
                    println!("{ok} {name}");
                    return Ok(());
                }
                Frame::Control(_) => {}
                _ => {}
            }
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            if let Some(msg) = err {
                anyhow::bail!("{verb} failed: {msg}");
            }
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

/// `amber limit <pane> [size|default]`. The daemon is asked for its features
/// first: an older one drops the unknown message without a word, and the
/// change would look accepted.
fn run_limit(socket: &Path, arg: &str, size: Option<&str>) -> anyhow::Result<()> {
    let change = size.map(parse_pane_limit).transpose()?;
    let name = resolve_existing(socket, arg)?;
    let mut stream = connect_daemon(socket)?;
    let features = fetch_features(&mut stream, std::time::Duration::from_secs(3))?;
    if !features.iter().any(|f| f == proto::FEATURE_MEMORY_GUARD) {
        anyhow::bail!("this daemon has no pane limits yet. Restart amber to use them");
    }
    if let Some(mb) = change {
        let msg = ControlMsg::SetPaneMemoryLimit { name: name.clone(), mb };
        stream.write_all(&proto::encode(&Frame::Control(msg)))?;
    }
    // Frames are served in order, so a refusal arrives before the listing.
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;
    let sessions = match read_memory_reply(&mut stream, DAEMON_REPLY_TIMEOUT, &["Sessions", "Error"])? {
        ControlMsg::Sessions { sessions } => sessions,
        ControlMsg::Error { msg } => anyhow::bail!("limit not changed: {msg}"),
        other => anyhow::bail!("unexpected reply: {other:?}"),
    };
    let session = sessions
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("no such session: {name}"))?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::GetMemoryDetails)))?;
    let used_kb = match read_memory_reply(&mut stream, DAEMON_REPLY_TIMEOUT, &["MemoryDetails", "Error"]) {
        Ok(ControlMsg::MemoryDetails { report }) => report
            .sessions
            .iter()
            .find(|row| row.name == name)
            .and_then(|row| row.charged_kib.or(row.rss_kib)),
        _ => None,
    };
    println!("{}", render_pane_limit(session, used_kb));
    Ok(())
}

/// `amber top`. Without a terminal it prints one table, like `--once`.
fn run_top(socket: &Path, once: bool, json: bool) -> anyhow::Result<()> {
    let mut stream = connect_daemon(socket)?;
    let features = match fetch_features(&mut stream, std::time::Duration::from_secs(3)) {
        Ok(features) => features,
        // A daemon from before capabilities ignores that question, but not this
        // one. A slow one answers neither, or the first one late.
        Err(_) => {
            stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;
            match read_memory_reply(&mut stream, DAEMON_REPLY_TIMEOUT, &["Capabilities", "Sessions"]) {
                Ok(ControlMsg::Sessions { .. }) => Vec::new(),
                _ => anyhow::bail!("Amber doesn't answer right now. Try again in a moment"),
            }
        }
    };
    if !features.iter().any(|f| f == proto::FEATURE_TASK_MANAGER) {
        anyhow::bail!("this daemon has no task manager yet. Restart amber to use it");
    }
    let mut ask = |open: Vec<String>, history| {
        let request = ControlMsg::GetTasks { request_id: 1, open, history };
        stream.write_all(&proto::encode(&Frame::Control(request)))?;
        match read_memory_reply(&mut stream, DAEMON_REPLY_TIMEOUT, &["Tasks"])? {
            ControlMsg::Tasks { report, .. } => Ok(report),
            other => anyhow::bail!("unexpected reply: {other:?}"),
        }
    };
    let report = ask(Vec::new(), false)?;
    if report.source == amber_core::tasks::TASKS_SOURCE_UNAVAILABLE {
        anyhow::bail!("this system can't list processes");
    }
    if json {
        let all = report.panes.into_iter().map(|pane| pane.name).collect();
        println!("{}", serde_json::to_string_pretty(&ask(all, true)?)?);
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        if !once && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            return amber::top::run(stream);
        }
    }
    let _ = once;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::ListSessionsDetailed)))?;
    let mut view = amber::top::View::default();
    if let ControlMsg::Sessions { sessions } =
        read_memory_reply(&mut stream, DAEMON_REPLY_TIMEOUT, &["Sessions"])?
    {
        view.titles = sessions.into_iter().filter_map(|s| Some((s.name, s.title?))).collect();
    }
    for line in amber::top::table(&report, &view) {
        println!("{}", line.trim_end());
    }
    Ok(())
}

/// `amber rename <from> <to>`: send Rename and surface the daemon's reply. The
/// daemon acks with `Created { name: to }`; a refusal (unknown `from`, a `to`
/// that already exists, an invalid name) comes back as `Error` and exits
/// nonzero.
fn run_rename(socket: &Path, from: &str, to: &str) -> anyhow::Result<()> {
    let mut stream = transport::connect(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::Rename {
        from: from.to_string(),
        to: to.to_string(),
    })))?;

    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + DAEMON_REPLY_TIMEOUT;
    loop {
        match decoder.next_frame()? {
            Some(Frame::Control(ControlMsg::Error { msg })) => {
                anyhow::bail!("rename failed: {msg}");
            }
            // The ack is `Created { name: to }`; any non-error reply counts.
            Some(Frame::Control(_)) => {
                println!("renamed {from} -> {to}");
                return Ok(());
            }
            _ => {}
        }
        let n = read_daemon_reply_chunk(&mut stream, &mut buf, deadline)?;
        if n == 0 {
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

fn run_create(socket: &Path, name: &str, cwd: &Path, kind: &str, title: Option<&str>) -> anyhow::Result<()> {
    println!("created {}", create_session_with_title(socket, name, cwd, kind, title)?);
    Ok(())
}

/// `amber title <name|slot> [title]`: update daemon-owned friendly metadata.
/// The daemon sends a positive TitleSet acknowledgement only after persistence;
/// waiting for that additive ack also gives this CLI a useful error against an
/// older daemon that silently skips the new SetTitle request.
fn run_title(socket: &Path, arg: &str, title: Option<&str>, clear: bool) -> anyhow::Result<()> {
    run_title_with_ack_timeout(socket, arg, title, clear, DAEMON_REPLY_TIMEOUT)
}

fn run_title_with_ack_timeout(
    socket: &Path,
    arg: &str,
    title: Option<&str>,
    clear: bool,
    ack_timeout: Duration,
) -> anyhow::Result<()> {
    if clear && title.is_some() {
        anyhow::bail!("title text and --clear cannot be used together");
    }
    if !clear && title.is_none() {
        anyhow::bail!("provide title text or use --clear");
    }
    let sessions = list_detailed(socket)?;
    let name = resolve_title_target(arg, &sessions)?;
    let requested = if clear { None } else { title };
    let mut stream = connect_daemon(socket)?;
    stream.write_all(&proto::encode(&Frame::Control(ControlMsg::SetTitle {
        name: name.clone(),
        title: requested.map(str::to_string),
    })))?;

    let expected = requested
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + ack_timeout;
    loop {
        while let Some(frame) = decoder.next_frame()? {
            match frame {
                Frame::Control(ControlMsg::Error { msg }) => {
                    anyhow::bail!("title failed: {msg}");
                }
                Frame::Control(ControlMsg::TitleSet { name: ack_name, title: ack_title })
                    if ack_name == name && ack_title == expected =>
                {
                    let shown = ack_title.as_deref().unwrap_or("(none)");
                    println!("titled {name}: {shown}");
                    return Ok(());
                }
                _ => {}
            }
        }
        let n = match read_daemon_reply_chunk(&mut stream, &mut buf, deadline) {
            Ok(n) => n,
            Err(_) => anyhow::bail!(
                "daemon does not support session titles; restart/update amber"
            ),
        };
        if n == 0 {
            anyhow::bail!("daemon does not support session titles; restart/update amber");
        }
        decoder.feed(&buf[..n]);
    }
}

/// Create a session and return the name the daemon acked. Silent, because bare
/// `amber` hands straight off to the raw client — a "created" line would just
/// be scribbled over by the attach decoration.
fn create_session(socket: &Path, name: &str, cwd: &Path, kind: &str) -> anyhow::Result<String> {
    create_session_with_title(socket, name, cwd, kind, None)
}

fn create_session_with_title(
    socket: &Path,
    name: &str,
    cwd: &Path,
    kind: &str,
    title: Option<&str>,
) -> anyhow::Result<String> {
    create_session_with_title_timeout(socket, name, cwd, kind, title, DAEMON_REPLY_TIMEOUT)
}

fn create_session_with_title_timeout(
    socket: &Path,
    name: &str,
    cwd: &Path,
    kind: &str,
    title: Option<&str>,
    reply_timeout: Duration,
) -> anyhow::Result<String> {
    let mut stream = connect_daemon(socket)?;
    let request = Frame::Control(ControlMsg::Create {
        name: name.to_string(),
        cwd: cwd.to_string_lossy().to_string(),
        kind: kind.to_string(),
        title: title.map(str::to_string),
    });
    stream.write_all(&proto::encode(&request))?;

    let expected_title = title
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let title_bearing = title.is_some();
    let mut created = false;
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 8192];
    let deadline = std::time::Instant::now() + reply_timeout;
    loop {
        while let Some(frame) = decoder.next_frame()? {
            match frame {
                Frame::Control(ControlMsg::Created { name: ack_name }) if ack_name == name => {
                    created = true;
                    if !title_bearing {
                        return Ok(ack_name);
                    }
                }
                Frame::Control(ControlMsg::Error { msg }) => {
                    anyhow::bail!("create failed: {msg}");
                }
                Frame::Control(ControlMsg::TitleSet { name: ack_name, title: ack_title })
                    if created && ack_name == name && ack_title == expected_title =>
                {
                    return Ok(name.to_string());
                }
                _ => {}
            }
        }
        let n = match read_daemon_reply_chunk(&mut stream, &mut buf, deadline) {
            Ok(n) => n,
            Err(_) if title_bearing && created => anyhow::bail!(
                "session {name} was created, but daemon does not support session titles; restart/update amber"
            ),
            Err(error) => return Err(error),
        };
        if n == 0 {
            if title_bearing && created {
                anyhow::bail!(
                    "session {name} was created, but daemon does not support session titles; restart/update amber"
                );
            }
            anyhow::bail!("daemon closed the connection before replying");
        }
        decoder.feed(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_reply_read_waits_for_delayed_data() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = dir.path().join("delayed-reply");
        let listener = transport::bind(&endpoint).unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(75));
            stream.write_all(b"x").unwrap();
        });
        let mut stream = transport::connect(&endpoint).unwrap();
        let mut byte = [0_u8; 1];

        let read = read_daemon_reply_chunk(
            &mut stream,
            &mut byte,
            std::time::Instant::now() + DAEMON_REPLY_TIMEOUT,
        )
        .unwrap();

        assert_eq!(read, 1);
        assert_eq!(byte, *b"x");
        server.join().unwrap();
    }

    #[test]
    fn codex_hook_diagnostic_line_warns_redacted_and_present_is_plain() {
        let path = Path::new("/home/user/.codex/hooks.json");
        let present =
            codex_hook_diagnostic_line(path, amber::codex::HookDiagnostic::Present);
        assert!(present.starts_with("codex-hook: SessionStart hook registered"), "{present}");
        assert!(!present.contains('⚠'), "{present}");
        for diagnostic in [
            amber::codex::HookDiagnostic::Missing,
            amber::codex::HookDiagnostic::Invalid,
            amber::codex::HookDiagnostic::Conflict,
            amber::codex::HookDiagnostic::Failed,
        ] {
            let line = codex_hook_diagnostic_line(path, diagnostic);
            assert!(line.starts_with("codex-hook: ⚠ "), "{line}");
            assert!(line.contains("hooks.json"), "{line}");
            assert!(!line.contains("hook\""), "no command/contents leak: {line}");
        }
    }

    #[test]
    fn parses_budget_sizes_in_binary_units() {
        assert_eq!(parse_size_mb("20G").unwrap(), Some(20 * 1024));
        assert_eq!(parse_size_mb("1536M").unwrap(), Some(1536));
        assert_eq!(parse_size_mb("20480").unwrap(), Some(20_480)); // bare = MiB
        assert_eq!(parse_size_mb("512K").unwrap(), Some(1)); // rounds up to 1 MiB
        assert_eq!(parse_size_mb(" 2t ").unwrap(), Some(2 * 1024 * 1024));
        assert_eq!(parse_size_mb("auto").unwrap(), None);
        assert_eq!(parse_size_mb("AUTO").unwrap(), None);
        assert!(parse_size_mb("12X").is_err());
        assert!(parse_size_mb("G").is_err());
        assert!(parse_size_mb("-5G").is_err());
        assert!(parse_size_mb("").is_err());
    }

    fn memory_report_fixture() -> proto::MemoryDetailsReport {
        proto::MemoryDetailsReport {
            source: proto::MEMORY_SOURCE_CGROUP2.to_string(),
            sampled_at_ms: 1_700_000_000_000,
            partial: true,
            sessions_total: 2,
            charged_kib: Some(3072),
            anon_kib: Some(1024),
            file_kib: Some(2048),
            kernel_kib: None,
            swap_kib: Some(0),
            rss_kib: None,
            sessions: vec![proto::MemoryDetail {
                name: "amber-1-1-0-a".to_string(),
                slot: 1,
                incarnation: 7,
                source: proto::MEMORY_SOURCE_CGROUP2.to_string(),
                partial: true,
                charged_kib: Some(3072),
                anon_kib: Some(1024),
                file_kib: Some(2048),
                kernel_kib: None,
                swap_kib: Some(0),
                rss_kib: None,
            }],
        }
    }

    #[test]
    fn memory_summary_shows_source_counters_age_and_partial_flag() {
        let text = render_memory_summary(&memory_report_fixture(), 1_700_000_005_000);
        assert!(text.contains("source          : cgroup2"), "{text}");
        assert!(text.contains("current (charged): 3 MiB"), "{text}");
        assert!(text.contains("anon            : 1 MiB"), "{text}");
        assert!(text.contains("kernel          : —"), "absent counter renders unknown, not 0: {text}");
        assert!(text.contains("swap            : 0 MiB"), "measured zero renders as zero: {text}");
        assert!(text.contains("sessions        : 1 of 2 reported"), "{text}");
        assert!(text.contains("sample age      : 5000 ms"), "{text}");
        assert!(text.contains("partial sample"), "{text}");
    }

    #[test]
    fn memory_details_renders_rows_with_absent_counters() {
        let text = render_memory_details(&memory_report_fixture(), 1_700_000_000_000);
        assert!(text.contains("amber-1-1-0-a"), "{text}");
        assert!(text.contains("cgroup2 partial"), "{text}");
        // Kernel cell is the unknown marker, swap cell the measured zero.
        let row = text.lines().find(|l| l.contains("amber-1-1-0-a")).unwrap();
        assert!(row.contains("—"), "{row}");
        assert!(row.contains(" 0 "), "{row}");
    }

    #[test]
    fn memory_summary_flags_rss_fallback_source() {
        let mut report = memory_report_fixture();
        report.source = proto::MEMORY_SOURCE_PROCESS_TREE_RSS.to_string();
        report.partial = false;
        let text = render_memory_summary(&report, report.sampled_at_ms);
        assert!(text.contains("process-tree RSS estimate"), "{text}");
        assert!(!text.contains("partial sample"), "{text}");
    }

    fn snapshot_text(dir: &Path, health: Option<amber_core::state::SnapshotHealth>, now: u64, live: Option<&[String]>) -> String {
        let store = StateStore::new(dir);
        if let Some(health) = health {
            store.write_snapshot_health(&health).unwrap();
        }
        snapshot_health_lines(&store, dir, live, now, None, &StateTmpStats::default()).join("\n")
    }

    #[test]
    fn snapshot_current_failure_separates_history_and_masks_paths() {
        use amber_core::state::{SessionComponentHealth, SnapshotHealth};
        let dir = tempfile::tempdir().unwrap();
        let now = 1_000_000;
        let root = dir.path().display().to_string();
        let health = SnapshotHealth {
            updated: now - 5,
            failures: 5,
            sessions: [("bad".into(), now - 3_600), ("good".into(), now - 5)].into(),
            components: [("bad".into(), SessionComponentHealth {
                metadata: now - 10,
                history: now - 7_200,
                recording: 0,
                error: Some(format!("history: write failed for {root}/scrollback/bad.bin: No space left on device")),
            })].into(),
            health_write_failures: 2,
            last_pass_failed_sessions: vec!["bad".into()],
        };
        let text = snapshot_text(dir.path(), Some(health), now, Some(&["bad".into(), "good".into()]));
        assert!(text.contains("currently failing to persist: bad"), "{text}");
        assert!(text.contains("history: 5 session write failure(s), 2 health-write"), "{text}");
        assert!(text.contains("bad: last full capture 1h ago; metadata 10s ago, history 2h ago, recording never"), "{text}");
        assert!(text.contains("(failing: history)"), "{text}");
        assert!(!text.contains(&root), "state paths must not leak: {text}");
        assert!(text.contains("<state>/scrollback/bad.bin"), "{text}");
        assert!(text.contains("amber ctl snapshot-now"), "guidance: {text}");
        assert!(!text.contains("all 2 session record(s) fresh"), "{text}");
    }

    #[test]
    fn snapshot_historic_failures_only_read_as_recovered() {
        use amber_core::state::{SessionComponentHealth, SnapshotHealth};
        let dir = tempfile::tempdir().unwrap();
        let now = 1_000_000;
        let health = SnapshotHealth {
            updated: now - 5,
            failures: 3,
            sessions: [("good".into(), now - 5)].into(),
            components: [("good".into(), SessionComponentHealth { metadata: now - 6, history: now - 7, recording: 0, error: None })].into(),
            health_write_failures: 1,
            last_pass_failed_sessions: Vec::new(),
        };
        let text = snapshot_text(dir.path(), Some(health), now, Some(&["good".into()]));
        let headline = text.lines().next().unwrap();
        assert!(headline.contains("all 1 session record(s) fresh"), "{text}");
        assert!(!headline.contains('⚠'), "{text}");
        assert!(text.contains("past failures only"), "{text}");
        assert!(!text.contains("snapshot-now"), "no recovery guidance when only history remains: {text}");
    }

    #[test]
    fn snapshot_legacy_health_is_stale_with_unknown_components() {
        let dir = tempfile::tempdir().unwrap();
        // Pre-component health shape: only updated/failures/sessions parse.
        std::fs::write(dir.path().join("snapshot-health.json"), r#"{"updated":990000,"failures":1,"sessions":{"old":990000}}"#).unwrap();
        let text = snapshot_text(dir.path(), None, 1_000_000, Some(&["old".into(), "ghost".into()]));
        assert!(text.contains("on-disk snapshot health is stale"), "{text}");
        assert!(text.contains("last-known state, not live proof"), "{text}");
        assert!(text.contains("old: last full capture"), "{text}");
        assert!(text.contains("components unknown (no component record)"), "{text}");
        assert!(text.contains("ghost: last full capture never"), "{text}");
    }

    #[test]
    fn snapshot_offline_flavour_is_labelled_advisory() {
        use amber_core::state::SnapshotHealth;
        let dir = tempfile::tempdir().unwrap();
        let now = 1_000_000;
        let health = SnapshotHealth { updated: now - 5, sessions: [("stored1".into(), now - 5)].into(), ..SnapshotHealth::default() };
        // No stored session files: the shown set falls back to health keys.
        let text = snapshot_text(dir.path(), Some(health), now, None);
        assert!(text.contains("on-disk advisory only — may not reflect a running daemon"), "{text}");
        assert!(text.contains("all 1 session record(s) fresh"), "{text}");
    }

    #[test]
    fn snapshot_no_health_file_still_reports_volume_and_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let text = snapshot_text(dir.path(), None, 1_000_000, None);
        assert!(text.contains("no snapshot has completed yet"), "{text}");
        assert!(text.contains("free space unavailable"), "injected None volume renders unavailable, not zero: {text}");
    }

    #[test]
    fn scan_state_temps_aggregates_without_touching_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("sessions")).unwrap();
        let tmp = root.join("a.json.111.1.tmp");
        std::fs::write(&tmp, b"0123456789").unwrap();
        let old_tmp = root.join("sessions/b.bin.222.2.tmp");
        std::fs::write(&old_tmp, vec![b'x'; 2_048]).unwrap();
        std::fs::write(root.join("sessions/keep.json"), vec![b'y'; 100]).unwrap();
        std::fs::write(root.join("notes.txt"), b"1234567").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("sessions/keep.json"), root.join("link.tmp")).unwrap();
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
            let cpath = std::ffi::CString::new(old_tmp.as_os_str().as_encoded_bytes()).unwrap();
            let times = [libc::timespec { tv_sec: now - 90_000, tv_nsec: 0 }, libc::timespec { tv_sec: now - 90_000, tv_nsec: 0 }];
            assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) }, 0);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let stats = scan_state_temps(root, now);
        assert_eq!(stats.count, 2, "{stats:?}");
        assert_eq!(stats.bytes, 2_058, "{stats:?}");
        assert_eq!(stats.state_bytes, 2_165, "{stats:?}");
        assert_eq!(stats.young + stats.day + stats.old, 2, "{stats:?}");
        #[cfg(unix)]
        assert_eq!(stats.old, 1, "{stats:?}");
        assert!(tmp.is_file() && old_tmp.is_file(), "scan must never delete");
    }

    #[cfg(unix)]
    #[test]
    fn volume_space_reads_the_state_volume() {
        let dir = tempfile::tempdir().unwrap();
        let (avail, inodes) = volume_space(dir.path()).expect("tempdir volume must resolve");
        assert!(avail > 0);
        #[cfg(target_os = "linux")]
        assert!(inodes.is_some_and(|free| free > 0));
        assert!(volume_space(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn low_space_guidance_only_fires_when_space_is_tight() {
        let tight = StateTmpStats { state_bytes: 10_000, ..StateTmpStats::default() };
        assert!(low_space_guidance(Some((1_024, None)), &tight).is_some());
        assert!(low_space_guidance(Some((1 << 30, None)), &tight).is_none());
        assert!(low_space_guidance(None, &tight).is_none(), "unknown volume never claims low space");
    }

    #[cfg(unix)]
    #[test]
    fn memory_probe_fetches_only_after_advertising_and_fails_legacy_peers() {
        use std::io::Write as _;
        // Happy path: fake peer asserts the solicited order, then replies.
        let (mut client, mut peer) = amber::transport::test_pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut decoder = Decoder::new();
            let mut buf = [0u8; 8192];
            fn next(
                peer: &mut amber::transport::LocalStream,
                decoder: &mut Decoder,
                buf: &mut [u8; 8192],
            ) -> ControlMsg {
                loop {
                    if let Some(Frame::Control(msg)) = decoder.next_frame().unwrap() {
                        return msg;
                    }
                    let n = peer.read_with_timeout(buf, Duration::from_secs(5)).unwrap();
                    assert!(n > 0, "client vanished");
                    decoder.feed(&buf[..n]);
                }
            }
            assert_eq!(next(&mut peer, &mut decoder, &mut buf), ControlMsg::GetCapabilities);
            peer.write_all(&proto::encode(&Frame::Control(ControlMsg::Capabilities {
                features: vec!["future-thing".into(), proto::FEATURE_MEMORY_DETAILS.into()],
            })))
            .unwrap();
            assert_eq!(
                next(&mut peer, &mut decoder, &mut buf),
                ControlMsg::GetMemoryDetails
            );
            peer.write_all(&proto::encode(&Frame::Control(ControlMsg::MemoryDetails {
                report: memory_report_fixture(),
            })))
            .unwrap();
        });
        let report = fetch_memory_report(
            &mut client,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(report.charged_kib, Some(3072));
        server.join().unwrap();

        // Legacy peer: consumes the probe, never answers -> explicit error.
        let (mut client, mut peer) = amber::transport::test_pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let _ = peer.read_with_timeout(&mut buf, Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(300));
        });
        let error = fetch_memory_report(
            &mut client,
            Duration::from_millis(100),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        server.join().unwrap();

        // Capable probe, feature absent: refused before any data request.
        let (mut client, mut peer) = amber::transport::test_pair().unwrap();
        let server = std::thread::spawn(move || {
            peer.write_all(&proto::encode(&Frame::Control(ControlMsg::Capabilities {
                features: vec!["capabilities".into()],
            })))
            .unwrap();
        });
        let error = fetch_memory_report(
            &mut client,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(error.to_string().contains("does not advertise"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn formats_whole_gibibytes_for_systemctl() {
        assert_eq!(format_mb_for_systemctl(20 * 1024), "20G");
        assert_eq!(format_mb_for_systemctl(1536), "1536M");
        assert_eq!(format_mb_for_systemctl(1024 * 1024), "1T");
    }

    #[test]
    fn pane_limit_sizes_accept_default_but_never_off() {
        assert_eq!(parse_pane_limit("default").unwrap(), None);
        assert_eq!(parse_pane_limit(" Default ").unwrap(), None);
        assert_eq!(parse_pane_limit("12G").unwrap(), Some(12 * 1024));
        assert_eq!(parse_pane_limit("1536M").unwrap(), Some(1536));
        for refused in ["auto", "0", "0G"] {
            let error = parse_pane_limit(refused).unwrap_err().to_string();
            assert!(error.contains("use \"default\""), "{refused}: {error}");
        }
        let error = parse_pane_limit("lots").unwrap_err().to_string();
        assert!(error.contains("12G") && !error.contains("auto"), "{error}");
    }

    #[test]
    fn pane_limit_view_names_the_pane_its_limit_and_its_use() {
        let mut session = info("claude", true, None);
        session.slot = 44;
        session.title = Some("agent-hub".into());
        session.memory_limit_kb = 8 * 1024 * 1024;
        assert_eq!(
            render_pane_limit(&session, Some(1_258_291)),
            "#44 agent-hub: 8.0 GiB (default), using 1.2 GiB"
        );
        assert!(render_pane_limit(&session, Some(12 * 1024)).ends_with("using 12 MiB"));
        session.memory_limit_custom = true;
        session.title = None;
        assert_eq!(render_pane_limit(&session, None), format!("#44 {}: 8.0 GiB (custom)", session.name));
        session.memory_limit_kb = 0;
        assert_eq!(render_pane_limit(&session, None), format!("#44 {}: limit unavailable", session.name));
    }

    #[test]
    fn doctor_reports_the_pane_limit_or_why_there_is_none() {
        const RAM_KB: u64 = 32_620_544;
        let mut memory = amber_core::state::MemoryConfig::default();
        assert_eq!(
            memory_doctor_lines(false, &memory, Some(RAM_KB), Ok(())),
            ["pane limits: 8.0 GiB default"]
        );
        assert_eq!(
            memory_doctor_lines(true, &memory, Some(RAM_KB), Err("amber.service is not running".into())),
            [
                "session_high_mb is no longer used; panes now have a hard limit (amber limit)",
                "pane limits: unavailable (amber.service is not running)",
            ]
        );
        assert_eq!(
            memory_doctor_lines(false, &memory, None, Ok(())),
            ["pane limits: unavailable (cannot read how much memory this machine has)"]
        );
        memory.pane_limit = false;
        assert_eq!(
            memory_doctor_lines(false, &memory, Some(RAM_KB), Err("anything".into())),
            ["pane limits: unavailable (switched off with pane_limit = false)"]
        );
    }

    #[test]
    fn making_room_for_a_budget_raises_the_hard_limit_and_never_sets_a_soft_one() {
        const GIB: u64 = 1 << 30;
        let twenty = 20 * 1024;
        let changes = |high: &str, max: &str| service_cap_changes(high, max, twenty);
        assert_eq!(changes("infinity", &(16 * GIB).to_string()), ["MemoryMax=20G"]);
        // Already enough, or no limit at all: nothing is lowered.
        assert!(changes("infinity", &(26 * GIB).to_string()).is_empty());
        assert!(changes("infinity", "infinity").is_empty());
        // The soft limit older versions set would still hold the budget down.
        assert_eq!(changes(&(16 * GIB).to_string(), "infinity"), ["MemoryHigh=infinity"]);
        assert_eq!(
            changes(&(28 * GIB).to_string(), &(16 * GIB).to_string()),
            ["MemoryHigh=infinity", "MemoryMax=20G"]
        );
    }

    #[test]
    fn budget_view_renders_the_clamp_note_only_when_actually_clamped() {
        let clamped = render_budget(Some(20_480), Some(8_388_608), Some(8_388_608), 4_194_304, Some(33_554_432));
        assert!(clamped.contains("clamped by the service cap"), "{clamped}");
        assert!(clamped.contains("configured budget : 20480 MiB"), "{clamped}");
        assert!(!clamped.contains("MemoryHigh"), "{clamped}");

        let headroom = render_budget(Some(4_096), Some(4_194_304), Some(8_388_608), 4_194_304, None);
        assert!(!headroom.contains("clamped"), "{headroom}");

        let disabled = render_budget(None, None, None, 0, None);
        assert!(disabled.contains("per-pane limit    : off"), "{disabled}");
        assert!(headroom.contains("per-pane limit    : 4 GiB"), "{headroom}");
        assert!(disabled.contains("automatic parking disabled"), "{disabled}");
    }

    #[test]
    fn parses_hidden_cgroup_launcher_without_rewriting_agent_flags() {
        let cli = Cli::try_parse_from([
            "amber",
            "__cgroup-exec",
            "--slot",
            "7",
            "--role",
            "workload",
            "--",
            "/bin/sh",
            "-l",
        ])
        .unwrap();
        let Some(Command::CgroupExec { slot, role, command }) = cli.command else {
            panic!("expected hidden cgroup launcher");
        };
        assert_eq!(slot, 7);
        assert_eq!(role, CgroupRoleArg::Workload);
        assert_eq!(command, [std::ffi::OsString::from("/bin/sh"), std::ffi::OsString::from("-l")]);
    }

    #[test]
    fn hidden_cgroup_launcher_rejects_zero_unknown_role_and_empty_command() {
        assert!(Cli::try_parse_from([
            "amber",
            "__cgroup-exec",
            "--slot",
            "0",
            "--role",
            "workload",
            "--",
            "/bin/sh",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "amber",
            "__cgroup-exec",
            "--slot",
            "7",
            "--role",
            "other",
            "--",
            "/bin/sh",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "amber",
            "__cgroup-exec",
            "--slot",
            "7",
            "--role",
            "supervisor",
        ])
        .is_err());
    }

    #[test]
    fn internal_run_accepts_explicit_slot_and_legacy_invocation() {
        let cli = Cli::try_parse_from([
            "amber", "run", "name", "--kind", "claude", "--slot", "7",
        ])
        .unwrap();
        let Some(Command::Run { name, kind, slot }) = cli.command else {
            panic!("expected internal run command");
        };
        assert_eq!((name.as_str(), kind.as_str(), slot), ("name", "claude", Some(7)));

        let legacy = Cli::try_parse_from(["amber", "run", "name"]).unwrap();
        let Some(Command::Run { slot, .. }) = legacy.command else {
            panic!("expected legacy internal run command");
        };
        assert_eq!(slot, None);
    }

    fn info(kind: &str, alive: bool, run_state: Option<&str>) -> proto::SessionInfo {
        proto::SessionInfo {
            branch: None,
            name: "amber-1-1-0-abc".to_string(),
            cwd: "/home/me/proj".to_string(),
            kind: kind.to_string(),
            alive,
            updated: 0,
            title: None,
            run_state: run_state.map(str::to_string),
            claude_id: None,
            cols: 80,
            rows: 24,
            slot: 1,
            protected: false,
            memory_limit_kb: 0,
            memory_limit_custom: false,
            paused: None,
        }
    }

    #[test]
    fn title_target_prefers_an_exact_numeric_name_before_slot_fallback() {
        let mut numeric_name = info("shell", true, None);
        numeric_name.name = "3".into();
        numeric_name.slot = 9;
        let mut slot_name = info("shell", true, None);
        slot_name.name = "amber-1-1-0-slot".into();
        slot_name.slot = 3;
        let mut fallback_slot = info("shell", true, None);
        fallback_slot.name = "amber-1-1-0-fallback".into();
        fallback_slot.slot = 7;
        let sessions = vec![numeric_name, slot_name, fallback_slot];
        assert_eq!(resolve_title_target("3", &sessions).unwrap(), "3");
        assert_eq!(resolve_title_target("7", &sessions).unwrap(), "amber-1-1-0-fallback");
        assert!(resolve_title_target("missing", &sessions).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn title_cli_rejects_a_daemon_without_the_title_ack() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("legacy.sock");
        let listener = transport::bind(&socket).unwrap();
        let mut listed = info("shell", true, None);
        listed.name = "title-pane".into();
        let server = std::thread::spawn(move || {
            let mut listing = listener.accept().unwrap();
            // Drain the request before closing: unread Unix-socket input can
            // reset the reply, leaving this fixture waiting for a second
            // connection the client will never open.
            let mut header = [0; 4];
            listing.read_exact(&mut header).unwrap();
            let mut request = vec![0; u32::from_be_bytes(header) as usize];
            listing.read_exact(&mut request).unwrap();
            listing
                .write_all(&proto::encode(&Frame::Control(ControlMsg::Sessions {
                    sessions: vec![listed],
                })))
                .unwrap();
            drop(listing);
            let _request = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        let error = run_title_with_ack_timeout(
            &socket,
            "title-pane",
            Some("Build"),
            false,
            Duration::from_millis(50),
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(
            error
                .to_string()
                .contains("daemon does not support session titles; restart/update amber"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn title_bearing_create_cli_rejects_missing_title_ack_after_created() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("legacy-create.sock");
        let listener = transport::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            stream
                .write_all(&proto::encode(&Frame::Control(ControlMsg::Created {
                    name: "created-title".into(),
                })))
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
        });
        let error = create_session_with_title_timeout(
            &socket,
            "created-title",
            Path::new("/tmp"),
            "shell",
            Some("Build"),
            Duration::from_millis(50),
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(error.to_string().contains("session created-title was created"));
        assert!(error
            .to_string()
            .contains("daemon does not support session titles; restart/update amber"));
    }

    #[test]
    fn shorten_home_rewrites_only_real_home_prefixes() {
        assert_eq!(shorten_home("/home/me/proj", "/home/me"), "~/proj");
        assert_eq!(shorten_home("/home/me", "/home/me"), "~");
        // Not a path-component boundary — must not become `~ta/x`.
        assert_eq!(shorten_home("/home/meta/x", "/home/me"), "/home/meta/x");
        assert_eq!(shorten_home("/tmp", "/home/me"), "/tmp");
        assert_eq!(shorten_home("/home/me/proj", ""), "/home/me/proj");
        assert_eq!(
            shorten_home(r"C:\Users\dev\project", r"C:\Users\dev"),
            r"~\project"
        );
    }

    #[test]
    fn ls_status_flags_dead_and_off_kind_run_states() {
        assert_eq!(ls_status(&info("shell", false, None)), "  (exited)");
        // Dead wins: a run_state is stale once the child is gone.
        assert_eq!(ls_status(&info("claude", false, Some("claude"))), "  (exited)");
        assert_eq!(ls_status(&info("shell", true, None)), "");
        // Redundant with the kind column.
        assert_eq!(ls_status(&info("claude", true, Some("claude"))), "");
        assert_eq!(ls_status(&info("claude", true, Some("suspended"))), "  (suspended)");
        assert_eq!(ls_status(&info("grok", true, Some("shell-fallback"))), "  (shell-fallback)");
        let mut guarded = info("claude", true, Some("claude"));
        guarded.protected = true;
        assert_eq!(ls_status(&guarded), "  (protected)");
        let mut guarded_parked = info("claude", true, Some("suspended"));
        guarded_parked.protected = true;
        assert_eq!(ls_status(&guarded_parked), "  (suspended, protected)");
        let mut paused = info("shell", true, None);
        paused.paused = Some(proto::PauseInfo {
            since: 1,
            grew_kb: 1,
            over_ms: 1,
            current_kb: 1,
            biggest: None,
            can_freeze: false,
            auto_resume: true,
        });
        assert_eq!(ls_status(&paused), "  (paused)");
    }

    use amber_core::proto::Gauge;

    fn usage_gauge(label: &str, percent: f64, resets_at: Option<i64>, stale: bool) -> Gauge {
        Gauge {
            kind: "session".into(),
            label: label.into(),
            percent,
            resets_at,
            stale,
        }
    }

    #[test]
    fn format_usage_shows_remaining_and_names_absent_sources() {
        let rows = vec![
            ProviderUsage {
                provider: "claude".into(),
                plan: Some("pro".into()),
                gauges: vec![usage_gauge("5h window", 15.0, Some(3_600), false)],
                updated: 0,
                state: "ok".into(),
                detail: None,
            },
            ProviderUsage {
                provider: "grok".into(),
                plan: None,
                gauges: vec![],
                updated: 0,
                state: "unavailable".into(),
                detail: Some("grok exposes no quota data".into()),
            },
        ];
        let out = format_usage(&rows, 0);
        assert!(out.contains("claude"));
        assert!(out.contains("85% left"), "remaining, not used: {out}");
        assert!(out.contains("1h 0m"), "reset countdown missing: {out}");
        assert!(out.contains("grok exposes no quota data"));
        assert!(
            !out.contains("0%"),
            "an absent source must not render as a number: {out}"
        );
    }

    #[test]
    fn format_usage_renders_a_rolled_window_as_words() {
        let rows = vec![ProviderUsage {
            provider: "codex".into(),
            plan: None,
            gauges: vec![usage_gauge("5h window", 88.0, Some(10), true)],
            updated: 0,
            state: "ok".into(),
            detail: None,
        }];
        let out = format_usage(&rows, 1_000);
        assert!(out.contains("rolled"), "{out}");
        assert!(!out.contains("88"), "a stale number must not be shown: {out}");
    }

    #[test]
    fn format_usage_states_needs_auth_as_an_action() {
        let rows = vec![ProviderUsage {
            provider: "claude".into(),
            plan: None,
            gauges: vec![],
            updated: 0,
            state: "needs-auth".into(),
            detail: Some("claude token expired — run claude to refresh".into()),
        }];
        let out = format_usage(&rows, 0);
        assert!(out.contains("run claude to refresh"), "{out}");
    }
}
