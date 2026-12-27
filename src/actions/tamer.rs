use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use crate::config::{Config, TamerMode};
use crate::state::PersistedState;
use crate::win32::{self, ProcessEntry};

#[derive(Debug, Default)]
struct FamilyIdleState {
    idle_since: Option<Instant>,
    last_io_bytes: Option<(u64, Instant)>,
    shutdown_attempted: bool,
}

/// Idle Launcher Tamer: keeps forgotten background launchers (Steam, HoYoPlay, Epic)
/// throttled in Windows EcoQoS (default) without interrupting active browsing or downloads.
#[derive(Debug, Default)]
pub struct LauncherTamer {
    families: HashMap<String, FamilyIdleState>,
}

impl LauncherTamer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates idle launchers on each tick. Returns `true` if `state.tamed_pids` changed.
    pub fn tick(
        &mut self,
        config: &Config,
        procs: &[ProcessEntry],
        steam_running_app_id: Option<u32>,
        is_game_profile_active: bool,
        state: &mut PersistedState,
        dry_run: bool,
    ) -> bool {
        let tamer_cfg = &config.idle_launcher_tamer;

        // If disabled, off, or a game is actively playing, immediately release tamed launchers.
        if !tamer_cfg.enabled
            || tamer_cfg.mode == TamerMode::Off
            || is_game_profile_active
            || steam_running_app_id.unwrap_or(0) > 0
        {
            self.families.clear();
            return untame_all_persisted(state, dry_run);
        }

        let target_set: HashSet<String> = tamer_cfg
            .targets
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        if target_set.is_empty() {
            return untame_all_persisted(state, dry_run);
        }

        // Group currently running target launcher processes by logical family.
        let mut live_by_family: HashMap<String, Vec<&ProcessEntry>> = HashMap::new();
        for p in procs {
            if target_set.contains(&p.exe_name_lower) {
                let family = launcher_family(&p.exe_name_lower);
                live_by_family.entry(family).or_default().push(p);
            }
        }

        // Clean up exited families.
        self.families.retain(|fam, _| live_by_family.contains_key(fam));

        // Prune dead PIDs from persisted tamed list.
        let live_pids: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
        let before_len = state.tamed_pids.len();
        state.tamed_pids.retain(|s| live_pids.contains(&s.pid));
        let mut changed = state.tamed_pids.len() != before_len;

        if live_by_family.is_empty() {
            return changed;
        }

        let visible_pids = win32::visible_window_pids();
        let now = Instant::now();
        let timeout = Duration::from_secs(tamer_cfg.idle_timeout_mins.saturating_mul(60));
        let steam_dir = resolve_steam_dir(config);

        for (family, family_procs) in live_by_family {
            let entry = self.families.entry(family.clone()).or_default();

            let has_visible_window = family_procs.iter().any(|p| visible_pids.contains(&p.pid));
            if has_visible_window {
                // User is visibly browsing Steam/HoYoPlay/Epic -> untame immediately!
                entry.idle_since = None;
                entry.shutdown_attempted = false;
                changed |= untame_family(&family, state, dry_run);
                continue;
            }

            // Measure aggregate I/O bytes/sec across the launcher family to detect downloads/updates.
            let total_io: u64 = family_procs
                .iter()
                .filter_map(|p| win32::query_process_io_bytes(p.pid))
                .sum();
            let io_busy = if let Some((prev_bytes, prev_time)) = entry.last_io_bytes {
                let elapsed = now.saturating_duration_since(prev_time).as_secs_f64();
                if elapsed > 0.2 {
                    let delta = total_io.saturating_sub(prev_bytes) as f64;
                    let rate = (delta / elapsed) as u64;
                    rate >= tamer_cfg.io_activity_threshold_bytes_per_sec
                } else {
                    false
                }
            } else {
                false
            };
            entry.last_io_bytes = Some((total_io, now));

            let steam_manifest_busy = family == "steam"
                && steam_dir
                    .as_deref()
                    .map(win32::is_steam_downloading)
                    .unwrap_or(false);

            if io_busy || steam_manifest_busy {
                debug!(
                    "Idle tamer: '{}' is busy downloading/updating; resetting idle timer",
                    family
                );
                entry.idle_since = None;
                entry.shutdown_attempted = false;
                changed |= untame_family(&family, state, dry_run);
                continue;
            }

            let idle_start = *entry.idle_since.get_or_insert(now);
            if now.saturating_duration_since(idle_start) < timeout {
                continue;
            }

            // Idle threshold reached!
            match tamer_cfg.mode {
                TamerMode::Throttle => {
                    changed |= tame_family_throttle(config, &family, &family_procs, state, dry_run);
                }
                TamerMode::AutoShutdown => {
                    if family == "steam" && !entry.shutdown_attempted {
                        if let Some(steam_proc) = family_procs
                            .iter()
                            .find(|p| p.exe_name_lower == "steam.exe")
                        {
                            if let Some(steam_exe) = win32::query_process_image_path(steam_proc.pid)
                            {
                                entry.shutdown_attempted = true;
                                if dry_run {
                                    info!(
                                        "[dry-run] Idle tamer would cleanly shut down Steam via {} -shutdown",
                                        steam_exe.display()
                                    );
                                } else {
                                    info!(
                                        "Idle tamer: shutting down idle Steam cleanly ({} -shutdown)",
                                        steam_exe.display()
                                    );
                                    let _ = win32::spawn_hidden_detached(
                                        &steam_exe,
                                        &["-shutdown".to_string()],
                                        steam_exe.parent(),
                                    );
                                }
                                continue;
                            }
                        }
                    }
                    // For launchers without a clean shutdown CLI, fall back safely to EcoQoS throttle.
                    changed |= tame_family_throttle(config, &family, &family_procs, state, dry_run);
                }
                TamerMode::Off => {}
            }
        }

        changed
    }
}

