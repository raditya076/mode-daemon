use std::time::{Duration, Instant};

use log::{info, warn};

use crate::actions::tamer::LauncherTamer;
use crate::actions::ActionExecutor;
use crate::config::Config;
use crate::detector::{DetectionMatch, Detector, SystemSnapshot};
use crate::state::{PersistedState, StateStore};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineControl {
    Auto,
    ForcedProfile(String),
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineStatus {
    pub active_profile: Option<String>,
    pub reason: String,
    pub control: EngineControl,
    pub cooldown_remaining_secs: Option<u64>,
    pub wallpaper_paused: bool,
    pub power_plan_switched: bool,
    pub laragon_stopped_count: usize,
    pub throttled_count: usize,
    pub tamed_count: usize,
}

#[derive(Debug, Clone)]
struct PendingDowngrade {
    target_profile: Option<String>,
    target_reason: String,
    since: Instant,
}

pub struct ProfileEngine<E: ActionExecutor> {
    detector: Detector,
    tamer: LauncherTamer,
    executor: E,
    store: StateStore,
    state: PersistedState,
    control: EngineControl,
    active_reason: String,
    pending_downgrade: Option<PendingDowngrade>,
    dry_run: bool,
}

impl<E: ActionExecutor> ProfileEngine<E> {
    pub fn new(executor: E, store: StateStore, dry_run: bool) -> Self {
        let state = PersistedState {
            daemon_pid: std::process::id(),
            ..Default::default()
        };
        Self {
            detector: Detector::new(),
            tamer: LauncherTamer::new(),
            executor,
            store,
            state,
            control: EngineControl::Auto,
            active_reason: "Idle".to_string(),
            pending_downgrade: None,
            dry_run,
        }
    }

    /// Startup crash recovery: if a previous instance died with active mutations in `state.json`,
    /// safely and idempotently revert them before starting the live daemon loop.
    pub fn recover_stale_state_if_needed(&mut self, config: &Config, procs: &[crate::win32::ProcessEntry]) {
        match self.store.load() {
            Ok(Some(mut stale)) if stale.has_pending_reverts() => {
                warn!(
                    "Crash recovery: found pending state from previous run (pid {}, profile {:?}); restoring safely",
                    stale.daemon_pid, stale.active_profile
                );
                self.executor.revert_all(config, procs, &mut stale);
                if let Err(e) = self.store.clear() {
                    warn!("Failed clearing recovered state file: {:#}", e);
                }
            }
            Ok(Some(_)) => {
                let _ = self.store.clear();
            }
            Ok(None) => {}
            Err(e) => {
                warn!("Could not read previous state file (ignoring): {:#}", e);
            }
        }
    }

    pub fn set_control(&mut self, control: EngineControl) {
        if self.control != control {
            info!("Control mode changed: {:?} -> {:?}", self.control, control);
            self.control = control;
            self.pending_downgrade = None;
        }
    }

    pub fn tick(
        &mut self,
        config: &Config,
        snapshot: &SystemSnapshot,
        now: Instant,
    ) -> EngineStatus {
        let detected = self.detector.detect(config, snapshot);
        self.tick_with_detection(config, snapshot, detected, now, true)
    }

    /// Core state-machine tick with explicit detection input for deterministic unit tests.
    pub fn tick_with_detection(
        &mut self,
        config: &Config,
        snapshot: &SystemSnapshot,
        detected: Option<DetectionMatch>,
        now: Instant,
        run_tamer: bool,
    ) -> EngineStatus {
        let mut state_dirty = false;
        let cooldown = Duration::from_secs(config.general.revert_cooldown_secs);

        // Determine desired target profile based on control mode + hysteresis.
        let (target_profile, target_reason, cooldown_rem) = match &self.control {
            EngineControl::Paused => {
                self.pending_downgrade = None;
                (None, "Automation paused".to_string(), None)
            }
            EngineControl::ForcedProfile(name) => {
                self.pending_downgrade = None;
                if config.find_profile(name).is_some() {
                    (Some(name.clone()), "Manual override".to_string(), None)
                } else {
                    warn!("Forced profile '{}' no longer exists in config; returning to Auto", name);
                    self.control = EngineControl::Auto;
                    (None, "Profile removed from config".to_string(), None)
                }
            }
            EngineControl::Auto => self.evaluate_auto_transition(config, detected, now, cooldown),
        };

        // Update active profile & reason when transitioning.
        if self.state.active_profile != target_profile {
            info!(
                "Mode switch: {} -> {} ({})",
                self.state.active_profile.as_deref().unwrap_or("Normal"),
                target_profile.as_deref().unwrap_or("Normal"),
                target_reason
            );
            self.state.active_profile = target_profile.clone();
            self.active_reason = target_reason;
            state_dirty = true;
        } else {
            self.active_reason = target_reason;
        }

        // Idempotently reconcile active profile actions (also applies EcoQoS to newly spawned tabs).
        let desired_actions = self
            .state
            .active_profile
            .as_deref()
            .and_then(|name| config.find_profile(name))
            .map(|p| &p.actions);

        state_dirty |= self.executor.reconcile_profile(
            config,
            desired_actions,
            &snapshot.processes,
            &mut self.state,
        );

        // Run Idle Launcher Tamer (skipped in pure unit tests when `run_tamer == false`).
        if run_tamer {
            let is_game_active = self
                .state
                .active_profile
                .as_deref()
                .map(|n| n.eq_ignore_ascii_case("game"))
                .unwrap_or(false)
                || self.control == EngineControl::Paused;

            if self.control == EngineControl::Paused {
                state_dirty |=
                    crate::actions::tamer::untame_all_persisted(&mut self.state, self.dry_run);
            } else {
                state_dirty |= self.tamer.tick(
                    config,
                    &snapshot.processes,
                    snapshot.steam_running_app_id,
                    is_game_active,
                    &mut self.state,
                    self.dry_run,
                );
            }
        }

        if state_dirty {
            self.state.daemon_pid = std::process::id();
            if let Err(e) = self.store.save(&self.state) {
                warn!("Failed persisting state.json: {:#}", e);
            }
        }

        EngineStatus {
            active_profile: self.state.active_profile.clone(),
            reason: self.active_reason.clone(),
            control: self.control.clone(),
            cooldown_remaining_secs: cooldown_rem,
            wallpaper_paused: self.state.wallpaper_engine_paused || self.state.lite_wallpaper_paused,
            power_plan_switched: self.state.previous_power_plan_guid.is_some()
                || self.state.previous_power_overlay_guid.is_some(),
            laragon_stopped_count: self.state.stopped_laragon_services.len(),
            throttled_count: self.state.throttled_pids.len(),
            tamed_count: self.state.tamed_pids.len(),
        }
    }

    fn evaluate_auto_transition(
        &mut self,
        config: &Config,
        detected: Option<DetectionMatch>,
        now: Instant,
        cooldown: Duration,
    ) -> (Option<String>, String, Option<u64>) {
        let current_name = self.state.active_profile.clone();
        let current_prio = current_name
            .as_deref()
            .and_then(|n| config.find_profile(n))
            .map(|p| p.priority)
            .unwrap_or(0);

        let (det_name, det_prio, det_reason) = match detected {
            Some(m) => (Some(m.profile_name), m.priority, m.reason),
            None => (None, 0, "Idle".to_string()),
        };

        // Case 1: Same profile still active -> cancel any pending downgrade immediately!
        if det_name == current_name {
            self.pending_downgrade = None;
            return (current_name, det_reason, None);
        }

        // Case 2: Upgrade to higher priority (or Normal -> any profile) -> IMMEDIATE switch!
        if det_prio > current_prio || (current_name.is_none() && det_name.is_some()) {
            self.pending_downgrade = None;
            return (det_name, det_reason, None);
        }

        // Case 3: Downgrade (Profile -> lower Profile or Profile -> Normal) -> apply hysteresis cooldown.
        if cooldown.is_zero() {
            self.pending_downgrade = None;
            return (det_name, det_reason, None);
        }

        let pending = match &mut self.pending_downgrade {
            Some(p) if p.target_profile == det_name => {
                p.target_reason = det_reason;
                p
            }
            _ => {
                self.pending_downgrade = Some(PendingDowngrade {
                    target_profile: det_name,
                    target_reason: det_reason,
                    since: now,
                });
                self.pending_downgrade.as_mut().unwrap()
            }
        };

        let elapsed = now.saturating_duration_since(pending.since);
        if elapsed >= cooldown {
            let final_target = pending.target_profile.clone();
            let final_reason = pending.target_reason.clone();
            self.pending_downgrade = None;
            (final_target, final_reason, None)
        } else {
            let remaining = (cooldown - elapsed).as_secs().max(1);
            let target_label = pending.target_profile.as_deref().unwrap_or("Normal");
            let reason = format!("Cooldown {}s -> {}", remaining, target_label);
            (current_name, reason, Some(remaining))
        }
    }

    /// Clean exit handler: reverts EVERY system change and removes `state.json`.
    pub fn shutdown_and_revert(&mut self, config: &Config, procs: &[crate::win32::ProcessEntry]) {
        info!("Shutting down: restoring all managed system state...");
        self.executor.revert_all(config, procs, &mut self.state);
        self.state.active_profile = None;
        if let Err(e) = self.store.clear() {
            warn!("Failed clearing state.json on shutdown: {:#}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProfileActions;
    use crate::win32::ProcessEntry;

    #[derive(Default)]
    struct MockExecutor {
        reconcile_calls: usize,
        revert_all_calls: usize,
    }

    impl ActionExecutor for MockExecutor {
        fn reconcile_profile(
            &mut self,
            _config: &Config,
            desired: Option<&ProfileActions>,
            _procs: &[ProcessEntry],
            state: &mut PersistedState,
        ) -> bool {
            self.reconcile_calls += 1;
            let want_wp = desired.map(|a| a.pause_wallpaper_engine).unwrap_or(false);
            let want_pp = desired.and_then(|a| a.power_plan.as_ref()).is_some();
            let mut changed = false;
            if state.wallpaper_engine_paused != want_wp {
                state.wallpaper_engine_paused = want_wp;
                changed = true;
            }
            let has_pp = state.previous_power_plan_guid.is_some();
            if has_pp != want_pp {
                state.previous_power_plan_guid = if want_pp {
                    Some("381b4222-f694-41f0-9685-ff5bb260df2e".to_string())
                } else {
                    None
                };
                changed = true;
            }
            changed
        }

        fn revert_all(
            &mut self,
            _config: &Config,
            _procs: &[ProcessEntry],
            state: &mut PersistedState,
        ) -> bool {
            self.revert_all_calls += 1;
            let had = state.has_pending_reverts();
            *state = PersistedState::default();
            had
        }
    }

    fn empty_snap() -> SystemSnapshot {
        SystemSnapshot {
            processes: vec![],
            steam_running_app_id: Some(0),
            d3d_fullscreen_pid: None,
        }
    }

    #[test]
    fn immediate_upgrade_and_cooldown_downgrade_with_flapping_guard() {
        let mut cfg = Config::from_template().unwrap();
        cfg.general.revert_cooldown_secs = 20;
        let dir = std::env::temp_dir().join(format!("mode-daemon-eng-{}", std::process::id()));
        let store = StateStore::new(dir.join("state.json"));
        let _ = store.clear();

        let mut eng = ProfileEngine::new(MockExecutor::default(), store, true);
        let t0 = Instant::now();

        // Start in Normal
        let s0 = eng.tick_with_detection(&cfg, &empty_snap(), None, t0, false);
        assert_eq!(s0.active_profile, None);
        assert!(!s0.wallpaper_paused);

        // Game detected -> immediate upgrade
        let game_match = Some(DetectionMatch {
            profile_name: "game".to_string(),
            priority: 100,
            reason: "Steam RunningAppID=268910".to_string(),
        });
        let s1 = eng.tick_with_detection(&cfg, &empty_snap(), game_match.clone(), t0, false);
        assert_eq!(s1.active_profile.as_deref(), Some("game"));
        assert!(s1.wallpaper_paused);
        assert!(s1.power_plan_switched);

        // Game trigger briefly disappears for 10s (< 20s cooldown) -> stays in Game Mode!
        let s2 = eng.tick_with_detection(
            &cfg,
            &empty_snap(),
            None,
            t0 + Duration::from_secs(10),
            false,
        );
        assert_eq!(s2.active_profile.as_deref(), Some("game"));
        assert!(s2.cooldown_remaining_secs.is_some());

        // Trigger returns at 15s -> cooldown cancelled!
        let s3 = eng.tick_with_detection(
            &cfg,
            &empty_snap(),
            game_match,
            t0 + Duration::from_secs(15),
            false,
        );
        assert_eq!(s3.active_profile.as_deref(), Some("game"));
        assert!(s3.cooldown_remaining_secs.is_none());

        // Trigger disappears at 20s, still cooling at 35s, reverts at 40s
        let s4 = eng.tick_with_detection(
            &cfg,
            &empty_snap(),
            None,
            t0 + Duration::from_secs(20),
            false,
        );
        assert_eq!(s4.active_profile.as_deref(), Some("game"));

        let s5 = eng.tick_with_detection(
            &cfg,
            &empty_snap(),
            None,
            t0 + Duration::from_secs(40),
            false,
        );
        assert_eq!(s5.active_profile, None);
        assert!(!s5.wallpaper_paused);
        assert!(!s5.power_plan_switched);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_force_and_pause_override_detection() {
        let cfg = Config::from_template().unwrap();
        let dir = std::env::temp_dir().join(format!("mode-daemon-eng2-{}", std::process::id()));
        let store = StateStore::new(dir.join("state.json"));
        let _ = store.clear();

        let mut eng = ProfileEngine::new(MockExecutor::default(), store, true);
        let t0 = Instant::now();

        eng.set_control(EngineControl::ForcedProfile("game".to_string()));
        let s1 = eng.tick_with_detection(&cfg, &empty_snap(), None, t0, false);
        assert_eq!(s1.active_profile.as_deref(), Some("game"));

        eng.set_control(EngineControl::Paused);
        let s2 = eng.tick_with_detection(
            &cfg,
            &empty_snap(),
            Some(DetectionMatch {
                profile_name: "game".to_string(),
                priority: 100,
                reason: "Steam RunningAppID=1".to_string(),
            }),
            t0 + Duration::from_secs(1),
            false,
        );
        assert_eq!(s2.active_profile, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_recovery_reverts_stale_state_and_clears_file() {
        let cfg = Config::from_template().unwrap();
        let dir = std::env::temp_dir().join(format!("mode-daemon-eng3-{}", std::process::id()));
        let store = StateStore::new(dir.join("state.json"));
        let _ = store.clear();

        // Simulate unclean crash leaving active mutations on disk.
        store
            .save(&PersistedState {
                daemon_pid: 99999,
                active_profile: Some("game".to_string()),
                wallpaper_engine_paused: true,
                previous_power_plan_guid: Some("381b4222-f694-41f0-9685-ff5bb260df2e".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert!(store.path().exists());

        let mut eng = ProfileEngine::new(MockExecutor::default(), store.clone(), true);
        eng.recover_stale_state_if_needed(&cfg, &[]);
        assert_eq!(eng.executor.revert_all_calls, 1);
        assert!(!store.path().exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
