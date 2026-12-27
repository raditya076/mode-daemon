use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{select, tick, unbounded, Receiver, Sender};
use log::{error, info, warn};
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, WM_APP, WM_QUIT,
};

use crate::actions::LiveActionExecutor;
use crate::config::{Config, ConfigWatcher};
use crate::detector::Detector;
use crate::engine::{EngineControl, EngineStatus, ProfileEngine};
use crate::logging;
use crate::state::StateStore;
use crate::win32;

const WM_APP_WAKE: u32 = WM_APP + 1;
const TRAY_GUID: u128 = 0x7e4d_19a2_4c31_4f8b_9a02_c5d6_0192_8b4a;

static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone)]
enum WorkerCommand {
    SetControl(EngineControl),
    ReloadConfig,
    Shutdown,
}

#[derive(Debug, Clone)]
enum UiUpdate {
    Status(EngineStatus),
    ProfilesChanged(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum IconState {
    Normal,
    Game,
    Focus,
    Paused,
}

pub struct TrayAppConfig {
    pub config: Config,
    pub config_path: PathBuf,
    pub state_path: PathBuf,
    pub log_path: PathBuf,
    pub dry_run: bool,
}

pub fn run_tray_daemon(app: TrayAppConfig) -> Result<()> {
    let main_tid = unsafe { GetCurrentThreadId() };
    MAIN_THREAD_ID.store(main_tid, Ordering::SeqCst);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    install_ctrl_handler();

    let (cmd_tx, cmd_rx) = unbounded::<WorkerCommand>();
    let (ui_tx, ui_rx) = unbounded::<UiUpdate>();

    // Dedicated menu event channel so Win32 loop wakes with 0ms latency and 0% idle CPU.
    let (menu_tx, menu_rx) = unbounded::<MenuEvent>();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let _ = menu_tx.send(event);
        wake_main_thread();
    })));

    let initial_profiles: Vec<String> = app
        .config
        .profiles
        .iter()
        .map(|p| p.name.clone())
        .collect();
    let autostart_initial = win32::is_autostart_enabled();

    let mut tray_ui = TrayUi::build(&initial_profiles, autostart_initial, app.dry_run)?;

    let config_path_for_menu = app.config_path.clone();
    let log_path_for_menu = app.log_path.clone();
    let dry_run = app.dry_run;

    // Spawn background polling & state-machine worker thread.
    let worker_handle = spawn_worker(app, cmd_rx, ui_tx);

    info!("System Tray ready (main thread id {})", main_tid);

    // Pure Win32 blocking message loop (0% idle CPU, instant wakeup on tray clicks or status changes).
    let mut msg = MSG::default();
    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }

        if msg.message == WM_APP_WAKE {
            drain_ui_updates(&ui_rx, &mut tray_ui);
            if drain_menu_events(
                &menu_rx,
                &mut tray_ui,
                &cmd_tx,
                &config_path_for_menu,
                &log_path_for_menu,
                dry_run,
            ) {
                break;
            }
            continue;
        }

        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Also drain any events queued synchronously during DispatchMessageW.
        drain_ui_updates(&ui_rx, &mut tray_ui);
        if drain_menu_events(
            &menu_rx,
            &mut tray_ui,
            &cmd_tx,
            &config_path_for_menu,
            &log_path_for_menu,
            dry_run,
        ) {
            break;
        }
    }

    // Clean shutdown: tell worker to revert all system changes and wait for it to finish.
    let _ = cmd_tx.send(WorkerCommand::Shutdown);
    if let Err(e) = worker_handle.join() {
        error!("Worker thread panicked during shutdown: {:?}", e);
    }
    drop(tray_ui);
    info!("mode-daemon exited cleanly");
    Ok(())
}

fn wake_main_thread() {
    let tid = MAIN_THREAD_ID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_APP_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

fn post_quit_main_thread() {
    let tid = MAIN_THREAD_ID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn install_ctrl_handler() {
    unsafe extern "system" fn handler(_ctrl_type: u32) -> windows::core::BOOL {
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
        post_quit_main_thread();
        windows::core::BOOL(1)
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handler), true);
    }
}

