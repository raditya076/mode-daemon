use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{BOOL, GUID, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, FILETIME, HANDLE,
    HLOCAL, HWND, LPARAM, RECT,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{
    PowerEnumerate, PowerGetActiveScheme, PowerReadFriendlyName, PowerSetActiveScheme,
    ACCESS_SCHEME,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetPriorityClass, GetProcessIoCounters, GetProcessTimes, OpenProcess,
    ProcessPowerThrottling, QueryFullProcessImageNameW, SetPriorityClass, SetProcessInformation,
    BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, IO_COUNTERS, NORMAL_PRIORITY_CLASS,
    PROCESS_CREATION_FLAGS, PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};

use crate::config::EcoPriority;
use crate::state::ThrottledProcessSnapshot;

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Built-in well-known Windows Power Plan GUIDs.
pub const GUID_BALANCED: GUID = GUID::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e);
pub const GUID_HIGH_PERFORMANCE: GUID = GUID::from_u128(0x8c5e7fda_e8bf_4a96_9a85_a6e23a8c635c);
pub const GUID_POWER_SAVER: GUID = GUID::from_u128(0xa1841308_3541_4fab_bc81_f71556f20b4a);

/// Built-in Windows 10/11 Modern Standby Power Mode Overlay GUIDs (Settings > Power & battery > Power mode).
pub const GUID_OVERLAY_BALANCED: GUID = GUID::from_u128(0x00000000_0000_0000_0000_000000000000);
pub const GUID_OVERLAY_BALANCED_OEM: GUID =
    GUID::from_u128(0x3af9b8d9_7c97_431d_ad78_34a8bfea439f);
pub const GUID_OVERLAY_BEST_PERFORMANCE: GUID =
    GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238);
pub const GUID_OVERLAY_BETTER_BATTERY: GUID =
    GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a);

#[derive(Debug, Clone)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
    pub exe_name_lower: String,
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Acquires a per-user named mutex so two `mode-daemon` instances never fight over system state.
/// Returns `Ok(None)` if another instance is already running.
pub fn acquire_single_instance() -> Result<Option<SingleInstanceGuard>> {
    let name = to_wide("Local\\ModeDaemon_SingleInstance_v1");
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .context("CreateMutexW failed")?;
    let last_err = unsafe { GetLastError() };
    if last_err == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(SingleInstanceGuard { handle }))
}

pub fn to_wide(s: &str) -> Vec<u16> {
    OsString::from(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn snapshot_processes() -> Result<Vec<ProcessEntry>> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .context("CreateToolhelp32Snapshot failed")?;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = HandleGuard(snap);

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut results = Vec::with_capacity(256);
    if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe_name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let exe_name_lower = exe_name.to_ascii_lowercase();
            results.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                exe_name,
                exe_name_lower,
            });
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    Ok(results)
}

/// Read-only full image path lookup. Returns `None` cleanly for protected/system/anti-cheat processes.
pub fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 || pid == 4 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok.is_ok() && size > 0 {
        Some(PathBuf::from(OsString::from_wide(&buf[..size as usize])))
    } else {
        None
    }
}

fn query_creation_time_from_handle(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).ok()?;
    }
    Some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
}

/// Returns total read + write + other transfer bytes for a process (read-only).
pub fn query_process_io_bytes(pid: u32) -> Option<u64> {
    if pid == 0 || pid == 4 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut counters = IO_COUNTERS::default();
    let ok = unsafe { GetProcessIoCounters(handle, &mut counters) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok.is_ok() {
        Some(
            counters
                .ReadTransferCount
                .saturating_add(counters.WriteTransferCount)
                .saturating_add(counters.OtherTransferCount),
        )
    } else {
        None
    }
}

/// Returns PIDs that currently have at least one visible, non-minimized top-level window with non-zero area.
pub fn visible_window_pids() -> HashSet<u32> {
    let mut pids = HashSet::new();

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let width = rect.right - rect.left;
                let height = rect.bottom - rect.top;
                if width > 10 && height > 10 {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid != 0 {
                        let set = &mut *(lparam.0 as *mut HashSet<u32>);
                        set.insert(pid);
                    }
                }
            }
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut pids as *mut HashSet<u32> as isize));
    }
    pids
}

