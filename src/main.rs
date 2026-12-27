#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod config;
mod detector;
mod engine;
mod logging;
mod state;
mod tray;
mod win32;

use std::path::PathBuf;

use anyhow::{bail, Result};
use log::{error, info, warn};

use crate::actions::{ActionExecutor, LiveActionExecutor};
use crate::config::{app_data_dir, resolve_or_create_config_path, Config};
use crate::detector::Detector;
use crate::state::StateStore;
use crate::tray::{run_tray_daemon, TrayAppConfig};

#[derive(Debug, Default)]
struct CliArgs {
    config: Option<PathBuf>,
    console: bool,
    dry_run: bool,
    status: bool,
    check_config: bool,
    revert: bool,
    install_autostart: bool,
    uninstall_autostart: bool,
    help: bool,
}

fn parse_args() -> Result<CliArgs> {
    let mut args = CliArgs::default();
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" | "-c" => {
                let p = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--config requires a file path"))?;
                args.config = Some(PathBuf::from(p));
            }
            "--console" => args.console = true,
            "--dry-run" => args.dry_run = true,
            "--status" => args.status = true,
            "--check-config" => args.check_config = true,
            "--revert" => args.revert = true,
            "--install-autostart" => args.install_autostart = true,
            "--uninstall-autostart" => args.uninstall_autostart = true,
            "--help" | "-h" => args.help = true,
            other => bail!("unknown argument '{}'. Run with --help for usage.", other),
        }
    }
    Ok(args)
}

fn attach_console_if_needed(args: &CliArgs) -> bool {
    let wants_console = args.console
        || args.status
        || args.check_config
        || args.revert
        || args.install_autostart
        || args.uninstall_autostart
        || args.help;
    if !wants_console {
        return cfg!(debug_assertions);
    }
    #[cfg(windows)]
    {
        use windows::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};
        let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok();
        if !attached && args.console {
            let _ = unsafe { AllocConsole() };
        }
    }
    true
}

fn print_help() {
    println!(
        "mode-daemon v{} — Context-Aware Auto Game / Focus Mode System Tray Daemon\n\n\
         USAGE:\n\
         \tmode-daemon.exe [OPTIONS]\n\n\
         OPTIONS:\n\
         \t-c, --config <PATH>      Use a specific config.toml file\n\
         \t--console                Stream live logs to console alongside System Tray\n\
         \t--dry-run                Detect & show tray status without modifying system state\n\
         \t--status                 Print current machine detection & environment diagnostics\n\
         \t--check-config           Validate config.toml and print resolved paths/profiles\n\
         \t--revert                 Recover & revert any pending state.json and exit\n\
         \t--install-autostart      Register mode-daemon in HKCU Windows Run startup\n\
         \t--uninstall-autostart    Remove mode-daemon from Windows Run startup\n\
         \t-h, --help               Show this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn run_check_config(config_path: &PathBuf, cfg: &Config) {
    println!("Config OK: {}", config_path.display());
    println!(
        "  Poll interval      : {} ms (cooldown {} s)",
        cfg.general.poll_interval_ms, cfg.general.revert_cooldown_secs
    );
    println!(
        "  Idle Launcher Tamer: enabled={} mode={:?} timeout={} min targets={:?}",
        cfg.idle_launcher_tamer.enabled,
        cfg.idle_launcher_tamer.mode,
        cfg.idle_launcher_tamer.idle_timeout_mins,
        cfg.idle_launcher_tamer.targets
    );
    println!(
        "  Wallpaper Engine   : {}",
        cfg.resolve_wallpaper_engine_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "Not found".to_string())
    );
    println!(
        "  LiteWallpaper      : {}",
        cfg.resolve_lite_wallpaper_runtime_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "Not found".to_string())
    );
    println!(
        "  Laragon root       : {}",
        cfg.resolve_laragon_root()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "Not found".to_string())
    );
    println!("  Profiles ({}):", cfg.profiles.len());
    for p in &cfg.profiles {
        println!(
            "    - {} (priority {}): wallpaper_we={} wallpaper_lite={} power_plan={:?} power_mode={:?} stop_laragon={} eco_qos={:?}",
            p.name,
            p.priority,
            p.actions.pause_wallpaper_engine,
            p.actions.pause_lite_wallpaper,
            p.actions.power_plan,
            p.actions.power_mode,
            p.actions.stop_laragon,
            p.actions.throttle_processes
        );
    }
}

