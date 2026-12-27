use std::path::PathBuf;
use std::time::Duration;

use log::{debug, info, warn};

use crate::config::Config;
use crate::state::PersistedState;
use crate::win32::{self, ProcessEntry};

const CMD_TIMEOUT: Duration = Duration::from_secs(5);

pub fn reconcile(
    config: &Config,
    want_pause_we: bool,
    want_pause_lite: bool,
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let mut changed = false;
    changed |= reconcile_wallpaper_engine(config, want_pause_we, procs, state, dry_run);
    changed |= reconcile_lite_wallpaper(config, want_pause_lite, procs, state, dry_run);
    changed
}

fn reconcile_wallpaper_engine(
    config: &Config,
    want_pause: bool,
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let running_we = procs.iter().find(|p| {
        p.exe_name_lower == "wallpaper64.exe" || p.exe_name_lower == "wallpaper32.exe"
    });

    if want_pause && !state.wallpaper_engine_paused {
        let Some(we_proc) = running_we else {
            return false;
        };
        let exe = resolve_we_exe(we_proc.pid, config);
        let Some(exe) = exe else {
            warn!("Wallpaper Engine process detected, but executable path could not be resolved");
            return false;
        };
        if dry_run {
            info!("[dry-run] would pause Wallpaper Engine via {}", exe.display());
            state.wallpaper_engine_paused = true;
            return true;
        }
        match win32::run_hidden_with_timeout(
            &exe,
            &["-control".to_string(), "pause".to_string()],
            exe.parent(),
            CMD_TIMEOUT,
        ) {
            Ok((ok, out)) => {
                if ok {
                    info!("Paused Wallpaper Engine");
                } else {
                    warn!("Wallpaper Engine -control pause returned non-zero: {}", out);
                }
                state.wallpaper_engine_paused = true;
                return true;
            }
            Err(e) => {
                warn!("Failed pausing Wallpaper Engine: {:#}", e);
            }
        }
    } else if !want_pause && state.wallpaper_engine_paused {
        if let Some(we_proc) = running_we {
            if let Some(exe) = resolve_we_exe(we_proc.pid, config) {
                if dry_run {
                    info!("[dry-run] would resume Wallpaper Engine via {}", exe.display());
                } else {
                    match win32::run_hidden_with_timeout(
                        &exe,
                        &["-control".to_string(), "play".to_string()],
                        exe.parent(),
                        CMD_TIMEOUT,
                    ) {
                        Ok((ok, out)) => {
                            if ok {
                                info!("Resumed Wallpaper Engine");
                            } else {
                                warn!("Wallpaper Engine -control play returned non-zero: {}", out);
                            }
                        }
                        Err(e) => {
                            warn!("Failed resuming Wallpaper Engine: {:#}", e);
                        }
                    }
                }
            }
        } else {
            debug!("Wallpaper Engine no longer running on revert; clearing pause token");
        }
        state.wallpaper_engine_paused = false;
        return true;
    }

    false
}

fn resolve_we_exe(pid: u32, config: &Config) -> Option<PathBuf> {
    win32::query_process_image_path(pid).or_else(|| config.resolve_wallpaper_engine_exe())
}

fn reconcile_lite_wallpaper(
    config: &Config,
    want_pause: bool,
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let running_lite = procs
        .iter()
        .find(|p| p.exe_name_lower == "litewallpaper.runtime.exe");

    if want_pause && !state.lite_wallpaper_paused {
        let Some(lite_proc) = running_lite else {
            return false;
        };
        let exe = resolve_lite_exe(lite_proc.pid, config);
        let Some(exe) = exe else {
            warn!("LiteWallpaper.Runtime.exe detected, but executable path could not be resolved");
            return false;
        };

        // Respect manual user pause: check `--status` JSON before pausing.
        if !dry_run {
            if let Some(current_state) = query_lite_wallpaper_state(&exe) {
                let s = current_state.to_ascii_lowercase();
                if s == "paused" || s == "stopped" || s == "not-running" {
                    debug!(
                        "LiteWallpaper is already '{}'; skipping auto-pause to respect user state",
                        current_state
                    );
                    return false;
                }
            }
        }

        if dry_run {
            info!("[dry-run] would pause LiteWallpaper via {} --pause", exe.display());
            state.lite_wallpaper_paused = true;
            return true;
        }

        match win32::run_hidden_with_timeout(
            &exe,
            &["--pause".to_string()],
            exe.parent(),
            CMD_TIMEOUT,
        ) {
            Ok((ok, out)) => {
                if ok {
                    info!("Paused LiteWallpaper");
                    state.lite_wallpaper_paused = true;
                    return true;
                } else {
                    warn!("LiteWallpaper --pause returned non-zero: {}", out);
                }
            }
            Err(e) => {
                warn!("Failed pausing LiteWallpaper: {:#}", e);
            }
        }
    } else if !want_pause && state.lite_wallpaper_paused {
        if let Some(lite_proc) = running_lite {
            if let Some(exe) = resolve_lite_exe(lite_proc.pid, config) {
                if dry_run {
                    info!("[dry-run] would resume LiteWallpaper via {} --resume", exe.display());
                } else {
                    match win32::run_hidden_with_timeout(
                        &exe,
                        &["--resume".to_string()],
                        exe.parent(),
                        CMD_TIMEOUT,
                    ) {
                        Ok((ok, out)) => {
                            if ok {
                                info!("Resumed LiteWallpaper");
                            } else {
                                warn!("LiteWallpaper --resume returned non-zero: {}", out);
                            }
                        }
                        Err(e) => {
                            warn!("Failed resuming LiteWallpaper: {:#}", e);
                        }
                    }
                }
            }
        } else {
            debug!("LiteWallpaper.Runtime.exe no longer running on revert; clearing pause token");
        }
        state.lite_wallpaper_paused = false;
        return true;
    }

    false
}

fn resolve_lite_exe(pid: u32, config: &Config) -> Option<PathBuf> {
    win32::query_process_image_path(pid).or_else(|| config.resolve_lite_wallpaper_runtime_exe())
}

fn query_lite_wallpaper_state(exe: &PathBuf) -> Option<String> {
    let (ok, out) = win32::run_hidden_with_timeout(
        exe,
        &["--status".to_string()],
        exe.parent(),
        Duration::from_secs(3),
    )
    .ok()?;
    if !ok || out.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(&out).ok()?;
    val.get("state")?.as_str().map(|s| s.to_string())
}