pub fn launcher_family(exe_lower: &str) -> String {
    match exe_lower {
        "steam.exe" | "steamwebhelper.exe" => "steam".to_string(),
        "epicgameslauncher.exe" | "epicwebhelper.exe" => "epic".to_string(),
        "hyp.exe" | "hoyoplay.exe" => "hoyoplay".to_string(),
        other => other.to_string(),
    }
}

fn resolve_steam_dir(config: &Config) -> Option<PathBuf> {
    if let Some(dir) = &config.paths.steam_dir {
        if dir.exists() {
            return Some(dir.clone());
        }
    }
    win32::read_steam_install_path().filter(|p| p.exists())
}

fn tame_family_throttle(
    config: &Config,
    family: &str,
    family_procs: &[&ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let already_tamed: HashSet<u32> = state.tamed_pids.iter().map(|s| s.pid).collect();
    let mut newly_tamed = 0usize;

    for p in family_procs {
        if already_tamed.contains(&p.pid) {
            continue;
        }
        if dry_run {
            state
                .tamed_pids
                .push(crate::state::ThrottledProcessSnapshot {
                    pid: p.pid,
                    exe_name: p.exe_name.clone(),
                    creation_time_100ns: 0,
                    previous_priority_class: 0,
                });
            newly_tamed += 1;
        } else {
            match win32::apply_eco_qos(p.pid, &p.exe_name, config.eco_qos.priority) {
                Ok(snap) => {
                    state.tamed_pids.push(snap);
                    newly_tamed += 1;
                }
                Err(e) => {
                    debug!(
                        "Idle tamer skipped {} (pid {}): {:#}",
                        p.exe_name, p.pid, e
                    );
                }
            }
        }
    }

    if newly_tamed > 0 {
        info!(
            "{}Idle launcher tamer: throttled '{}' ({} process(es)) into EcoQoS",
            if dry_run { "[dry-run] " } else { "" },
            family,
            newly_tamed
        );
        true
    } else {
        false
    }
}

fn untame_family(family: &str, state: &mut PersistedState, dry_run: bool) -> bool {
    let mut kept = Vec::with_capacity(state.tamed_pids.len());
    let mut restored = 0usize;

    for snap in std::mem::take(&mut state.tamed_pids) {
        if launcher_family(&snap.exe_name.to_ascii_lowercase()) == family {
            if !dry_run {
                let _ = win32::revert_eco_qos(&snap);
            }
            restored += 1;
        } else {
            kept.push(snap);
        }
    }
    state.tamed_pids = kept;

    if restored > 0 {
        info!(
            "{}Idle launcher tamer: restored '{}' ({} process(es)) from EcoQoS",
            if dry_run { "[dry-run] " } else { "" },
            family,
            restored
        );
        true
    } else {
        false
    }
}

pub fn untame_all_persisted(state: &mut PersistedState, dry_run: bool) -> bool {
    if state.tamed_pids.is_empty() {
        return false;
    }
    let items = std::mem::take(&mut state.tamed_pids);
    let mut restored = 0usize;
    for snap in items {
        if dry_run {
            restored += 1;
        } else if win32::revert_eco_qos(&snap).unwrap_or(false) {
            restored += 1;
        }
    }
    if restored > 0 {
        info!(
            "{}Restored {} tamed launcher process(es) from EcoQoS",
            if dry_run { "[dry-run] " } else { "" },
            restored
        );
    } else {
        warn!("Cleared stale tamed launcher entries (processes already exited)");
    }
    true
}
