use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaragonServiceKind {
    Mysql,
    Apache,
    Nginx,
    Redis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoppedServiceSnapshot {
    pub kind: LaragonServiceKind,
    pub exe_path: PathBuf,
    pub working_dir: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThrottledProcessSnapshot {
    pub pid: u32,
    pub exe_name: String,
    /// Win32 FILETIME (100-ns intervals since 1601) to guard against PID reuse across crashes.
    pub creation_time_100ns: u64,
    /// Original Win32 priority class value (e.g. NORMAL_PRIORITY_CLASS = 0x20).
    pub previous_priority_class: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedState {
    pub daemon_pid: u32,
    pub active_profile: Option<String>,
    pub wallpaper_engine_paused: bool,
    pub lite_wallpaper_paused: bool,
    pub previous_power_plan_guid: Option<String>,
    pub previous_power_overlay_guid: Option<String>,
    pub stopped_laragon_services: Vec<StoppedServiceSnapshot>,
    pub throttled_pids: Vec<ThrottledProcessSnapshot>,
    pub tamed_pids: Vec<ThrottledProcessSnapshot>,
}

impl PersistedState {
    pub fn has_pending_reverts(&self) -> bool {
        self.wallpaper_engine_paused
            || self.lite_wallpaper_paused
            || self.previous_power_plan_guid.is_some()
            || self.previous_power_overlay_guid.is_some()
            || !self.stopped_laragon_services.is_empty()
            || !self.throttled_pids.is_empty()
            || !self.tamed_pids.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<PersistedState>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&self.path)
            .with_context(|| format!("failed reading state file {}", self.path.display()))?;
        let state: PersistedState = serde_json::from_str(&raw)
            .with_context(|| format!("failed parsing state file {}", self.path.display()))?;
        Ok(Some(state))
    }

    /// Atomically persists state via temp-file + sync + rename so crashes mid-write never corrupt state.json.
    pub fn save(&self, state: &PersistedState) -> Result<()> {
        if !state.has_pending_reverts() && state.active_profile.is_none() {
            return self.clear();
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed creating state dir {}", parent.display()))?;
        }

        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(state).context("failed serializing state")?;

        {
            let mut file = fs::File::create(&tmp)
                .with_context(|| format!("failed creating temp state file {}", tmp.display()))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }

        replace_file_atomically(&tmp, &self.path)
            .with_context(|| format!("failed replacing state file {}", self.path.display()))?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        if self.path.exists() {
            fs::remove_file(&self.path)
                .with_context(|| format!("failed removing state file {}", self.path.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        if tmp.exists() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }
}

fn replace_file_atomically(tmp: &Path, dst: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let tmp_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            MoveFileExW(
                PCWSTR(tmp_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
            .context("MoveFileExW atomic replace failed")?;
        }
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dst)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_store_roundtrip_and_clear() {
        let dir = std::env::temp_dir().join(format!("mode-daemon-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = StateStore::new(dir.join("state.json"));

        assert!(store.load().unwrap().is_none());

        let mut st = PersistedState {
            daemon_pid: 1234,
            active_profile: Some("game".to_string()),
            wallpaper_engine_paused: true,
            previous_power_plan_guid: Some("381b4222-f694-41f0-9685-ff5bb260df2e".to_string()),
            ..Default::default()
        };
        store.save(&st).unwrap();
        let loaded = store.load().unwrap().expect("state should exist");
        assert_eq!(loaded.active_profile.as_deref(), Some("game"));
        assert!(loaded.wallpaper_engine_paused);

        // Overwrite existing file cleanly
        st.lite_wallpaper_paused = true;
        store.save(&st).unwrap();
        let loaded2 = store.load().unwrap().expect("state should exist");
        assert!(loaded2.lite_wallpaper_paused);

        // Saving empty state removes state.json
        store.save(&PersistedState::default()).unwrap();
        assert!(!store.path().exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