fn spawn_worker(
    app: TrayAppConfig,
    cmd_rx: Receiver<WorkerCommand>,
    ui_tx: Sender<UiUpdate>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("mode-daemon-worker".to_string())
        .spawn(move || {
            let mut config = app.config;
            let mut watcher = ConfigWatcher::new(app.config_path);
            let store = StateStore::new(app.state_path);
            let executor = LiveActionExecutor::new(app.dry_run);
            let mut engine = ProfileEngine::new(executor, store, app.dry_run);

            // 1. Crash recovery check before first live tick.
            if let Ok(procs) = win32::snapshot_processes() {
                engine.recover_stale_state_if_needed(&config, &procs);
            }

            let mut poll_ms = config.general.poll_interval_ms;
            let mut ticker = tick(Duration::from_millis(poll_ms));
            let mut last_status: Option<EngineStatus> = None;

            // Run an immediate initial tick so tray reflects live state right away.
            run_single_tick(&mut engine, &config, &ui_tx, &mut last_status);

            loop {
                select! {
                    recv(cmd_rx) -> msg => {
                        match msg {
                            Ok(WorkerCommand::SetControl(ctrl)) => {
                                engine.set_control(ctrl);
                                run_single_tick(&mut engine, &config, &ui_tx, &mut last_status);
                            }
                            Ok(WorkerCommand::ReloadConfig) => {
                                match watcher.force_reload() {
                                    Ok(new_cfg) => {
                                        info!("Reloaded config from {}", watcher.path().display());
                                        apply_reloaded_config(&mut config, new_cfg, &mut poll_ms, &mut ticker, &ui_tx);
                                        run_single_tick(&mut engine, &config, &ui_tx, &mut last_status);
                                    }
                                    Err(e) => {
                                        warn!("Config reload failed (keeping current config): {:#}", e);
                                    }
                                }
                            }
                            Ok(WorkerCommand::Shutdown) | Err(_) => {
                                break;
                            }
                        }
                    }
                    recv(ticker) -> _ => {
                        // Hot-reload config.toml automatically when saved on disk.
                        if let Some(reload_res) = watcher.poll_reload() {
                            match reload_res {
                                Ok(new_cfg) => {
                                    info!("Hot-reloaded modified config {}", watcher.path().display());
                                    apply_reloaded_config(&mut config, new_cfg, &mut poll_ms, &mut ticker, &ui_tx);
                                }
                                Err(e) => {
                                    warn!("Hot-reload ignored invalid config (keeping current): {:#}", e);
                                }
                            }
                        }
                        run_single_tick(&mut engine, &config, &ui_tx, &mut last_status);
                    }
                }
            }

            let procs = win32::snapshot_processes().unwrap_or_default();
            engine.shutdown_and_revert(&config, &procs);
        })
        .expect("failed spawning mode-daemon worker thread")
}

fn apply_reloaded_config(
    config: &mut Config,
    new_cfg: Config,
    poll_ms: &mut u64,
    ticker: &mut Receiver<Instant>,
    ui_tx: &Sender<UiUpdate>,
) {
    let old_names: Vec<String> = config.profiles.iter().map(|p| p.name.clone()).collect();
    let new_names: Vec<String> = new_cfg.profiles.iter().map(|p| p.name.clone()).collect();
    logging::set_level(&new_cfg.general.log_level);
    if new_cfg.general.poll_interval_ms != *poll_ms {
        *poll_ms = new_cfg.general.poll_interval_ms;
        *ticker = tick(Duration::from_millis(*poll_ms));
    }
    *config = new_cfg;
    if old_names != new_names {
        let _ = ui_tx.send(UiUpdate::ProfilesChanged(new_names));
        wake_main_thread();
    }
}

fn run_single_tick(
    engine: &mut ProfileEngine<LiveActionExecutor>,
    config: &Config,
    ui_tx: &Sender<UiUpdate>,
    last_status: &mut Option<EngineStatus>,
) {
    let snapshot = match Detector::capture_system_snapshot(config) {
        Ok(s) => s,
        Err(e) => {
            warn!("Failed capturing system snapshot: {:#}", e);
            return;
        }
    };
    let status = engine.tick(config, &snapshot, Instant::now());
    if last_status.as_ref() != Some(&status) {
        *last_status = Some(status.clone());
        let _ = ui_tx.send(UiUpdate::Status(status));
        wake_main_thread();
    }
}

fn drain_ui_updates(ui_rx: &Receiver<UiUpdate>, tray_ui: &mut TrayUi) {
    while let Ok(update) = ui_rx.try_recv() {
        match update {
            UiUpdate::Status(status) => tray_ui.apply_status(&status),
            UiUpdate::ProfilesChanged(names) => tray_ui.rebuild_menu(&names),
        }
    }
}

