use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_TOML: &str = include_str!("../config.example.toml");

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub paths: PathsConfig,
    pub laragon: LaragonConfig,
    pub eco_qos: EcoQosConfig,
    pub idle_launcher_tamer: TamerConfig,
    pub profiles: Vec<ProfileConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            paths: PathsConfig::default(),
            laragon: LaragonConfig::default(),
            eco_qos: EcoQosConfig::default(),
            idle_launcher_tamer: TamerConfig::default(),
            profiles: Vec::new(),
        }
    }
}

#[cfg(test)]
impl Config {
    pub fn from_template() -> Result<Self> {
        let mut cfg: Config =
            toml::from_str(DEFAULT_CONFIG_TOML).context("failed parsing embedded default config")?;
        cfg.normalize_and_validate()?;
        Ok(cfg)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub poll_interval_ms: u64,
    pub revert_cooldown_secs: u64,
    pub log_level: String,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 2000,
            revert_cooldown_secs: 20,
            log_level: "info".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct PathsConfig {
    pub wallpaper_engine_exe: Option<PathBuf>,
    pub lite_wallpaper_runtime_exe: Option<PathBuf>,
    pub laragon_root: Option<PathBuf>,
    pub steam_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct LaragonConfig {
    pub mysql_user: String,
    pub mysql_password: Option<String>,
    pub mysql_port: Option<u16>,
    pub graceful_timeout_secs: u64,
    pub services: Vec<String>,
}

impl Default for LaragonConfig {
    fn default() -> Self {
        Self {
            mysql_user: "root".to_string(),
            mysql_password: None,
            mysql_port: None,
            graceful_timeout_secs: 10,
            services: vec![
                "mysqld.exe".to_string(),
                "httpd.exe".to_string(),
                "nginx.exe".to_string(),
                "redis-server.exe".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EcoPriority {
    BelowNormal,
    Idle,
    Keep,
}

impl Default for EcoPriority {
    fn default() -> Self {
        Self::BelowNormal
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct EcoQosConfig {
    pub priority: EcoPriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TamerMode {
    Off,
    Throttle,
    AutoShutdown,
}

impl Default for TamerMode {
    fn default() -> Self {
        Self::Throttle
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TamerConfig {
    pub enabled: bool,
    pub idle_timeout_mins: u64,
    pub mode: TamerMode,
    pub targets: Vec<String>,
    pub io_activity_threshold_bytes_per_sec: u64,
}

impl Default for TamerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_timeout_mins: 20,
            mode: TamerMode::Throttle,
            targets: vec![
                "steam.exe".to_string(),
                "steamwebhelper.exe".to_string(),
                "HYP.exe".to_string(),
                "EpicGamesLauncher.exe".to_string(),
            ],
            io_activity_threshold_bytes_per_sec: 65_536,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProfileConfig {
    pub name: String,
    pub priority: u32,
    #[serde(default)]
    pub triggers: ProfileTriggers,
    #[serde(default)]
    pub actions: ProfileActions,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ProfileTriggers {
    pub steam_running_game: bool,
    pub steam_ignore_app_ids: Vec<u32>,
    pub launchers_direct: Vec<String>,
    pub launcher_children: Vec<String>,
    pub game_dirs: Vec<String>,
    pub ignore_dirs: Vec<String>,
    pub processes: Vec<String>,
    pub ignore_processes: Vec<String>,
    pub detect_d3d_fullscreen: bool,
    pub fullscreen_ignore_processes: Vec<String>,
}

impl Default for ProfileTriggers {
    fn default() -> Self {
        Self {
            steam_running_game: false,
            steam_ignore_app_ids: Vec::new(),
            launchers_direct: Vec::new(),
            launcher_children: Vec::new(),
            game_dirs: Vec::new(),
            ignore_dirs: Vec::new(),
            processes: Vec::new(),
            ignore_processes: vec![
                "steamwebhelper.exe".to_string(),
                "QtWebEngineProcess.exe".to_string(),
                "ZFGameBrowser.exe".to_string(),
                "UnityCrashHandler64.exe".to_string(),
                "CrashReportClient.exe".to_string(),
                "EpicWebHelper.exe".to_string(),
                "UnrealCEFSubProcess.exe".to_string(),
            ],
            detect_d3d_fullscreen: false,
            fullscreen_ignore_processes: vec![
                "chrome.exe".to_string(),
                "brave.exe".to_string(),
                "msedge.exe".to_string(),
                "firefox.exe".to_string(),
                "vlc.exe".to_string(),
                "mpv.exe".to_string(),
                "POWERPNT.EXE".to_string(),
                "explorer.exe".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ProfileActions {
    pub pause_wallpaper_engine: bool,
    pub pause_lite_wallpaper: bool,
    pub power_plan: Option<String>,
    pub power_mode: Option<String>,
    pub stop_laragon: bool,
    pub throttle_processes: Vec<String>,
}

impl Config {
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed reading config file {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&raw)
            .with_context(|| format!("failed parsing TOML config {}", path.display()))?;
        cfg.normalize_and_validate()?;
        Ok(cfg)
    }

    pub fn normalize_and_validate(&mut self) -> Result<()> {
        self.general.poll_interval_ms = self.general.poll_interval_ms.clamp(500, 30_000);
        self.laragon.graceful_timeout_secs = self.laragon.graceful_timeout_secs.clamp(2, 60);

        let mut seen = HashSet::new();
        for profile in &self.profiles {
            let trimmed = profile.name.trim();
            if trimmed.is_empty() {
                bail!("profile name cannot be empty");
            }
            if trimmed.eq_ignore_ascii_case("normal") {
                bail!("profile name 'normal' is reserved");
            }
            if !seen.insert(trimmed.to_ascii_lowercase()) {
                bail!("duplicate profile name '{}'", profile.name);
            }
        }
        // Sort profiles descending by priority so evaluation is deterministic.
        self.profiles.sort_by(|a, b| b.priority.cmp(&a.priority));
        Ok(())
    }

    pub fn find_profile(&self, name: &str) -> Option<&ProfileConfig> {
        self.profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn resolve_wallpaper_engine_exe(&self) -> Option<PathBuf> {
        if let Some(p) = &self.paths.wallpaper_engine_exe {
            if p.exists() {
                return Some(p.clone());
            }
        }
        let candidates = [
            PathBuf::from(r"D:\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe"),
            PathBuf::from(r"D:\Steam\steamapps\common\wallpaper_engine\wallpaper32.exe"),
            PathBuf::from(
                r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe",
            ),
            PathBuf::from(
                r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper32.exe",
            ),
        ];
        candidates.into_iter().find(|p| p.exists())
    }

    pub fn resolve_lite_wallpaper_runtime_exe(&self) -> Option<PathBuf> {
        if let Some(p) = &self.paths.lite_wallpaper_runtime_exe {
            if p.exists() {
                return Some(p.clone());
            }
        }
        if let Some(local) = dirs::data_local_dir() {
            let candidate = local
                .join("Programs")
                .join("LiteWallpaper")
                .join("LiteWallpaper.Runtime.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    pub fn resolve_laragon_root(&self) -> Option<PathBuf> {
        if let Some(p) = &self.paths.laragon_root {
            if p.exists() {
                return Some(p.clone());
            }
        }
        let candidates = [PathBuf::from(r"D:\laragon"), PathBuf::from(r"C:\laragon")];
        candidates.into_iter().find(|p| p.exists())
    }
}

pub fn app_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mode-daemon")
}

/// Resolves config path in priority order:
/// 1. Explicit `--config <path>`
/// 2. `./config.toml` in current working directory
/// 3. `<exe_dir>/config.toml`
/// 4. `%LOCALAPPDATA%\mode-daemon\config.toml` (auto-created from template if missing)
pub fn resolve_or_create_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }

    let cwd_cfg = PathBuf::from("config.toml");
    if cwd_cfg.exists() {
        return Ok(strip_verbatim_prefix(
            fs::canonicalize(&cwd_cfg).unwrap_or(cwd_cfg),
        ));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let next_to_exe = dir.join("config.toml");
            if next_to_exe.exists() {
                return Ok(next_to_exe);
            }
            // When launched directly from target\release\ or target\debug\, pick up the repo root config.toml.
            if let Some(target_dir) = dir.parent() {
                if target_dir.file_name().and_then(|n| n.to_str()) == Some("target") {
                    if let Some(repo_root) = target_dir.parent() {
                        let repo_cfg = repo_root.join("config.toml");
                        if repo_cfg.exists() {
                            return Ok(repo_cfg);
                        }
                    }
                }
            }
        }
    }

    let data_dir = app_data_dir();
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("failed creating data dir {}", data_dir.display()))?;
    let fallback = data_dir.join("config.toml");
    if !fallback.exists() {
        fs::write(&fallback, DEFAULT_CONFIG_TOML)
            .with_context(|| format!("failed creating default config {}", fallback.display()))?;
    }
    Ok(fallback)
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
}

#[derive(Debug, Clone)]
pub struct ConfigWatcher {
    path: PathBuf,
    last_stamp: Option<(SystemTime, u64)>,
}

impl ConfigWatcher {
    pub fn new(path: PathBuf) -> Self {
        let last_stamp = file_stamp(&path);
        Self { path, last_stamp }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns `Some(Ok(new_cfg))` or `Some(Err(err))` only when the file on disk changed.
    pub fn poll_reload(&mut self) -> Option<Result<Config>> {
        let current = file_stamp(&self.path);
        if current.is_some() && current != self.last_stamp {
            self.last_stamp = current;
            return Some(Config::load_from_path(&self.path));
        }
        None
    }

    pub fn force_reload(&mut self) -> Result<Config> {
        self.last_stamp = file_stamp(&self.path);
        Config::load_from_path(&self.path)
    }
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some((modified, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_and_example_config_parse_and_validate() {
        let cfg = Config::from_template().unwrap();
        assert_eq!(cfg.idle_launcher_tamer.mode, TamerMode::Throttle);
        assert_eq!(cfg.profiles[0].name, "game");
        assert!(cfg.profiles[0].priority >= cfg.profiles[1].priority);

        let example_cfg = Config::load_from_path(Path::new("config.example.toml")).unwrap();
        assert_eq!(example_cfg.idle_launcher_tamer.mode, TamerMode::Throttle);
        assert!(example_cfg.find_profile("game").unwrap().actions.stop_laragon);

        // If a local machine config.toml exists alongside the repo, validate it too.
        let local_path = Path::new("config.toml");
        if local_path.exists() {
            let local_cfg = Config::load_from_path(local_path).unwrap();
            assert!(!local_cfg.profiles.is_empty());
        }
    }

    #[test]
    fn rejects_reserved_normal_profile_name() {
        let mut cfg = Config::from_template().unwrap();
        cfg.profiles[0].name = "Normal".to_string();
        assert!(cfg.normalize_and_validate().is_err());
    }

    #[test]
    fn rejects_duplicate_profile_names_case_insensitive() {
        let mut cfg = Config::from_template().unwrap();
        let dup = cfg.profiles[0].clone();
        cfg.profiles.push(ProfileConfig {
            name: dup.name.to_uppercase(),
            ..dup
        });
        assert!(cfg.normalize_and_validate().is_err());
    }
}