fn run_status_diagnostics(config_path: &PathBuf, state_path: &PathBuf, cfg: &Config) -> Result<()> {
    println!("=== mode-daemon diagnostics ===");
    println!("Config file : {}", config_path.display());
    println!("State file  : {}", state_path.display());
    println!("Autostart   : {}", win32::is_autostart_enabled());

    if let Ok(active_guid) = win32::get_active_power_scheme() {
        let schemes = win32::list_power_schemes();
        let active_str = win32::guid_to_string(&active_guid);
        let active_name = schemes
            .iter()
            .find(|(g, _)| *g == active_guid)
            .map(|(_, n)| n.as_str())
            .unwrap_or("Unknown");
        println!("Power Plan  : {} ({})", active_name, active_str);
        for (g, name) in &schemes {
            let mark = if *g == active_guid { "*" } else { " " };
            println!("  [{}] {} ({})", mark, name, win32::guid_to_string(g));
        }
    }
    match win32::get_active_power_overlay() {
        Ok(overlay) => println!(
            "Power Mode  : {} ({})",
            win32::overlay_friendly_name(&overlay),
            win32::guid_to_string(&overlay)
        ),
        Err(_) => println!("Power Mode  : N/A (Power Overlay not active/supported)"),
    }

    let snap = Detector::capture_system_snapshot(cfg)?;
    println!("Processes   : {} running", snap.processes.len());
    println!(
        "Steam AppID : {}",
        snap.steam_running_app_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "N/A".to_string())
    );
    println!(
        "D3D Fullscr : {}",
        snap.d3d_fullscreen_pid
            .map(|p| format!("Yes (pid {})", p))
            .unwrap_or_else(|| "No".to_string())
    );

    let mut det = Detector::new();
    match det.detect(cfg, &snap) {
        Some(m) => println!(
            "Detected    : {} (priority {}, reason: {})",
            m.profile_name, m.priority, m.reason
        ),
        None => println!("Detected    : Normal (no trigger active)"),
    }

    let store = StateStore::new(state_path.clone());
    match store.load()? {
        Some(st) if st.has_pending_reverts() => {
            println!(
                "State File  : PENDING REVERTS from pid {} (profile {:?})",
                st.daemon_pid, st.active_profile
            );
        }
        _ => println!("State File  : Clean"),
    }

    Ok(())
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let stderr_enabled = attach_console_if_needed(&args);

    if args.help {
        print_help();
        return Ok(());
    }

    let config_path = resolve_or_create_config_path(args.config.as_deref())?;
    let cfg = Config::load_from_path(&config_path)?;
    let data_dir = app_data_dir();
    let state_path = data_dir.join("state.json");
    let log_path = data_dir.join("mode-daemon.log");

    logging::init(log_path.clone(), &cfg.general.log_level, stderr_enabled);

    if args.check_config {
        run_check_config(&config_path, &cfg);
        return Ok(());
    }

    if args.status {
        return run_status_diagnostics(&config_path, &state_path, &cfg);
    }

    if args.install_autostart {
        let exe = std::env::current_exe()?;
        win32::set_autostart(true, &exe, Some(&config_path))?;
        println!("Enabled Start with Windows for {}", exe.display());
        return Ok(());
    }

    if args.uninstall_autostart {
        let exe = std::env::current_exe()?;
        win32::set_autostart(false, &exe, None)?;
        println!("Disabled Start with Windows");
        return Ok(());
    }

    if args.revert {
        let store = StateStore::new(state_path);
        if let Some(mut st) = store.load()? {
            let procs = win32::snapshot_processes().unwrap_or_default();
            let mut exec = LiveActionExecutor::new(args.dry_run);
            exec.revert_all(&cfg, &procs, &mut st);
            store.clear()?;
            println!("Recovered and reverted pending state cleanly.");
        } else {
            println!("No pending state.json to revert.");
        }
        return Ok(());
    }

    // Enforce single-instance mutex so double-clicking twice never spawns conflicting daemons.
    let _instance_guard = match win32::acquire_single_instance()? {
        Some(guard) => guard,
        None => {
            warn!("Another mode-daemon instance is already running; exiting.");
            if stderr_enabled {
                eprintln!("mode-daemon is already running in the System Tray.");
            }
            return Ok(());
        }
    };

    info!(
        "Starting mode-daemon v{} (config: {}, dry_run: {})",
        env!("CARGO_PKG_VERSION"),
        config_path.display(),
        args.dry_run
    );

    if let Err(e) = run_tray_daemon(TrayAppConfig {
        config: cfg,
        config_path,
        state_path,
        log_path,
        dry_run: args.dry_run,
    }) {
        error!("Fatal error in mode-daemon: {:#}", e);
        return Err(e);
    }

    Ok(())
}
