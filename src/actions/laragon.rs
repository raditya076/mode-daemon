use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use crate::config::Config;
use crate::detector::{normalize_dir_prefix, normalize_win_path};
use crate::state::{LaragonServiceKind, PersistedState, StoppedServiceSnapshot};
use crate::win32::{self, ProcessEntry};

pub fn reconcile(
    config: &Config,
    want_stop: bool,
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    if want_stop {
        stop_running_laragon_services(config, procs, state, dry_run)
    } else {
        restart_stopped_laragon_services(procs, state, dry_run)
    }
}

fn classify_service(exe_lower: &str) -> Option<LaragonServiceKind> {
    match exe_lower {
        "mysqld.exe" | "mariadbd.exe" => Some(LaragonServiceKind::Mysql),
        "httpd.exe" => Some(LaragonServiceKind::Apache),
        "nginx.exe" => Some(LaragonServiceKind::Nginx),
        "redis-server.exe" => Some(LaragonServiceKind::Redis),
        _ => None,
    }
}

fn stop_running_laragon_services(
    config: &Config,
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    let Some(laragon_root) = config.resolve_laragon_root() else {
        return false;
    };
    let root_prefix = normalize_dir_prefix(&laragon_root.to_string_lossy());
    let enabled_services: HashSet<String> = config
        .laragon
        .services
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    // Group live Laragon processes by executable path (Apache/Nginx spawn parent + workers).
    let mut grouped: HashMap<String, (LaragonServiceKind, PathBuf, Vec<u32>)> = HashMap::new();
    for p in procs {
        if !enabled_services.contains(&p.exe_name_lower) {
            continue;
        }
        let Some(kind) = classify_service(&p.exe_name_lower) else {
            continue;
        };
        let Some(full_path) = win32::query_process_image_path(p.pid) else {
            continue;
        };
        let norm = normalize_win_path(&full_path);
        if !norm.starts_with(&root_prefix) {
            continue;
        }
        grouped
            .entry(norm)
            .or_insert_with(|| (kind, full_path, Vec::new()))
            .2
            .push(p.pid);
    }

    if grouped.is_empty() {
        return false;
    }

    let timeout = Duration::from_secs(config.laragon.graceful_timeout_secs);
    let mut changed = false;

    // Stop order: stateless web servers first, then Redis, then MySQL cleanly.
    let mut items: Vec<_> = grouped.into_values().collect();
    items.sort_by_key(|(kind, _, _)| match kind {
        LaragonServiceKind::Apache => 0,
        LaragonServiceKind::Nginx => 1,
        LaragonServiceKind::Redis => 2,
        LaragonServiceKind::Mysql => 3,
    });

    for (kind, exe_path, pids) in items {
        let snapshot = build_restart_snapshot(&kind, &exe_path);
        if dry_run {
            info!(
                "[dry-run] would gracefully stop Laragon {:?} ({}, pids {:?})",
                kind,
                exe_path.display(),
                pids
            );
            record_snapshot(state, snapshot);
            changed = true;
            continue;
        }

        let stopped = match kind {
            LaragonServiceKind::Mysql => {
                stop_mysql_gracefully(config, &laragon_root, &exe_path, &pids, timeout)
            }
            LaragonServiceKind::Apache => {
                stop_apache_gracefully(&laragon_root, &exe_path, &pids, timeout)
            }
            LaragonServiceKind::Nginx => stop_nginx_gracefully(&exe_path, &pids, timeout),
            LaragonServiceKind::Redis => stop_redis_gracefully(&exe_path, &pids, timeout),
        };

        if stopped {
            info!("Gracefully stopped Laragon {:?} ({})", kind, exe_path.display());
            record_snapshot(state, snapshot);
            changed = true;
        } else {
            warn!(
                "Laragon {:?} ({}) did not stop within {:?}; leaving untouched to avoid corruption",
                kind,
                exe_path.display(),
                timeout
            );
        }
    }

    changed
}

fn record_snapshot(state: &mut PersistedState, snap: StoppedServiceSnapshot) {
    if !state
        .stopped_laragon_services
        .iter()
        .any(|existing| existing.exe_path == snap.exe_path)
    {
        state.stopped_laragon_services.push(snap);
    }
}

