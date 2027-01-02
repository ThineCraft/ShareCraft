//! `sharecraft-server --settings <file> service`: running as the Windows service
//! [`SERVICE_NAME`], which the installer registers. The service manager's `Stop` and `Shutdown`
//! end serving through [`serve_until`](crate::serve_until). What the server prints goes to a
//! file for each day in the `logs` folder beside the settings file, kept for [`KEEP_LOG_DAYS`]
//! days, and a failure to start also to the Windows Application event log.
//!
//! `sharecraft-server scanner-service --port <port>` is the stand-in scanner's service (see
//! [`standin_scanner`](crate::standin_scanner)); it has no settings and no log file.
//!
//! ShareCraft's own PostgreSQL is not started here: it runs as a Windows service of its own.
//! The names of the log files are worked out on every system, so that they are tested on every
//! system; everything else is Windows only.

use std::path::{Path, PathBuf};

use time::Date;

#[cfg(windows)]
mod run;
#[cfg(windows)]
mod scanner;
#[cfg(windows)]
mod win32;

#[cfg(windows)]
pub use run::run_service;
#[cfg(windows)]
pub use scanner::run_scanner_service;

/// The name of the Windows service, and of the source of its event log entries.
pub const SERVICE_NAME: &str = "ShareCraft";

/// How many days a log file is kept after the day it holds.
pub const KEEP_LOG_DAYS: u32 = 30;

/// The start of the name of the server's own log files.
pub(crate) const LOG_PREFIX: &str = "sharecraft-";
/// The end of the name of the server's own log files.
pub(crate) const LOG_SUFFIX: &str = ".log";

/// The log file in the folder `logs` for the day `date`: `sharecraft-YYYY-MM-DD.log`.
#[must_use]
pub fn log_file_for(logs: &Path, date: Date) -> PathBuf {
    logs.join(format!(
        "{LOG_PREFIX}{:04}-{:02}-{:02}{LOG_SUFFIX}",
        date.year(),
        u8::from(date.month()),
        date.day()
    ))
}

/// The day the log file called `name` holds, if it is one of ours.
#[cfg(any(windows, test))]
fn log_date(name: &str) -> Option<Date> {
    let day = name.strip_prefix(LOG_PREFIX)?.strip_suffix(LOG_SUFFIX)?;
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]").ok()?;
    Date::parse(day, &format).ok()
}

/// Removes the log files in `logs` whose day is more than [`KEEP_LOG_DAYS`] before `today`, and
/// nothing else. A file that cannot be removed is left for the next time.
#[cfg(any(windows, test))]
fn sweep_logs(logs: &Path, today: Date) {
    let Ok(entries) = std::fs::read_dir(logs) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .file_name()
            .to_str()
            .and_then(log_date)
            .is_some_and(|day| (today - day).whole_days() > i64::from(KEEP_LOG_DAYS));
        if old && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use time::Month;

    fn day(year: i32, month: Month, day: u8) -> Date {
        Date::from_calendar_date(year, month, day).unwrap()
    }

    #[test]
    fn a_log_file_is_named_after_its_day() {
        assert_eq!(
            log_file_for(Path::new("C:/x/logs"), day(2026, Month::December, 28)),
            Path::new("C:/x/logs/sharecraft-2026-12-28.log")
        );
        assert_eq!(
            log_file_for(Path::new("logs"), day(2027, Month::January, 2)),
            Path::new("logs/sharecraft-2027-01-02.log")
        );
    }

    #[test]
    fn the_sweep_removes_old_logs_and_nothing_else() {
        let folder = tempfile::tempdir().unwrap();
        // 30 days before 28 December is 28 November: that day's file is still kept.
        let gone = ["sharecraft-2026-11-27.log", "sharecraft-2025-12-28.log"];
        let kept = [
            "sharecraft-2026-11-28.log",
            "sharecraft-2026-12-28.log",
            "sharecraft-2027-01-05.log",
            "sharecraft-2025-01-01.log.bak",
            "sharecraft-2025-01-01.txt",
            "sharecraft-old.log",
            "sharecraft-2025-13-01.log",
            "other-2025-01-01.log",
            "notes.txt",
        ];
        for name in gone.iter().chain(&kept) {
            std::fs::write(folder.path().join(name), "x").unwrap();
        }
        // A folder with a log's name is not a log.
        std::fs::create_dir(folder.path().join("sharecraft-2025-02-02.log")).unwrap();

        sweep_logs(folder.path(), day(2026, Month::December, 28));

        for name in gone {
            assert!(!folder.path().join(name).exists(), "{name} is still there");
        }
        for name in kept {
            assert!(folder.path().join(name).exists(), "{name} was removed");
        }
        assert!(folder.path().join("sharecraft-2025-02-02.log").is_dir());
    }
}
