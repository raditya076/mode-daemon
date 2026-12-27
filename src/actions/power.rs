use log::{debug, info, warn};

use crate::state::PersistedState;
use crate::win32;

/// Reconciles both Classic Windows Power Plans (`PowerSetActiveScheme`) and Windows 10/11
/// Modern Standby Power Mode Overlays (`PowerSetActiveOverlayScheme`).
///
/// Smart portability behavior:
/// - If `power_plan` is configured and exists on this laptop, switches the classic Power Plan.
/// - If `power_plan` is configured (e.g. `"high_performance"`) on a Modern Standby laptop that
///   only exposes `Balanced`, automatically falls back to setting the equivalent Windows Power
///   Mode Overlay (`Best Performance`) and cleanly restores the previous overlay on revert.
/// - If `power_mode` is explicitly configured, switches/restores the Power Mode Overlay directly.
pub fn reconcile(
    desired_plan: Option<&str>,
    desired_mode: Option<&str>,
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let mut changed = false;
    let mut fallback_overlay_spec: Option<&str> = None;

    match desired_plan {
        Some(spec) => match win32::resolve_power_plan_spec(spec) {
            Ok(target_guid) => {
                changed |= apply_classic_plan(spec, target_guid, state, dry_run);
            }
            Err(classic_err) => {
                // Classic scheme not installed on this machine (common on Modern Standby Win11 laptops).
                if desired_mode.is_none() && win32::resolve_power_overlay_spec(spec).is_ok() {
                    debug!(
                        "Classic power plan '{}' unavailable ({:#}); using Windows Power Mode Overlay fallback",
                        spec, classic_err
                    );
                    fallback_overlay_spec = Some(spec);
                } else {
                    warn!("Cannot resolve power plan '{}': {:#}", spec, classic_err);
                }
                changed |= revert_classic_plan(state, dry_run);
            }
        },
        None => {
            changed |= revert_classic_plan(state, dry_run);
        }
    }

    let effective_overlay = desired_mode.or(fallback_overlay_spec);
    match effective_overlay {
        Some(spec) => {
            changed |= apply_power_overlay(spec, state, dry_run);
        }
        None => {
            changed |= revert_power_overlay(state, dry_run);
        }
    }

    changed
}

fn apply_classic_plan(
    spec: &str,
    target_guid: windows::core::GUID,
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let current_guid = match win32::get_active_power_scheme() {
        Ok(g) => g,
        Err(e) => {
            warn!("Failed reading active power scheme: {:#}", e);
            return false;
        }
    };

    if current_guid == target_guid {
        debug!(
            "Power plan is already {} ('{}'); no switch needed",
            win32::guid_to_string(&target_guid),
            spec
        );
        return false;
    }

    let prev_str = win32::guid_to_string(&current_guid);
    let target_str = win32::guid_to_string(&target_guid);

    if dry_run {
        info!(
            "[dry-run] would switch power plan {} -> {} ('{}')",
            prev_str, target_str, spec
        );
        if state.previous_power_plan_guid.is_none() {
            state.previous_power_plan_guid = Some(prev_str);
            return true;
        }
        return false;
    }

    match win32::set_active_power_scheme(&target_guid) {
        Ok(()) => {
            info!("Switched power plan to '{}' ({})", spec, target_str);
            if state.previous_power_plan_guid.is_none() {
                state.previous_power_plan_guid = Some(prev_str);
                return true;
            }
            false
        }
        Err(e) => {
            warn!("Failed switching power plan to '{}': {:#}", spec, e);
            false
        }
    }
}

fn revert_classic_plan(state: &mut PersistedState, dry_run: bool) -> bool {
    let Some(prev_str) = state.previous_power_plan_guid.take() else {
        return false;
    };

    let prev_guid = match win32::parse_guid(&prev_str) {
        Ok(g) => g,
        Err(e) => {
            warn!(
                "Invalid stored previous power plan GUID '{}': {:#}",
                prev_str, e
            );
            return true;
        }
    };

    if dry_run {
        info!("[dry-run] would restore previous power plan {}", prev_str);
        return true;
    }

    if let Ok(current) = win32::get_active_power_scheme() {
        if current == prev_guid {
            debug!("Power plan is already restored to {}", prev_str);
            return true;
        }
    }

    match win32::set_active_power_scheme(&prev_guid) {
        Ok(()) => info!("Restored previous power plan ({})", prev_str),
        Err(e) => warn!(
            "Failed restoring previous power plan ({}): {:#}",
            prev_str, e
        ),
    }
    true
}

fn apply_power_overlay(spec: &str, state: &mut PersistedState, dry_run: bool) -> bool {
    let target_guid = match win32::resolve_power_overlay_spec(spec) {
        Ok(g) => g,
        Err(e) => {
            warn!("Cannot resolve power mode overlay '{}': {:#}", spec, e);
            return false;
        }
    };

    let current_guid = match win32::get_active_power_overlay() {
        Ok(g) => g,
        Err(e) => {
            debug!(
                "Power Mode Overlay unavailable on this Windows build ({:#}); skipping",
                e
            );
            return false;
        }
    };

    if current_guid == target_guid {
        debug!(
            "Power Mode Overlay is already {} ({}); no switch needed",
            win32::overlay_friendly_name(&target_guid),
            win32::guid_to_string(&target_guid)
        );
        return false;
    }

    let prev_str = win32::guid_to_string(&current_guid);
    let target_name = win32::overlay_friendly_name(&target_guid);
    let target_str = win32::guid_to_string(&target_guid);

    if dry_run {
        info!(
            "[dry-run] would switch Windows Power Mode Overlay {} -> {} ({})",
            win32::overlay_friendly_name(&current_guid),
            target_name,
            target_str
        );
        if state.previous_power_overlay_guid.is_none() {
            state.previous_power_overlay_guid = Some(prev_str);
            return true;
        }
        return false;
    }

    match win32::set_active_power_overlay(&target_guid) {
        Ok(()) => {
            info!(
                "Switched Windows Power Mode Overlay to {} ({})",
                target_name, target_str
            );
            if state.previous_power_overlay_guid.is_none() {
                state.previous_power_overlay_guid = Some(prev_str);
                return true;
            }
            false
        }
        Err(e) => {
            warn!(
                "Failed switching Windows Power Mode Overlay to '{}': {:#}",
                target_name, e
            );
            false
        }
    }
}

fn revert_power_overlay(state: &mut PersistedState, dry_run: bool) -> bool {
    let Some(prev_str) = state.previous_power_overlay_guid.take() else {
        return false;
    };

    let prev_guid = match win32::parse_guid(&prev_str) {
        Ok(g) => g,
        Err(e) => {
            warn!(
                "Invalid stored previous power overlay GUID '{}': {:#}",
                prev_str, e
            );
            return true;
        }
    };

    if dry_run {
        info!(
            "[dry-run] would restore previous Windows Power Mode Overlay {} ({})",
            win32::overlay_friendly_name(&prev_guid),
            prev_str
        );
        return true;
    }

    if let Ok(current) = win32::get_active_power_overlay() {
        if current == prev_guid {
            debug!("Power Mode Overlay is already restored to {}", prev_str);
            return true;
        }
    }

    match win32::set_active_power_overlay(&prev_guid) {
        Ok(()) => info!(
            "Restored previous Windows Power Mode Overlay ({} / {})",
            win32::overlay_friendly_name(&prev_guid),
            prev_str
        ),
        Err(e) => warn!(
            "Failed restoring previous Windows Power Mode Overlay ({}): {:#}",
            prev_str, e
        ),
    }
    true
}