fn build_restart_snapshot(kind: &LaragonServiceKind, exe_path: &Path) -> StoppedServiceSnapshot {
    let bin_dir = exe_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut args = Vec::new();
    let working_dir = bin_dir.clone();

    match kind {
        LaragonServiceKind::Mysql => {
            // Laragon stores my.ini in `<mysql_ver>/my.ini` (parent of `bin/`).
            if let Some(mysql_root) = bin_dir.parent() {
                let my_ini = mysql_root.join("my.ini");
                if my_ini.exists() {
                    args.push(format!("--defaults-file={}", my_ini.display()));
                }
            }
        }
        LaragonServiceKind::Redis => {
            let conf = bin_dir.join("redis.windows.conf");
            if conf.exists() {
                args.push("redis.windows.conf".to_string());
            }
        }
        LaragonServiceKind::Apache | LaragonServiceKind::Nginx => {}
    }

    StoppedServiceSnapshot {
        kind: kind.clone(),
        exe_path: exe_path.to_path_buf(),
        working_dir,
        args,
    }
}

/// NEVER uses TerminateProcess on MySQL. Uses `mysqladmin shutdown`, then Laragon's `SendSignalCtrlC`.
fn stop_mysql_gracefully(
    config: &Config,
    laragon_root: &Path,
    mysqld_exe: &Path,
    pids: &[u32],
    timeout: Duration,
) -> bool {
    if let Some(bin_dir) = mysqld_exe.parent() {
        let mysqladmin = bin_dir.join("mysqladmin.exe");
        if mysqladmin.exists() {
            let mut args = vec!["-u".to_string(), config.laragon.mysql_user.clone()];
            if let Some(pw) = &config.laragon.mysql_password {
                if !pw.is_empty() {
                    args.push(format!("-p{}", pw));
                }
            }
            if let Some(port) = config.laragon.mysql_port {
                args.push("-P".to_string());
                args.push(port.to_string());
            }
            args.push("shutdown".to_string());

            match win32::run_hidden_with_timeout(&mysqladmin, &args, Some(bin_dir), timeout) {
                Ok((ok, out)) => {
                    debug!("mysqladmin shutdown ok={} out='{}'", ok, out);
                    if wait_until_pids_exit(pids, timeout) {
                        return true;
                    }
                }
                Err(e) => {
                    debug!("mysqladmin shutdown failed ({:#}); trying SendSignalCtrlC", e);
                }
            }
        }
    }

    // Fallback: Laragon's own graceful Ctrl-C signal helper (still safe for InnoDB flush).
    if send_laragon_ctrl_c(laragon_root, pids) {
        return wait_until_pids_exit(pids, timeout);
    }

    false
}

fn stop_apache_gracefully(
    laragon_root: &Path,
    _httpd_exe: &Path,
    pids: &[u32],
    timeout: Duration,
) -> bool {
    if send_laragon_ctrl_c(laragon_root, pids) && wait_until_pids_exit(pids, timeout) {
        return true;
    }

    // Graceful WM_CLOSE / taskkill without /F first
    for &pid in pids {
        let _ = win32::run_hidden_with_timeout(
            Path::new("taskkill.exe"),
            &["/PID".to_string(), pid.to_string()],
            None,
            Duration::from_secs(3),
        );
    }
    if wait_until_pids_exit(pids, Duration::from_secs(4)) {
        return true;
    }

    // Stateless Apache worker fallback if still lingering
    for &pid in pids {
        let _ = win32::run_hidden_with_timeout(
            Path::new("taskkill.exe"),
            &["/T".to_string(), "/F".to_string(), "/PID".to_string(), pid.to_string()],
            None,
            Duration::from_secs(3),
        );
    }
    wait_until_pids_exit(pids, Duration::from_secs(3))
}

