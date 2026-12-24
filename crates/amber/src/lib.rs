//! amber daemon internals (Slice 0): pty session ownership, and later the
//! socket server + attach client. Kept as a lib so the pieces are testable.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use amber_core::proto::ControlMsg;
use amber_core::state::StateStore;

#[cfg(unix)]
use signal_hook::consts::{SIGINT, SIGTERM};
#[cfg(unix)]
use signal_hook::iterator::Signals;

pub mod attach;
pub mod browser_host_ctl;
pub mod browser_ops;
pub mod capture_queue;
pub mod cgroup;
pub mod claude;
pub mod codex;
pub mod codex_usage;
pub mod codex_skill;
pub mod daemon;
pub mod grok;
pub mod host_pressure;
pub mod headroom;
pub mod hermes;
pub mod input_queue;
pub mod layout_cas;
pub mod layout_file;
pub mod manager;
pub mod memory_details;
pub mod memory_guard;
pub mod memory_guardian;
pub mod memory_history;
pub mod mosaic;
pub mod muse;
pub mod opencode;
pub mod pane_jobs;
pub mod pane_limit;
pub mod pause_guard;
pub mod pi;
pub mod pi_bridge;
pub mod platform;
pub mod proc_facts;
pub mod procinfo;
pub mod pty;
pub mod router_ops;
pub mod router_pi;
pub mod routerctl;
pub mod search;
pub mod supervisor;
pub mod tailscale;
pub mod task_actions;
pub mod task_model;
pub mod tasks;
pub mod top;
pub mod transport;
pub mod usage;
pub mod watchers;
pub mod web;
pub mod webctl;
#[cfg(windows)]
pub mod winlifecycle;

