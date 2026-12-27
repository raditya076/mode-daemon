use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::config::{Config, ProfileConfig};
use crate::win32::{self, ProcessEntry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectionMatch {
    pub profile_name: String,
    pub priority: u32,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct SystemSnapshot {
    pub processes: Vec<ProcessEntry>,
    pub steam_running_app_id: Option<u32>,
    pub d3d_fullscreen_pid: Option<u32>,
}

/// 3-layer context detector with persistent launcher-child PID tracking and lazy path caching.
#[derive(Debug, Default)]
pub struct Detector {
    /// Cached normalized lowercase full exe path by PID (evicted when PID disappears).
    path_cache: HashMap<u32, Option<String>>,
    /// Per-profile tracked game PIDs spawned by `launcher_children`.
    /// Persists even if the launcher closes or minimizes after launching the game.
    tracked_launcher_children: HashMap<String, HashSet<u32>>,
}

impl Detector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Captures a lightweight read-only snapshot of live Windows state.
    pub fn capture_system_snapshot(config: &Config) -> anyhow::Result<SystemSnapshot> {
        let processes = win32::snapshot_processes()?;
        let needs_steam = config
            .profiles
            .iter()
            .any(|p| p.triggers.steam_running_game);
        let steam_running_app_id = if needs_steam {
            win32::read_steam_running_app_id()
        } else {
            None
        };

        let needs_fullscreen = config
            .profiles
            .iter()
            .any(|p| p.triggers.detect_d3d_fullscreen);
        let d3d_fullscreen_pid = if needs_fullscreen && win32::is_d3d_exclusive_fullscreen() {
            win32::foreground_window_pid()
        } else {
            None
        };

        Ok(SystemSnapshot {
            processes,
            steam_running_app_id,
            d3d_fullscreen_pid,
        })
    }

    pub fn detect(
        &mut self,
        config: &Config,
        snapshot: &SystemSnapshot,
    ) -> Option<DetectionMatch> {
        self.detect_with_path_resolver(config, snapshot, |pid| {
            win32::query_process_image_path(pid).map(|p| normalize_win_path(&p))
        })
    }

    /// Pure core evaluation with injectable path resolver for deterministic unit testing.
    pub fn detect_with_path_resolver<F>(
        &mut self,
        config: &Config,
        snapshot: &SystemSnapshot,
        mut resolve_path: F,
    ) -> Option<DetectionMatch>
    where
        F: FnMut(u32) -> Option<String>,
    {
        let alive_pids: HashSet<u32> = snapshot.processes.iter().map(|p| p.pid).collect();
        self.path_cache.retain(|pid, _| alive_pids.contains(pid));

        // Update tracked launcher-child PIDs across all profiles first so state stays fresh.
        for profile in &config.profiles {
            self.update_launcher_children(profile, &snapshot.processes, &alive_pids);
        }

        // Profiles are pre-sorted descending by priority; first match wins.
        for profile in &config.profiles {
            if let Some(reason) =
                self.match_profile(profile, snapshot, &alive_pids, &mut resolve_path)
            {
                return Some(DetectionMatch {
                    profile_name: profile.name.clone(),
                    priority: profile.priority,
                    reason,
                });
            }
        }
        None
    }

    fn update_launcher_children(
        &mut self,
        profile: &ProfileConfig,
        processes: &[ProcessEntry],
        alive_pids: &HashSet<u32>,
    ) {
        let tracked = self
            .tracked_launcher_children
            .entry(profile.name.clone())
            .or_default();
        tracked.retain(|pid| alive_pids.contains(pid));

        if profile.triggers.launcher_children.is_empty() {
            return;
        }

        let launchers_lower: HashSet<String> = profile
            .triggers
            .launcher_children
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let ignored_lower: HashSet<String> = profile
            .triggers
            .ignore_processes
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        let launcher_pids: HashSet<u32> = processes
            .iter()
            .filter(|p| launchers_lower.contains(&p.exe_name_lower))
            .map(|p| p.pid)
            .collect();

        if launcher_pids.is_empty() && tracked.is_empty() {
            return;
        }

        // Fixed-point propagation to catch direct children and grandchildren (e.g. bootstrapper -> game).
        loop {
            let mut added = false;
            for proc_entry in processes {
                if tracked.contains(&proc_entry.pid)
                    || launcher_pids.contains(&proc_entry.pid)
                    || ignored_lower.contains(&proc_entry.exe_name_lower)
                {
                    continue;
                }
                if launcher_pids.contains(&proc_entry.parent_pid)
                    || tracked.contains(&proc_entry.parent_pid)
                {
                    tracked.insert(proc_entry.pid);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
    }

    fn match_profile<F>(
        &mut self,
        profile: &ProfileConfig,
        snapshot: &SystemSnapshot,
        alive_pids: &HashSet<u32>,
        resolve_path: &mut F,
    ) -> Option<String>
    where
        F: FnMut(u32) -> Option<String>,
    {
        let triggers = &profile.triggers;
        let ignored_lower: HashSet<String> = triggers
            .ignore_processes
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();

        // Layer 1a: Steam RunningAppID > 0 (immune to Steam idle/browsing/downloading & ignored utility AppIDs)
        if triggers.steam_running_game {
            if let Some(app_id) = snapshot.steam_running_app_id {
                if app_id > 0 && !triggers.steam_ignore_app_ids.contains(&app_id) {
                    return Some(format!("Steam RunningAppID={}", app_id));
                }
            }
        }

        // Layer 1b: Direct launchers / emulators (e.g. dnplayer.exe)
        if !triggers.launchers_direct.is_empty() {
            let direct_set: HashSet<String> = triggers
                .launchers_direct
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();
            for p in &snapshot.processes {
                if direct_set.contains(&p.exe_name_lower) {
                    return Some(format!("launcher {}", p.exe_name));
                }
            }
        }

        // Layer 1c: Tracked child process spawned by a launcher (persists if launcher exits)
        if let Some(tracked) = self.tracked_launcher_children.get(&profile.name) {
            if let Some(&child_pid) = tracked.iter().find(|pid| alive_pids.contains(pid)) {
                let name = snapshot
                    .processes
                    .iter()
                    .find(|p| p.pid == child_pid)
                    .map(|p| p.exe_name.as_str())
                    .unwrap_or("unknown");
                return Some(format!("launcher child {} (pid {})", name, child_pid));
            }
        }

        // Layer 2a: Explicit process names
        if !triggers.processes.is_empty() {
            let proc_set: HashSet<String> = triggers
                .processes
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();
            for p in &snapshot.processes {
                if proc_set.contains(&p.exe_name_lower)
                    && !ignored_lower.contains(&p.exe_name_lower)
                {
                    return Some(format!("process {}", p.exe_name));
                }
            }
        }

        // Layer 2b: Standalone game directories (lazy-cached path lookup per PID)
        if !triggers.game_dirs.is_empty() {
            let norm_dirs: Vec<String> = triggers
                .game_dirs
                .iter()
                .map(|d| normalize_dir_prefix(d))
                .filter(|d| !d.is_empty())
                .collect();
            let norm_ignore_dirs: Vec<String> = triggers
                .ignore_dirs
                .iter()
                .map(|d| normalize_dir_prefix(d))
                .filter(|d| !d.is_empty())
                .collect();
            let launcher_children_lower: HashSet<String> = triggers
                .launcher_children
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();

            for p in &snapshot.processes {
                if p.pid <= 4
                    || ignored_lower.contains(&p.exe_name_lower)
                    || launcher_children_lower.contains(&p.exe_name_lower)
                {
                    continue;
                }
                let cached = self
                    .path_cache
                    .entry(p.pid)
                    .or_insert_with(|| resolve_path(p.pid));
                if let Some(full_path) = cached {
                    if norm_ignore_dirs.iter().any(|dir| full_path.starts_with(dir)) {
                        continue;
                    }
                    if norm_dirs.iter().any(|dir| full_path.starts_with(dir)) {
                        return Some(format!("game_dir {}", p.exe_name));
                    }
                }
            }
        }

        // Layer 3: D3D exclusive fullscreen fallback with ignore list
        if triggers.detect_d3d_fullscreen {
            if let Some(fg_pid) = snapshot.d3d_fullscreen_pid {
                let fs_ignore: HashSet<String> = triggers
                    .fullscreen_ignore_processes
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect();
                if let Some(p) = snapshot.processes.iter().find(|p| p.pid == fg_pid) {
                    if !fs_ignore.contains(&p.exe_name_lower)
                        && !ignored_lower.contains(&p.exe_name_lower)
                    {
                        return Some(format!("d3d fullscreen {}", p.exe_name));
                    }
                }
            }
        }

        None
    }
}

pub fn normalize_win_path(path: &PathBuf) -> String {
    let s = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

pub fn normalize_dir_prefix(dir: &str) -> String {
    let mut s = dir.trim().replace('/', "\\").to_ascii_lowercase();
    while s.ends_with('\\') {
        s.pop();
    }
    if s.is_empty() {
        return s;
    }
    s.push('\\');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_entry(pid: u32, ppid: u32, name: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent_pid: ppid,
            exe_name: name.to_string(),
            exe_name_lower: name.to_ascii_lowercase(),
        }
    }

    fn test_config() -> Config {
        let mut cfg = Config::from_template().unwrap();
        if let Some(game) = cfg.profiles.iter_mut().find(|p| p.name == "game") {
            game.triggers.steam_ignore_app_ids = vec![431960, 3678970];
            game.triggers.game_dirs = vec![
                r"D:\Game".to_string(),
                r"D:\YostarGames\Arknights_EN".to_string(),
            ];
            game.triggers.ignore_dirs = vec![r"D:\Game\Epic Game\Epic Games\Launcher".to_string()];
            game.triggers
                .ignore_processes
                .push("Arknights_EN_Gamelauncher.exe".to_string());
        }
        cfg
    }

    #[test]
    fn steam_idle_does_not_trigger_game_mode() {
        let cfg = test_config();
        let mut det = Detector::new();
        let snap = SystemSnapshot {
            processes: vec![
                proc_entry(100, 1, "steam.exe"),
                proc_entry(101, 100, "steamwebhelper.exe"),
            ],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        assert!(det.detect_with_path_resolver(&cfg, &snap, |_| None).is_none());
    }

    #[test]
    fn steam_running_app_triggers_game_mode() {
        let cfg = test_config();
        let mut det = Detector::new();
        let snap = SystemSnapshot {
            processes: vec![proc_entry(100, 1, "steam.exe")],
            steam_running_app_id: Some(268910),
            d3d_fullscreen_pid: None,
        };
        let m = det
            .detect_with_path_resolver(&cfg, &snap, |_| None)
            .expect("should match game");
        assert_eq!(m.profile_name, "game");
        assert!(m.reason.contains("268910"));
    }

    #[test]
    fn launcher_child_persists_after_launcher_exits_and_ignores_helpers() {
        let cfg = test_config();
        let mut det = Detector::new();

        // Launcher open with only helper web engine -> Normal Mode
        let snap_idle = SystemSnapshot {
            processes: vec![
                proc_entry(200, 1, "HYP.exe"),
                proc_entry(201, 200, "QtWebEngineProcess.exe"),
            ],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        assert!(det
            .detect_with_path_resolver(&cfg, &snap_idle, |_| None)
            .is_none());

        // Launcher spawns actual game -> Game Mode
        let snap_launch = SystemSnapshot {
            processes: vec![
                proc_entry(200, 1, "HYP.exe"),
                proc_entry(201, 200, "QtWebEngineProcess.exe"),
                proc_entry(300, 200, "ZenlessZoneZero.exe"),
            ],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        let m1 = det
            .detect_with_path_resolver(&cfg, &snap_launch, |_| None)
            .expect("should match ZZZ");
        assert_eq!(m1.profile_name, "game");

        // Launcher exits while game keeps running -> STILL Game Mode!
        let snap_launcher_closed = SystemSnapshot {
            processes: vec![proc_entry(300, 200, "ZenlessZoneZero.exe")],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        let m2 = det
            .detect_with_path_resolver(&cfg, &snap_launcher_closed, |_| None)
            .expect("tracked game PID should persist");
        assert_eq!(m2.profile_name, "game");

        // Game closes -> Normal Mode
        let snap_done = SystemSnapshot {
            processes: vec![],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        assert!(det
            .detect_with_path_resolver(&cfg, &snap_done, |_| None)
            .is_none());
    }

    #[test]
    fn game_dir_and_priority_resolution() {
        let cfg = test_config();
        let mut det = Detector::new();
        let snap = SystemSnapshot {
            processes: vec![
                proc_entry(400, 1, "VirtualBoxVM.exe"),
                proc_entry(401, 1, "obs64.exe"),
                proc_entry(402, 1, "Arknights.exe"),
            ],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        let m = det
            .detect_with_path_resolver(&cfg, &snap, |pid| match pid {
                402 => Some(r"d:\yostargames\arknights_en\arknights.exe".to_string()),
                _ => None,
            })
            .expect("game should win priority over focus_recording and heavy_dev");
        assert_eq!(m.profile_name, "game");
        assert_eq!(m.priority, 100);
    }

    #[test]
    fn steam_ignore_app_ids_skips_wallpaper_engine_and_taskbar_hero() {
        let cfg = test_config();
        let mut det = Detector::new();

        for ignored_id in [431960u32, 3678970u32] {
            let snap = SystemSnapshot {
                processes: vec![proc_entry(100, 1, "steam.exe")],
                steam_running_app_id: Some(ignored_id),
                d3d_fullscreen_pid: None,
            };
            assert!(
                det.detect_with_path_resolver(&cfg, &snap, |_| None).is_none(),
                "AppID {} should be ignored",
                ignored_id
            );
        }
    }

    #[test]
    fn ignore_dirs_skips_epic_launcher_and_yostar_launcher_inside_game_dirs() {
        let cfg = test_config();
        let mut det = Detector::new();
        let snap = SystemSnapshot {
            processes: vec![
                proc_entry(500, 1, "EpicGamesLauncher.exe"),
                proc_entry(501, 500, "UnrealCEFSubProcess.exe"),
                proc_entry(502, 1, "Arknights_EN_Gamelauncher.exe"),
            ],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        };
        assert!(det
            .detect_with_path_resolver(&cfg, &snap, |pid| match pid {
                500 => Some(
                    r"d:\game\epic game\epic games\launcher\portal\binaries\win64\epicgameslauncher.exe"
                        .to_string()
                ),
                501 => Some(
                    r"d:\game\epic game\epic games\launcher\engine\binaries\win64\unrealcefsubprocess.exe"
                        .to_string()
                ),
                502 => Some(
                    r"d:\yostargames\arknights_en_gamelauncher\arknights_en_gamelauncher.exe"
                        .to_string()
                ),
                _ => None,
            })
            .is_none());
    }
}