pub fn foreground_window_pid() -> Option<u32> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid != 0 {
        Some(pid)
    } else {
        None
    }
}

pub fn is_d3d_exclusive_fullscreen() -> bool {
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) => state == QUNS_RUNNING_D3D_FULL_SCREEN,
        Err(_) => false,
    }
}

/// Reads `HKCU\Software\Valve\Steam\RunningAppID` (`DWORD`). Returns `None` if unavailable.
pub fn read_steam_running_app_id() -> Option<u32> {
    read_hkcu_dword(r"Software\Valve\Steam", "RunningAppID")
}

pub fn read_steam_install_path() -> Option<PathBuf> {
    read_hkcu_string(r"Software\Valve\Steam", "SteamPath").map(PathBuf::from)
}

pub fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w = to_wide(subkey);
    let value_w = to_wide(value_name);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if status.is_err() {
        return None;
    }

    let mut value_type = REG_VALUE_TYPE::default();
    let mut data: u32 = 0;
    let mut data_len = std::mem::size_of::<u32>() as u32;
    let qstatus = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut value_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if qstatus.is_ok() && value_type == REG_DWORD {
        Some(data)
    } else {
        None
    }
}

pub fn read_hkcu_string(subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide(subkey);
    let value_w = to_wide(value_name);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if status.is_err() {
        return None;
    }

    let mut value_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    let probe = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut byte_len),
        )
    };
    if probe.is_err() || value_type != REG_SZ || byte_len == 0 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return None;
    }

    let mut buf = vec![0u16; (byte_len as usize / 2) + 1];
    let qstatus = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_w.as_ptr()),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if qstatus.is_err() {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// Checks Steam `appmanifest_*.acf` files across Steam library folders for active download/update flags.
pub fn is_steam_downloading(steam_dir: &Path) -> bool {
    let mut steamapps_dirs = Vec::new();
    let main_apps = steam_dir.join("steamapps");
    if main_apps.exists() {
        steamapps_dirs.push(main_apps.clone());
        let lib_vdf = main_apps.join("libraryfolders.vdf");
        if let Ok(content) = fs::read_to_string(&lib_vdf) {
            for line in content.lines() {
                if let Some(lib_path) = parse_vdf_kv(line, "path") {
                    let unescaped = lib_path.replace("\\\\", "\\");
                    let candidate = PathBuf::from(unescaped).join("steamapps");
                    if candidate.exists() && !steamapps_dirs.contains(&candidate) {
                        steamapps_dirs.push(candidate);
                    }
                }
            }
        }
    }

    // Active Steam transfer/patching StateFlags bits:
    // 0x200 UpdateStarted | 0x400 UpdateRunning | 0x10000 Reconfiguring | 0x20000 Validating
    // 0x40000 AddingFiles | 0x80000 Preallocating | 0x100000 Downloading | 0x200000 Staging | 0x400000 Committing
    const ACTIVE_FLAGS_MASK: u32 =
        0x200 | 0x400 | 0x10000 | 0x20000 | 0x40000 | 0x80000 | 0x100000 | 0x200000 | 0x400000;

    for dir in steamapps_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("appmanifest_") && name_str.ends_with(".acf") {
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    for line in content.lines() {
                        if let Some(flags_str) = parse_vdf_kv(line, "StateFlags") {
                            if let Ok(flags) = flags_str.parse::<u32>() {
                                if (flags & ACTIVE_FLAGS_MASK) != 0 {
                                    return true;
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
    false
}

fn parse_vdf_kv(line: &str, key: &str) -> Option<String> {
    let mut parts = line.split('"');
    let _before = parts.next()?;
    let k = parts.next()?;
    if !k.eq_ignore_ascii_case(key) {
        return None;
    }
    let _sep = parts.next()?;
    let val = parts.next()?;
    Some(val.to_string())
}

// ============================================================================
// Power Plan Win32 APIs
// ============================================================================

pub fn guid_to_string(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

pub fn parse_guid(s: &str) -> Result<GUID> {
    let cleaned = s.trim().trim_start_matches('{').trim_end_matches('}');
    let hex: String = cleaned.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        bail!("invalid GUID string '{}'", s);
    }
    let val = u128::from_str_radix(&hex, 16)
        .with_context(|| format!("invalid hex in GUID '{}'", s))?;
    Ok(GUID::from_u128(val))
}

pub fn get_active_power_scheme() -> Result<GUID> {
    let mut ptr: *mut GUID = std::ptr::null_mut();
    let err = unsafe { PowerGetActiveScheme(None, &mut ptr) };
    if err.is_err() || ptr.is_null() {
        bail!("PowerGetActiveScheme failed: {:?}", err);
    }
    let guid = unsafe { *ptr };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(ptr as *mut _)));
    }
    Ok(guid)
}

pub fn set_active_power_scheme(guid: &GUID) -> Result<()> {
    let err = unsafe { PowerSetActiveScheme(None, Some(guid as *const GUID)) };
    if err.is_err() {
        bail!(
            "PowerSetActiveScheme({}) failed: {:?}",
            guid_to_string(guid),
            err
        );
    }
    Ok(())
}

pub fn list_power_schemes() -> Vec<(GUID, String)> {
    let mut schemes = Vec::new();
    let mut index = 0u32;
    loop {
        let mut guid = GUID::zeroed();
        let mut size = std::mem::size_of::<GUID>() as u32;
        let err = unsafe {
            PowerEnumerate(
                None,
                None,
                None,
                ACCESS_SCHEME,
                index,
                Some(&mut guid as *mut GUID as *mut u8),
                &mut size,
            )
        };
        if err.is_err() {
            break;
        }
        let name = read_power_scheme_friendly_name(&guid).unwrap_or_else(|| guid_to_string(&guid));
        schemes.push((guid, name));
        index += 1;
    }
    schemes
}

fn read_power_scheme_friendly_name(guid: &GUID) -> Option<String> {
    let mut byte_len = 0u32;
    let _ = unsafe {
        PowerReadFriendlyName(None, Some(guid as *const GUID), None, None, None, &mut byte_len)
    };
    if byte_len == 0 {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let err = unsafe {
        PowerReadFriendlyName(
            None,
            Some(guid as *const GUID),
            None,
            None,
            Some(buf.as_mut_ptr()),
            &mut byte_len,
        )
    };
    if err.is_err() {
        return None;
    }
    let words: Vec<u16> = buf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = words.iter().position(|&c| c == 0).unwrap_or(words.len());
    Some(String::from_utf16_lossy(&words[..end]))
}

/// Resolves a classic Windows Power Plan alias or raw GUID, verifying it actually exists
/// in `list_power_schemes()` on this machine (so Modern Standby laptops lacking classic
/// High Performance cleanly trigger Power Mode Overlay fallback).
pub fn resolve_power_plan_spec(spec: &str) -> Result<GUID> {
    let trimmed = spec.trim();
    let available = list_power_schemes();

    if let Ok(g) = parse_guid(trimmed) {
        if available.is_empty() || available.iter().any(|(avail, _)| *avail == g) {
            return Ok(g);
        }
        bail!(
            "classic power plan GUID '{}' is not installed on this machine",
            trimmed
        );
    }

    let normalized = trimmed.to_ascii_lowercase().replace(['-', ' '], "_");

    // 1. Match against real enumerated scheme names on this machine.
    for (guid, name) in &available {
        let norm_name = name.to_ascii_lowercase().replace(['-', ' '], "_");
        if norm_name == normalized || norm_name.contains(&normalized) {
            return Ok(*guid);
        }
    }

    // 2. Match standard well-known GUIDs ONLY if registered on this machine.
    let well_known = match normalized.as_str() {
        "balanced" => Some(GUID_BALANCED),
        "high_performance" | "high" | "performance" => Some(GUID_HIGH_PERFORMANCE),
        "power_saver" | "powersaver" | "saver" => Some(GUID_POWER_SAVER),
        _ => None,
    };
    if let Some(g) = well_known {
        if available.is_empty() || available.iter().any(|(avail, _)| *avail == g) {
            return Ok(g);
        }
    }

    Err(anyhow!(
        "classic power plan '{}' not present on this machine (available: {:?})",
        spec,
        available
            .iter()
            .map(|(g, n)| format!("{} ({})", n, guid_to_string(g)))
            .collect::<Vec<_>>()
    ))
}

// ============================================================================
// Windows 10/11 Modern Standby Power Mode Overlay (powrprof.dll dynamic load)
// ============================================================================

pub fn overlay_friendly_name(guid: &GUID) -> &'static str {
    if *guid == GUID_OVERLAY_BEST_PERFORMANCE {
        "Best Performance"
    } else if *guid == GUID_OVERLAY_BETTER_BATTERY {
        "Best Power Efficiency"
    } else if *guid == GUID_OVERLAY_BALANCED || *guid == GUID_OVERLAY_BALANCED_OEM {
        "Balanced"
    } else {
        "Custom Overlay"
    }
}

pub fn resolve_power_overlay_spec(spec: &str) -> Result<GUID> {
    let trimmed = spec.trim();
    if let Ok(g) = parse_guid(trimmed) {
        return Ok(g);
    }
    let normalized = trimmed.to_ascii_lowercase().replace(['-', ' '], "_");
    match normalized.as_str() {
        "best_performance" | "high_performance" | "high" | "performance" | "max_performance" => {
            Ok(GUID_OVERLAY_BEST_PERFORMANCE)
        }
        "balanced" | "default" => Ok(GUID_OVERLAY_BALANCED),
        "best_power_efficiency" | "better_battery" | "power_saver" | "powersaver" | "efficiency" => {
            Ok(GUID_OVERLAY_BETTER_BATTERY)
        }
        _ => bail!(
            "unknown power mode overlay '{}' (use 'best_performance', 'balanced', 'best_power_efficiency', or a GUID)",
            spec
        ),
    }
}

/// Reads the active Windows 10/11 Power Mode Overlay via dynamically loaded `PowerGetActualOverlayScheme`.
pub fn get_active_power_overlay() -> Result<GUID> {
    type GetActualOverlayFn = unsafe extern "system" fn(*mut GUID) -> u32;
    let lib_w = to_wide("powrprof.dll");
    let module = unsafe { LoadLibraryW(PCWSTR(lib_w.as_ptr())) }
        .context("failed loading powrprof.dll")?;

    let proc = unsafe { GetProcAddress(module, PCSTR(b"PowerGetActualOverlayScheme\0".as_ptr())) };
    let Some(func_ptr) = proc else {
        unsafe {
            let _ = FreeLibrary(module);
        }
        bail!("PowerGetActualOverlayScheme not exported by powrprof.dll on this Windows version");
    };

    let func: GetActualOverlayFn = unsafe { std::mem::transmute(func_ptr) };
    let mut guid = GUID::zeroed();
    let status = unsafe { func(&mut guid as *mut GUID) };
    unsafe {
        let _ = FreeLibrary(module);
    }
    if status != 0 {
        bail!("PowerGetActualOverlayScheme failed with Win32 error {}", status);
    }
    Ok(guid)
}

/// Sets the Windows 10/11 Power Mode Overlay via dynamically loaded `PowerSetActiveOverlayScheme`.
pub fn set_active_power_overlay(guid: &GUID) -> Result<()> {
    type SetActiveOverlayFn = unsafe extern "system" fn(*const GUID) -> u32;
    let lib_w = to_wide("powrprof.dll");
    let module = unsafe { LoadLibraryW(PCWSTR(lib_w.as_ptr())) }
        .context("failed loading powrprof.dll")?;

    let proc = unsafe { GetProcAddress(module, PCSTR(b"PowerSetActiveOverlayScheme\0".as_ptr())) };
    let Some(func_ptr) = proc else {
        unsafe {
            let _ = FreeLibrary(module);
        }
        bail!("PowerSetActiveOverlayScheme not exported by powrprof.dll on this Windows version");
    };

    let func: SetActiveOverlayFn = unsafe { std::mem::transmute(func_ptr) };
    let status = unsafe { func(guid as *const GUID) };
    unsafe {
        let _ = FreeLibrary(module);
    }
    if status != 0 {
        bail!(
            "PowerSetActiveOverlayScheme({}) failed with Win32 error {}",
            guid_to_string(guid),
            status
        );
    }
    Ok(())
}

// ============================================================================
// Windows 11 EcoQoS (ProcessPowerThrottling) + Priority Snapshot/Restore
// ============================================================================

pub fn apply_eco_qos(
    pid: u32,
    exe_name: &str,
    eco_priority: EcoPriority,
) -> Result<ThrottledProcessSnapshot> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }
    .with_context(|| format!("OpenProcess(pid={}) failed", pid))?;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = HandleGuard(handle);

    let creation_time_100ns = query_creation_time_from_handle(handle).unwrap_or(0);
    let previous_priority_class = unsafe { GetPriorityClass(handle) };
    let previous_priority_class = if previous_priority_class == 0 {
        NORMAL_PRIORITY_CLASS.0
    } else {
        previous_priority_class
    };

    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    };

    unsafe {
        SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            &state as *const PROCESS_POWER_THROTTLING_STATE as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .with_context(|| format!("SetProcessInformation(EcoQoS ON, pid={}) failed", pid))?;

    let target_prio = match eco_priority {
        EcoPriority::BelowNormal => Some(BELOW_NORMAL_PRIORITY_CLASS),
        EcoPriority::Idle => Some(IDLE_PRIORITY_CLASS),
        EcoPriority::Keep => None,
    };
    if let Some(prio) = target_prio {
        let _ = unsafe { SetPriorityClass(handle, prio) };
    }

    Ok(ThrottledProcessSnapshot {
        pid,
        exe_name: exe_name.to_string(),
        creation_time_100ns,
        previous_priority_class,
    })
}

/// Restores EcoQoS off + original priority class ONLY if the PID is still the exact same process
/// instance (checked via `creation_time_100ns` to prevent PID-reuse bugs).
pub fn revert_eco_qos(snapshot: &ThrottledProcessSnapshot) -> Result<bool> {
    let Ok(handle) = (unsafe {
        OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            snapshot.pid,
        )
    }) else {
        return Ok(false);
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = HandleGuard(handle);

    if snapshot.creation_time_100ns != 0 {
        if let Some(actual_ct) = query_creation_time_from_handle(handle) {
            if actual_ct != snapshot.creation_time_100ns {
                return Ok(false);
            }
        }
    }

    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };

    let _ = unsafe {
        SetProcessInformation(
            handle,
            ProcessPowerThrottling,
            &state as *const PROCESS_POWER_THROTTLING_STATE as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };

    if snapshot.previous_priority_class != 0 {
        let _ = unsafe {
            SetPriorityClass(handle, PROCESS_CREATION_FLAGS(snapshot.previous_priority_class))
        };
    }

    Ok(true)
}

// ============================================================================
// Autostart (HKCU\Software\Microsoft\Windows\CurrentVersion\Run)
// ============================================================================

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "ModeDaemon";

pub fn is_autostart_enabled() -> bool {
    read_hkcu_string(RUN_KEY, AUTOSTART_VALUE_NAME).is_some()
}

pub fn set_autostart(enabled: bool, exe_path: &Path, config_path: Option<&Path>) -> Result<()> {
    let subkey_w = to_wide(RUN_KEY);
    let value_w = to_wide(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
        .ok()
        .context("failed opening HKCU Run key")?;
    }

    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
    let _guard = KeyGuard(hkey);

    if enabled {
        let cmd = match config_path {
            Some(cfg) => format!("\"{}\" --config \"{}\"", exe_path.display(), cfg.display()),
            None => format!("\"{}\"", exe_path.display()),
        };
        let cmd_w = to_wide(&cmd);
        let bytes = unsafe {
            std::slice::from_raw_parts(cmd_w.as_ptr() as *const u8, cmd_w.len() * 2)
        };
        unsafe {
            RegSetValueExW(hkey, PCWSTR(value_w.as_ptr()), Some(0), REG_SZ, Some(bytes))
                .ok()
                .context("failed writing autostart registry value")?;
        }
    } else {
        let _ = unsafe { RegDeleteValueW(hkey, PCWSTR(value_w.as_ptr())) };
    }
    Ok(())
}

// ============================================================================
// Hidden Subprocess Execution Helpers (zero CMD window flash)
// ============================================================================

pub fn run_hidden_with_timeout(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<(bool, String)> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed spawning {} {:?}", exe.display(), args))?;

    let start = Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) => {
                let output = child.wait_with_output()?;
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let combined = if stderr.is_empty() {
                    stdout
                } else if stdout.is_empty() {
                    stderr
                } else {
                    format!("{} | {}", stdout, stderr)
                };
                return Ok((status.success(), combined));
            }
            None => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("command {} timed out after {:?}", exe.display(), timeout);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

pub fn spawn_hidden_detached(exe: &Path, args: &[String], cwd: Option<&Path>) -> Result<u32> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("failed spawning detached {} {:?}", exe.display(), args))?;
    Ok(child.id())
}

