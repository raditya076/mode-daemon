pub mod eco_qos;
pub mod laragon;
pub mod power;
pub mod tamer;
pub mod wallpaper;

use crate::config::{Config, ProfileActions};
use crate::state::PersistedState;
use crate::win32::ProcessEntry;

/// Abstraction over live system mutations so `ProfileEngine` is cleanly unit-testable
/// and supports `--dry-run` mode without touching Windows state.
pub trait ActionExecutor {
    /// Converges system state toward `desired` (or Normal Mode when `desired` is `None`).
    /// Returns `true` if `state` was modified and should be persisted to disk.
    fn reconcile_profile(
        &mut self,
        config: &Config,
        desired: Option<&ProfileActions>,
        procs: &[ProcessEntry],
        state: &mut PersistedState,
    ) -> bool;

    /// Reverts every pending profile & tamer mutation stored in `state` (used on exit & crash recovery).
    fn revert_all(
        &mut self,
        config: &Config,
        procs: &[ProcessEntry],
        state: &mut PersistedState,
    ) -> bool;
}

/// Real Windows action executor implementing Wallpaper, Power Plan, Laragon, and EcoQoS.
#[derive(Debug, Default)]
pub struct LiveActionExecutor {
    pub dry_run: bool,
}

impl LiveActionExecutor {
    pub fn new(dry_run: bool) -> Self {
        Self { dry_run }
    }
}

impl ActionExecutor for LiveActionExecutor {
    fn reconcile_profile(
        &mut self,
        config: &Config,
        desired: Option<&ProfileActions>,
        procs: &[ProcessEntry],
        state: &mut PersistedState,
    ) -> bool {
        let mut changed = false;

        let empty = ProfileActions::default();
        let target = desired.unwrap_or(&empty);

        // 1. Wallpaper Engine + LiteWallpaper
        changed |= wallpaper::reconcile(
            config,
            target.pause_wallpaper_engine,
            target.pause_lite_wallpaper,
            procs,
            state,
            self.dry_run,
        );

        // 2. Windows Power Plan + Modern Standby Power Mode Overlay
        changed |= power::reconcile(
            target.power_plan.as_deref(),
            target.power_mode.as_deref(),
            state,
            self.dry_run,
        );

        // 3. Laragon graceful stop / safe restart
        changed |= laragon::reconcile(config, target.stop_laragon, procs, state, self.dry_run);

        // 4. Windows 11 EcoQoS background app throttling (Chrome/Brave/Discord/VS Code)
        changed |= eco_qos::reconcile(
            config,
            &target.throttle_processes,
            procs,
            state,
            self.dry_run,
        );

        changed
    }

    fn revert_all(
        &mut self,
        config: &Config,
        procs: &[ProcessEntry],
        state: &mut PersistedState,
    ) -> bool {
        let mut changed = self.reconcile_profile(config, None, procs, state);
        if !state.tamed_pids.is_empty() {
            changed |= tamer::untame_all_persisted(state, self.dry_run);
        }
        changed
    }
}
