//! Logging to logcat (stdout) and a rotating file beside the settings, so a crash on the tablet
//! leaves evidence the user can pull over USB (`adb shell cat …`).
//!
//! The desktop shell has its own richer logger (`apps/photocraft/src/logging.rs`); this is the
//! minimal equivalent with no extra dependencies.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;
use std::sync::OnceLock;

/// Keep the on-device log small enough to read over a slow link.
const MAX_BYTES: u64 = 2 * 1024 * 1024;

struct FileLogger {
    file: Mutex<Option<std::fs::File>>,
}

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{} [{}] {}: {}\n", chrono_lite(), record.level(), record.target(), record.args());
        // stdout is logcat (`adb logcat *:S RustStdoutStderr:E` picks it up).
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
        let mut slot = self.file.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(f) = slot.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        let mut slot = self.file.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(f) = slot.as_mut() {
            let _ = f.flush();
        }
    }
}

/// `YYYY-MM-DD HH:MM:SS.mmm` in UTC, from the system clock (no chrono dependency).
fn chrono_lite() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs();
    let ms = now.subsec_millis();
    let days = secs / 86_400;
    let (y, m, d) = civil_from_days(days as i64);
    let tod = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{ms:03}", tod / 3600, (tod % 3600) / 60, tod % 60)
}

/// Howard Hinnant's `civil_from_days` (public-domain algorithm): days since 1970 → (y, m, d).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Install the logger once (later calls are no-ops).
pub fn init() {
    static LOGGER: OnceLock<FileLogger> = OnceLock::new();
    let logger = LOGGER.get_or_init(|| {
        let file = crate::paths::config_dir().and_then(|dir| {
            let logs = dir.join("logs");
            rotate_and_open(&logs, &logs.join("photocraft.log"))
        });
        FileLogger { file: Mutex::new(file) }
    });
    // A second call (none is expected) must not panic on the already-installed logger.
    if log::set_logger(logger).is_err() {
        return;
    }
    log::set_max_level(log::LevelFilter::Info);
}

/// Rotate a log over 2 MiB to `photocraft.log.1`, then open the live file.
fn rotate_and_open(logs: &std::path::Path, path: &std::path::Path) -> Option<std::fs::File> {
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > MAX_BYTES
    {
        let _ = std::fs::remove_file(path.with_extension("log.1"));
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    let _ = std::fs::create_dir_all(logs);
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("photocraft: can't open {}: {e}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1)); // leap year start
        assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // leap day
        assert_eq!(civil_from_days(20_453), (2025, 12, 31));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
    }

    #[test]
    fn chrono_lite_formats() {
        let s = chrono_lite();
        assert_eq!(s.len(), 23, "{s}");
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], " ");
    }
}