/// Returns `true` when the user clicked Exit.
fn drain_menu_events(
    menu_rx: &Receiver<MenuEvent>,
    tray_ui: &mut TrayUi,
    cmd_tx: &Sender<WorkerCommand>,
    config_path: &PathBuf,
    log_path: &PathBuf,
    dry_run: bool,
) -> bool {
    while let Ok(ev) = menu_rx.try_recv() {
        if ev.id == tray_ui.id_auto {
            let _ = cmd_tx.send(WorkerCommand::SetControl(EngineControl::Auto));
        } else if ev.id == tray_ui.id_pause {
            let _ = cmd_tx.send(WorkerCommand::SetControl(EngineControl::Paused));
        } else if let Some(profile_name) = tray_ui.force_profile_ids.get(&ev.id) {
            let _ = cmd_tx.send(WorkerCommand::SetControl(EngineControl::ForcedProfile(
                profile_name.clone(),
            )));
        } else if ev.id == tray_ui.id_reload {
            let _ = cmd_tx.send(WorkerCommand::ReloadConfig);
        } else if ev.id == tray_ui.id_open_config {
            let _ = win32::open_path_with_shell(config_path);
        } else if ev.id == tray_ui.id_open_log {
            let _ = win32::open_path_with_shell(log_path);
        } else if ev.id == tray_ui.id_autostart {
            let next = !tray_ui.autostart_enabled;
            if dry_run {
                info!("[dry-run] would set Start with Windows = {}", next);
                tray_ui.set_autostart_checked(next);
            } else if let Ok(exe) = std::env::current_exe() {
                match win32::set_autostart(next, &exe, Some(config_path)) {
                    Ok(()) => {
                        info!("Start with Windows set to {}", next);
                        tray_ui.set_autostart_checked(next);
                    }
                    Err(e) => {
                        warn!("Failed updating Start with Windows: {:#}", e);
                        tray_ui.set_autostart_checked(tray_ui.autostart_enabled);
                    }
                }
            }
        } else if ev.id == tray_ui.id_exit {
            return true;
        }
    }
    false
}

struct TrayUi {
    tray_icon: TrayIcon,
    status_item: MenuItem,
    effects_item: MenuItem,
    auto_item: CheckMenuItem,
    pause_item: CheckMenuItem,
    autostart_item: CheckMenuItem,
    force_profile_items: HashMap<String, CheckMenuItem>,
    force_profile_ids: HashMap<MenuId, String>,
    id_auto: MenuId,
    id_pause: MenuId,
    id_reload: MenuId,
    id_open_config: MenuId,
    id_open_log: MenuId,
    id_autostart: MenuId,
    id_exit: MenuId,
    autostart_enabled: bool,
    dry_run: bool,
    current_icon: IconState,
    icons: Arc<HashMap<IconState, Icon>>,
    last_status: Option<EngineStatus>,
}

impl TrayUi {
    fn build(profiles: &[String], autostart_enabled: bool, dry_run: bool) -> Result<Self> {
        let mut icon_map = HashMap::new();
        icon_map.insert(IconState::Normal, make_badge_icon(IconState::Normal)?);
        icon_map.insert(IconState::Game, make_badge_icon(IconState::Game)?);
        icon_map.insert(IconState::Focus, make_badge_icon(IconState::Focus)?);
        icon_map.insert(IconState::Paused, make_badge_icon(IconState::Paused)?);
        let icons = Arc::new(icon_map);

        let built = build_menu(profiles, autostart_enabled, dry_run)?;
        let tooltip = if dry_run {
            "mode-daemon [DRY-RUN] — Normal"
        } else {
            "mode-daemon — Normal"
        };

        let tray_icon = TrayIconBuilder::new()
            .with_guid(TRAY_GUID)
            .with_menu(Box::new(built.menu))
            .with_menu_on_left_click(true)
            .with_tooltip(tooltip)
            .with_icon(icons[&IconState::Normal].clone())
            .build()
            .context("failed creating Windows System Tray icon")?;

        Ok(Self {
            tray_icon,
            status_item: built.status_item,
            effects_item: built.effects_item,
            auto_item: built.auto_item,
            pause_item: built.pause_item,
            autostart_item: built.autostart_item,
            force_profile_items: built.force_profile_items,
            force_profile_ids: built.force_profile_ids,
            id_auto: built.id_auto,
            id_pause: built.id_pause,
            id_reload: built.id_reload,
            id_open_config: built.id_open_config,
            id_open_log: built.id_open_log,
            id_autostart: built.id_autostart,
            id_exit: built.id_exit,
            autostart_enabled,
            dry_run,
            current_icon: IconState::Normal,
            icons,
            last_status: None,
        })
    }