fn stop_nginx_gracefully(nginx_exe: &Path, pids: &[u32], timeout: Duration) -> bool {
    let cwd = nginx_exe.parent();
    let _ = win32::run_hidden_with_timeout(
        nginx_exe,
        &["-s".to_string(), "quit".to_string()],
        cwd,
        Duration::from_secs(5),
    );
    if wait_until_pids_exit(pids, timeout) {
        return true;
    }
    let _ = win32::run_hidden_with_timeout(
        nginx_exe,
        &["-s".to_string(), "stop".to_string()],
        cwd,
        Duration::from_secs(5),
    );
    wait_until_pids_exit(pids, Duration::from_secs(4))
}

fn stop_redis_gracefully(redis_exe: &Path, pids: &[u32], timeout: Duration) -> bool {
    if let Some(dir) = redis_exe.parent() {
        let cli = dir.join("redis-cli.exe");
        if cli.exists() {
            let _ = win32::run_hidden_with_timeout(
                &cli,
                &["shutdown".to_string()],
                Some(dir),
                Duration::from_secs(5),
            );
            if wait_until_pids_exit(pids, timeout) {
                return true;
            }
        }
    }
    false
}

fn send_laragon_ctrl_c(laragon_root: &Path, pids: &[u32]) -> bool {
    let utils = laragon_root.join("bin").join("laragon").join("utils");
    let candidates = [
        utils.join("SendSignalCtrlC-x64.exe"),
        utils.join("SendSignal-x64.exe"),
        utils.join("SendSignalCtrlC.exe"),
    ];
    let Some(helper) = candidates.into_iter().find(|p| p.exists()) else {
        return false;
    };
    let mut sent = false;
    for &pid in pids {
        if win32::run_hidden_with_timeout(
            &helper,
            &[pid.to_string()],
            helper.parent(),
            Duration::from_secs(3),
        )
        .is_ok()
        {
            sent = true;
        }
    }
    sent
}

fn wait_until_pids_exit(pids: &[u32], timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        let Ok(live) = win32::snapshot_processes() else {
            return false;
        };
        let still_alive = pids
            .iter()
            .any(|pid| live.iter().any(|p| p.pid == *pid));
        if !still_alive {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn restart_stopped_laragon_services(
    procs: &[ProcessEntry],
    state: &mut PersistedState,
    dry_run: bool,
) -> bool {
    if state.stopped_laragon_services.is_empty() {
        return false;
    }

    let to_restart = std::mem::take(&mut state.stopped_laragon_services);

    // Collect currently running exe paths so we never double-start a service the user restarted manually.
    let mut running_paths: HashSet<String> = HashSet::new();
    for snap in &to_restart {
        let target_name = snap
            .exe_path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        for p in procs {
            if p.exe_name_lower == target_name {
                if let Some(path) = win32::query_process_image_path(p.pid) {
                    running_paths.insert(normalize_win_path(&path));
                }
            }
        }
    }

    // Restart MySQL & Redis before web servers.
    let mut ordered = to_restart;
    ordered.sort_by_key(|s| match s.kind {
        LaragonServiceKind::Mysql => 0,
        LaragonServiceKind::Redis => 1,
        LaragonServiceKind::Apache => 2,
        LaragonServiceKind::Nginx => 3,
    });

    for snap in ordered {
        let norm_target = normalize_win_path(&snap.exe_path);
        if running_paths.contains(&norm_target) {
            debug!(
                "Laragon {:?} ({}) is already running; skipping duplicate restart",
                snap.kind,
                snap.exe_path.display()
            );
            continue;
        }

        if dry_run {
            info!(
                "[dry-run] would restart Laragon {:?}: {} {:?}",
                snap.kind,
                snap.exe_path.display(),
                snap.args
            );
            continue;
        }

        if !snap.exe_path.exists() {
            warn!(
                "Cannot restart Laragon {:?}: binary missing at {}",
                snap.kind,
                snap.exe_path.display()
            );
            continue;
        }

        match win32::spawn_hidden_detached(&snap.exe_path, &snap.args, Some(&snap.working_dir)) {
            Ok(pid) => info!(
                "Restarted Laragon {:?} ({}, pid {})",
                snap.kind,
                snap.exe_path.display(),
                pid
            ),
            Err(e) => warn!(
                "Failed restarting Laragon {:?} ({}): {:#}",
                snap.kind,
                snap.exe_path.display(),
                e
            ),
        }
    }

    true
}