pub fn open_path_with_shell(path: &Path) -> Result<()> {
    let mut cmd = Command::new("explorer.exe");
    cmd.arg(path).creation_flags(CREATE_NO_WINDOW);
    let _ = cmd.spawn();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_roundtrip() {
        let s = guid_to_string(&GUID_HIGH_PERFORMANCE);
        assert_eq!(s, "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c");
        let parsed = parse_guid(&s).unwrap();
        assert_eq!(parsed, GUID_HIGH_PERFORMANCE);
        let parsed_braced = parse_guid("{381B4222-F694-41F0-9685-FF5BB260DF2E}").unwrap();
        assert_eq!(parsed_braced, GUID_BALANCED);
    }

    #[test]
    fn parse_vdf_kv_extracts_state_flags() {
        assert_eq!(
            parse_vdf_kv("\t\"StateFlags\"\t\t\"1026\"", "StateFlags").as_deref(),
            Some("1026")
        );
        assert_eq!(
            parse_vdf_kv("\t\t\"path\"\t\t\"D:\\\\Steam\"", "path").as_deref(),
            Some("D:\\\\Steam")
        );
        assert!(parse_vdf_kv("\t\"name\"\t\t\"Cuphead\"", "StateFlags").is_none());
    }

    #[test]
    fn live_win32_process_power_and_eco_qos_roundtrip() {
        // 1. Live Toolhelp32 snapshot contains our own PID.
        let procs = snapshot_processes().expect("snapshot_processes should succeed");
        let self_pid = std::process::id();
        assert!(
            procs.iter().any(|p| p.pid == self_pid),
            "own pid {} missing from snapshot",
            self_pid
        );

        // 2. Live Windows Power Plan + Power Mode Overlay read & friendly name resolution (read-only).
        let active = get_active_power_scheme().expect("PowerGetActiveScheme should succeed");
        assert_eq!(guid_to_string(&active).len(), 36);
        let schemes = list_power_schemes();
        assert!(!schemes.is_empty(), "expected at least one Windows power plan");
        assert!(resolve_power_plan_spec("balanced").is_ok());
        assert_eq!(
            resolve_power_overlay_spec("high_performance").unwrap(),
            GUID_OVERLAY_BEST_PERFORMANCE
        );
        assert_eq!(
            resolve_power_overlay_spec("best_power_efficiency").unwrap(),
            GUID_OVERLAY_BETTER_BATTERY
        );
        if let Ok(overlay) = get_active_power_overlay() {
            assert_eq!(guid_to_string(&overlay).len(), 36);
        }

        // 3. Live Windows 11 EcoQoS apply + restore roundtrip on a harmless spawned child process.
        let mut child = Command::new("cmd.exe")
            .args(["/C", "ping -n 6 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dummy cmd child");
        let child_pid = child.id();

        let snap = apply_eco_qos(child_pid, "cmd.exe", EcoPriority::BelowNormal)
            .expect("apply_eco_qos should succeed on owned child");
        assert_ne!(snap.creation_time_100ns, 0);

        // Verify priority class actually changed to BELOW_NORMAL_PRIORITY_CLASS.
        let handle = unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, child_pid)
        }
        .expect("OpenProcess query");
        let prio_after_apply = unsafe { GetPriorityClass(handle) };
        assert_eq!(prio_after_apply, BELOW_NORMAL_PRIORITY_CLASS.0);

        // Revert and verify original priority class is restored!
        let restored = revert_eco_qos(&snap).expect("revert_eco_qos should succeed");
        assert!(restored);
        let prio_after_revert = unsafe { GetPriorityClass(handle) };
        unsafe {
            let _ = CloseHandle(handle);
        }
        assert_eq!(prio_after_revert, snap.previous_priority_class);

        let _ = child.kill();
        let _ = child.wait();
    }
}