    fn rebuild_menu(&mut self, profiles: &[String]) {
        if let Ok(built) = build_menu(profiles, self.autostart_enabled, self.dry_run) {
            self.tray_icon.set_menu(Some(Box::new(built.menu)));
            self.status_item = built.status_item;
            self.effects_item = built.effects_item;
            self.auto_item = built.auto_item;
            self.pause_item = built.pause_item;
            self.autostart_item = built.autostart_item;
            self.force_profile_items = built.force_profile_items;
            self.force_profile_ids = built.force_profile_ids;
            self.id_auto = built.id_auto;
            self.id_pause = built.id_pause;
            self.id_reload = built.id_reload;
            self.id_open_config = built.id_open_config;
            self.id_open_log = built.id_open_log;
            self.id_autostart = built.id_autostart;
            self.id_exit = built.id_exit;
            if let Some(st) = self.last_status.clone() {
                self.apply_status(&st);
            }
        }
    }

    fn set_autostart_checked(&mut self, enabled: bool) {
        self.autostart_enabled = enabled;
        self.autostart_item.set_checked(enabled);
    }

    fn apply_status(&mut self, status: &EngineStatus) {
        self.last_status = Some(status.clone());

        let mode_label = match (&status.control, &status.active_profile) {
            (EngineControl::Paused, _) => "Paused (Normal)".to_string(),
            (_, Some(name)) => name.to_uppercase(),
            (_, None) => "Normal".to_string(),
        };

        let status_line = if status.reason.is_empty() || status.reason == "Idle" {
            format!("Status: {}", mode_label)
        } else {
            format!("Status: {} ({})", mode_label, status.reason)
        };
        self.status_item.set_text(status_line);

        // Build compact summary of active optimizations.
        let mut effects = Vec::new();
        if status.wallpaper_paused {
            effects.push("Wallpaper paused".to_string());
        }
        if status.power_plan_switched {
            effects.push("Power Plan".to_string());
        }
        if status.laragon_stopped_count > 0 {
            effects.push(format!("Laragon({})", status.laragon_stopped_count));
        }
        if status.throttled_count > 0 {
            effects.push(format!("EcoQoS({})", status.throttled_count));
        }
        if status.tamed_count > 0 {
            effects.push(format!("Tamer({})", status.tamed_count));
        }
        let effects_line = if effects.is_empty() {
            "Active: None".to_string()
        } else {
            format!("Active: {}", effects.join(" | "))
        };
        self.effects_item.set_text(&effects_line);

        // Update radio-style checkmarks.
        self.auto_item
            .set_checked(status.control == EngineControl::Auto);
        self.pause_item
            .set_checked(status.control == EngineControl::Paused);
        for (name, item) in &self.force_profile_items {
            let checked = matches!(&status.control, EngineControl::ForcedProfile(p) if p.eq_ignore_ascii_case(name));
            item.set_checked(checked);
        }

        // Update tray tooltip (Windows caps tooltips around 127 chars).
        let prefix = if self.dry_run {
            "mode-daemon [DRY-RUN]"
        } else {
            "mode-daemon"
        };
        let mut tooltip = format!("{} — {}\n{}", prefix, mode_label, effects_line);
        if tooltip.len() > 120 {
            tooltip.truncate(120);
        }
        let _ = self.tray_icon.set_tooltip(Some(tooltip));

        // Update dynamic icon badge when visual mode changes.
        let desired_icon = match (&status.control, status.active_profile.as_deref()) {
            (EngineControl::Paused, _) => IconState::Paused,
            (_, Some(p)) if p.eq_ignore_ascii_case("game") => IconState::Game,
            (_, Some(_)) => IconState::Focus,
            (_, None) => IconState::Normal,
        };
        if desired_icon != self.current_icon {
            if let Some(icon) = self.icons.get(&desired_icon) {
                let _ = self.tray_icon.set_icon(Some(icon.clone()));
                self.current_icon = desired_icon;
            }
        }
    }
}

struct BuiltMenu {
    menu: Menu,
    status_item: MenuItem,
    effects_item: MenuItem,
    auto_item: CheckMenuItem,
    pause_item: CheckMenuItem,
    autostart_item: CheckMenuItem,
    force_profile_items: HashMap<String, CheckMenuItem>,
    force_profile_ids: HashMap<MenuId, String>,
    id_auto: MenuId,
    id_pause: MenuId,
    id_reload: MenuId,
    id_open_config: MenuId,
    id_open_log: MenuId,
    id_autostart: MenuId,
    id_exit: MenuId,
}

