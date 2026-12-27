use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB rotation threshold

struct FileAndStderrLogger {
    level: AtomicUsize,
    stderr_enabled: bool,
    log_path: PathBuf,
    file: Mutex<Option<File>>,
}

static LOGGER: OnceLock<FileAndStderrLogger> = OnceLock::new();

pub fn parse_level(s: &str) -> LevelFilter {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => LevelFilter::Off,
        "error" => LevelFilter::Error,
        "warn" | "warning" => LevelFilter::Warn,
        "debug" => LevelFilter::Debug,
        "trace" => LevelFilter::Trace,
        _ => LevelFilter::Info,
    }
}

pub fn init(log_path: PathBuf, level_str: &str, stderr_enabled: bool) {
    let level = parse_level(level_str);
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    rotate_if_oversized(&log_path);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();

    let logger = LOGGER.get_or_init(|| FileAndStderrLogger {
        level: AtomicUsize::new(level as usize),
        stderr_enabled,
        log_path: log_path.clone(),
        file: Mutex::new(file),
    });

    logger.level.store(level as usize, Ordering::Relaxed);
    let _ = log::set_logger(logger);
    log::set_max_level(level);
}

pub fn set_level(level_str: &str) {
    let level = parse_level(level_str);
    if let Some(logger) = LOGGER.get() {
        logger.level.store(level as usize, Ordering::Relaxed);
    }
    log::set_max_level(level);
}

fn rotate_if_oversized(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let backup = path.with_extension("log.old");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(path, backup);
        }
    }
}

fn local_timestamp() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let st = unsafe { GetLocalTime() };
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
        )
    }
    #[cfg(not(windows))]
    {
        "0000-00-00 00:00:00.000".to_string()
    }
}

impl Log for FileAndStderrLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let max = self.level.load(Ordering::Relaxed);
        (metadata.level() as usize) <= max
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let target = record.target();
        // Filter noisy external crate debug messages
        if !target.starts_with("mode_daemon") && record.level() > Level::Warn {
            return;
        }
        let line = format!(
            "[{}] {:5} [{}] {}\n",
            local_timestamp(),
            record.level(),
            target,
            record.args()
        );
        if self.stderr_enabled {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        if let Ok(mut guard) = self.file.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
                if let Ok(meta) = f.metadata() {
                    if meta.len() >= MAX_LOG_BYTES {
                        drop(guard.take());
                        rotate_if_oversized(&self.log_path);
                        *guard = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&self.log_path)
                            .ok();
                    }
                }
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.file.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = f.flush();
            }
        }
    }
}
