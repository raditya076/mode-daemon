use std::collections::HashSet;

use log::{debug, info};

use crate::config::Config;
use crate::state::PersistedState;
use crate::win32::{self, ProcessEntry};

pub fn reconcile(
    config: &Config,
    desired_exes: &[String],
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let desired_lower: HashSet<String> = desired_exes
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let live_pids: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
    let self_pid = std::process::id();

    let mut changed = false;

    // 1. Prune exited PIDs and revert PIDs no longer in desired_exes.
    let existing = std::mem::take(&mut state.throttled_pids);
    let mut kept = Vec::with_capacity(existing.len());
    let mut reverted_count = 0usize;

    for snap in existing {
        if !live_pids.contains(&snap.pid) {
            changed = true;
            continue;
        }
        if !desired_lower.contains(&snap.exe_name.to_ascii_lowercase()) {
            if dry_run {
                reverted_count += 1;
            } else if win32::revert_eco_qos(&snap).unwrap_or(false) {
                reverted_count += 1;
            }
            changed = true;
        } else {
            kept.push(snap);
        }
    }
    state.throttled_pids = kept;

    if reverted_count > 0 {
        info!(
            "{}Restored EcoQoS on {} background process(es)",
            if dry_run { "[dry-run] " } else { "" },
            reverted_count
        );
    }

    if desired_lower.is_empty() {
        return changed;
    }

    // 2. Incrementally apply EcoQoS to any matching live PID not yet throttled
    //    (covers newly spawned Chrome/Discord renderer tabs during Game Mode!).
    let already_throttled: HashSet<u32> = state.throttled_pids.iter().map(|s| s.pid).collect();
    let mut applied_count = 0usize;

    for p in procs {
        if p.pid == self_pid || already_throttled.contains(&p.pid) {
            continue;
        }
        if !desired_lower.contains(&p.exe_name_lower) {
            continue;
        }
        if dry_run {
            state
                .throttled_pids
                .push(crate::state::ThrottledProcessSnapshot {
                    pid: p.pid,
                    exe_name: p.exe_name.clone(),
                    creation_time_100ns: 0,
                    previous_priority_class: 0,
                });
            applied_count += 1;
            changed = true;
        } else {
            match win32::apply_eco_qos(p.pid, &p.exe_name, config.eco_qos.priority) {
                Ok(snap) => {
                    state.throttled_pids.push(snap);
                    applied_count += 1;
                    changed = true;
                }
                Err(e) => {
                    debug!(
                        "Skipping EcoQoS for {} (pid {}): {:#}",
                        p.exe_name, p.pid, e
                    );
                }
            }
        }
    }

    if applied_count > 0 {
        info!(
            "{}Applied EcoQoS ({:?}) to {} background process(es)",
            if dry_run { "[dry-run] " } else { "" },
            config.eco_qos.priority,
            applied_count
        );
    }

    changed
}