/// Start the long-lived Amber session daemon.
///
/// This shared entry point is used by the CLI and platform-specific daemon
/// binaries. Supplying neither path preserves the CLI's platform defaults.
///
/// `meminfo` tells how much memory the machine has left: `/proc/meminfo`, or a
/// stand-in that is rewritten in place.
pub fn daemon_main(
    root: Option<PathBuf>,
    socket: Option<PathBuf>,
    meminfo: PathBuf,
) -> anyhow::Result<()> {
    let (root, socket_path) = platform::resolve_paths(root, socket)?;
    std::fs::create_dir_all(&root)?;
    #[cfg(unix)]
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Claim the socket BEFORE touching any session state. Two things depend on
    // this ordering:
    //
    //  - A duplicate `amber daemon` must lose here and exit having restored
    //    nothing. When the bind came after `restore()`, the loser first spawned
    //    a second pty, supervisor and agent child for EVERY persisted session,
    //    so two supervisors briefly shared one session's recording file.
    //  - Restore takes seconds (it launches every agent). While the socket is
    //    unbound a client sees no daemon at all, and the supervisors' own
    //    run-state reports have nothing to connect to.
    //
    // Connects made from here until `serve()` queue in the listen backlog, so a
    // client waits for the restore instead of concluding the daemon is absent.
    let listener = daemon::prepare_socket(&socket_path)?;

    let watchers = Arc::new(watchers::Watchers::new());
    let (config, pressure_was_normalized) =
        StateStore::new(&root).load_config_with_diagnostics()?;
    if pressure_was_normalized {
        eprintln!(
            "amber daemon: warning: configured [pressure] values were normalized to safe limits/defaults"
        );
    }
    for line in StateStore::new(&root).unusable_memory_settings() {
        eprintln!("amber daemon: warning: {line}");
    }
    let cgroups = cgroup::CgroupManager::activate();
    let cgroup_limit_kb = match cgroups.lowest_finite_limit_kb() {
        Ok(limit) => limit,
        Err(error) => {
            eprintln!("amber daemon: could not read cgroup memory limits: {error}");
            None
        }
    };
    let budget_kb = config
        .memory
        .budget_kb(procinfo::total_memory_kb(), cgroup_limit_kb);
    let codex_path = config.codex_path.clone();
    let memory_config = config.memory.clone();
    let pressure_config = config.pressure.clone();
    let refresh_pi_extension = config.pi_path.as_ref().is_some_and(|path| path.exists())
        || pi::resolve_pi().is_some()
        || StateStore::new(&root)
            .list_sessions()?
            .iter()
            .any(|meta| meta.kind == amber_core::state::SessionKind::Pi);
    let manager = Arc::new(
        manager::SessionManager::new_with_cgroups(&root, config, cgroups)?
            .with_socket(socket_path.clone())
            .with_watchers(Arc::clone(&watchers)),
    );
    manager.store_effective_budget_kb(budget_kb);
    if let Ok(exe) = manager::resolve_command_exe() {
        let hook = manager::hook_command(&exe);
        claude::ensure_global_claude_hook(&hook);
        // A failed Codex hook install used to reach only stderr; journal it
        // (bounded, category-only) so `ctl doctor`/recovery views can surface
        // it after the daemon log line is gone. Boot behavior is unchanged.
        let codex_outcome = codex::ensure_global_codex_hook_checked(&hook);
        codex::record_hook_install_failure(&StateStore::new(&root), codex_outcome, None);
        opencode::ensure_global_opencode_plugin();
        if let Some(path) = hermes::resolve_hermes() {
            hermes::ensure_global_hermes_plugin(&path);
        }
    }
    if refresh_pi_extension {
        pi::ensure_global_pi_extension();
    }
    // A daemon that was killed can leave a pane paused, and whatever starts in
    // a paused group never runs.
    manager.thaw_all_workloads();
    manager.restore()?;

    #[cfg(windows)]
    winlifecycle::install_shutdown_handler(Arc::clone(&manager))?;

    {
        let manager = Arc::clone(&manager);
        let watchers = Arc::clone(&watchers);
        let interval = manager.snapshot_interval_secs().max(1);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(interval));
            match manager.reap() {
                Ok(reaped) => {
                    if !reaped.is_empty() {
                        for name in &reaped {
                            eprintln!("amber daemon: session {name} ended; reaped");
                        }
                        watchers.broadcast(&ControlMsg::SessionsChanged {
                            added: vec![],
                            removed: reaped,
                        });
                    }
                }
                Err(e) => eprintln!("amber daemon: reap failed: {e}"),
            }
            if let Err(e) = manager.snapshot() {
                eprintln!("amber daemon: periodic snapshot failed: {e}");
            }
        });
    }

    memory_guardian::start(
        Arc::clone(&manager),
        Arc::clone(&watchers),
        memory_config,
        pressure_config,
    );
    let tasks = tasks::Tasks::start(Arc::clone(&manager), meminfo.clone());
    let pausing = memory_guard::start(Arc::clone(&manager), Arc::clone(&watchers), meminfo);
    #[cfg(not(unix))]
    let _ = pausing;

    #[cfg(unix)]
    {
        let manager = Arc::clone(&manager);
        let mut signals = Signals::new([SIGTERM, SIGINT])?;
        thread::spawn(move || {
            if signals.forever().next().is_some() {
                // First: a paused process can't act on being asked to stop.
                pausing.stop();
                manager.thaw_all_workloads();
                // Clean marker ONLY after a successful final capture: a
                // partial final snapshot must leave the next boot seeing
                // an incomplete shutdown (crash reporting armed), never a
                // stale-file restore vouched as clean.
                if let Err(e) = manager.shutdown_after_final_snapshot() {
                    eprintln!(
                        "amber daemon: final snapshot did not fully succeed; \
                         not marking clean shutdown: {e}"
                    );
                }
                std::process::exit(0);
            }
        });
    }

    eprintln!("amber daemon: listening on {}", socket_path.display());
    // Agent plan quota: its own 60 s thread, never a connection read thread.
    let usage_cache = usage::UsageCache::new();
    usage::start(Arc::clone(&usage_cache), codex_path);

    let daemon = daemon::Daemon::new(Arc::clone(&manager), Arc::clone(&watchers))
        .with_usage(Arc::clone(&usage_cache))
        .with_tasks(tasks);
    daemon.serve(listener)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    #[test]
    fn daemon_entrypoint_is_available_to_secondary_binaries() {
        let _: fn(Option<PathBuf>, Option<PathBuf>, PathBuf) -> anyhow::Result<()> =
            super::daemon_main;
    }
}