fn build_menu(profiles: &[String], autostart_enabled: bool, dry_run: bool) -> Result<BuiltMenu> {
    let menu = Menu::new();

    let header = if dry_run {
        "Status: Normal [DRY-RUN]"
    } else {
        "Status: Normal"
    };
    let status_item = MenuItem::new(header, false, None);
    let effects_item = MenuItem::new("Active: None", false, None);
    let auto_item = CheckMenuItem::new("Mode: Auto (Smart Detect)", true, true, None);
    let pause_item = CheckMenuItem::new("Pause Automation (Normal)", true, false, None);

    let force_sub = Submenu::new("Force Profile", true);
    let mut force_profile_items = HashMap::new();
    let mut force_profile_ids = HashMap::new();
    for name in profiles {
        let label = format!("Force {}", name);
        let item = CheckMenuItem::new(label, true, false, None);
        let id = item.id().clone();
        force_sub.append(&item)?;
        force_profile_ids.insert(id, name.clone());
        force_profile_items.insert(name.clone(), item);
    }

    let reload_item = MenuItem::new("Reload config.toml", true, None);
    let open_config_item = MenuItem::new("Open config.toml", true, None);
    let open_log_item = MenuItem::new("Open Log File", true, None);
    let autostart_item = CheckMenuItem::new("Start with Windows", true, autostart_enabled, None);
    // Double ampersand escapes Win32 mnemonic so menu displays "Exit & Restore All".
    let exit_item = MenuItem::new("Exit && Restore All", true, None);

    menu.append_items(&[
        &status_item,
        &effects_item,
        &PredefinedMenuItem::separator(),
        &auto_item,
        &pause_item,
        &force_sub,
        &PredefinedMenuItem::separator(),
        &reload_item,
        &open_config_item,
        &open_log_item,
        &PredefinedMenuItem::separator(),
        &autostart_item,
        &PredefinedMenuItem::separator(),
        &exit_item,
    ])?;

    Ok(BuiltMenu {
        id_auto: auto_item.id().clone(),
        id_pause: pause_item.id().clone(),
        id_reload: reload_item.id().clone(),
        id_open_config: open_config_item.id().clone(),
        id_open_log: open_log_item.id().clone(),
        id_autostart: autostart_item.id().clone(),
        id_exit: exit_item.id().clone(),
        menu,
        status_item,
        effects_item,
        auto_item,
        pause_item,
        autostart_item,
        force_profile_items,
        force_profile_ids,
    })
}

/// Procedurally renders a crisp 32x32 anti-aliased RGBA tray badge icon (zero external icon assets).
fn make_badge_icon(state: IconState) -> Result<Icon> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    let (fill, ring) = match state {
        IconState::Normal => ([24u8, 168, 120], [110u8, 231, 183]), // Emerald green
        IconState::Game => ([232u8, 65, 58], [255u8, 168, 102]),    // Vivid crimson/amber
        IconState::Focus => ([99u8, 102, 241], [165u8, 180, 252]),  // Indigo focus
        IconState::Paused => ([100u8, 116, 139], [203u8, 213, 225]), // Slate gray
    };

    let center = (SIZE as f32 - 1.0) * 0.5;
    let outer_r = 14.2f32;
    let ring_inner_r = 11.4f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            let mut col = [0u8; 4];
            if dist <= outer_r + 0.8 {
                let alpha = ((outer_r + 0.8 - dist).clamp(0.0, 1.0) * 255.0) as u8;
                let base = if dist >= ring_inner_r { ring } else { fill };
                col = [base[0], base[1], base[2], alpha];

                // Draw a crisp inner symbol per state.
                let is_glyph = match state {
                    IconState::Normal => dist <= 4.0,
                    IconState::Game => {
                        // Bold diamond / play-core glyph
                        (dx.abs() + dy.abs()) <= 6.2
                    }
                    IconState::Focus => {
                        // Inner ring
                        dist >= 4.0 && dist <= 6.6
                    }
                    IconState::Paused => {
                        // Two vertical pause bars
                        dy.abs() <= 5.2 && ((dx >= -4.8 && dx <= -1.6) || (dx >= 1.6 && dx <= 4.8))
                    }
                };
                if is_glyph && dist < ring_inner_r {
                    col = [255, 255, 255, 255];
                }
            }

            let idx = (y * SIZE + x) * 4;
            rgba[idx..idx + 4].copy_from_slice(&col);
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).context("failed building RGBA tray icon")
}
