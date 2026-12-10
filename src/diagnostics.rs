//! Minimal process diagnostics: a size-capped text log and a panic hook.
//!
//! Logging is best-effort. A missing or unwritable log file disables output
//! instead of affecting the application. Callers must not pass document text
//! or other user content; log only lifecycle and error metadata.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    panic::{self, PanicHookInfo},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const LOG_DIR: &str = "logs";
const LOG_FILE: &str = "inkling.log";
const LOG_ARCHIVE: &str = "inkling.log.1";
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Level {
    Info,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Error => "ERROR",
        }
    }
}

static LOGGER: OnceLock<Mutex<Option<Logger>>> = OnceLock::new();

fn logger_cell() -> &'static Mutex<Option<Logger>> {
    LOGGER.get_or_init(|| Mutex::new(None))
}

/// Open `<data_dir>/logs/inkling.log`, enabling process logging.
///
/// Returns whether a log file is active. Initialization is best-effort and
/// never panics; if the directory or file cannot be created, logging becomes a
/// no-op. The panic hook is installed on the first call even when opening
/// fails, so panics remain visible through the previous hook.
pub(crate) fn init(data_dir: &Path) -> bool {
    let opened = Logger::open(data_dir, MAX_LOG_BYTES).ok();
    let active = opened.is_some();
    let mut options = logger_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *options = opened;
    drop(options);
    install_panic_hook();
    active
}

/// Append an informational record. Failures are ignored.
pub(crate) fn log_info(message: &str) {
    write(Level::Info, message);
}

/// Append an error record. Failures are ignored.
pub(crate) fn log_error(message: &str) {
    write(Level::Error, message);
}

fn write(level: Level, message: &str) {
    let Some(cell) = LOGGER.get() else {
        return;
    };
    // `try_lock` avoids a deadlock when a panic hook runs while the panicking
    // thread already holds the logger lock; the record is simply skipped.
    let Ok(mut options) = cell.try_lock() else {
        return;
    };
    let Some(logger) = options.as_mut() else {
        return;
    };
    let _ = logger.write(level, message);
}

struct Logger {
    file: Option<File>,
    path: PathBuf,
    bytes: u64,
    limit: u64,
}

impl Logger {
    fn open(data_dir: &Path, limit: u64) -> io::Result<Self> {
        // Create and harden the state directory before the log directory or
        // file exists, so an early crash cannot leave a world-readable log.
        ensure_private_dir(data_dir)?;
        let dir = data_dir.join(LOG_DIR);
        ensure_private_dir(&dir)?;
        let path = dir.join(LOG_FILE);
        let file = open_append(&path)?;
        let bytes = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        Ok(Self {
            file: Some(file),
            path,
            bytes,
            limit,
        })
    }

    fn write(&mut self, level: Level, message: &str) -> io::Result<()> {
        let record = format_record(level, message);
        let record_len = record.len() as u64;
        if self.bytes > 0 && self.bytes.saturating_add(record_len) > self.limit {
            self.rotate()?;
        }
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("log file is not open"));
        };
        file.write_all(record.as_bytes())?;
        file.flush()?;
        self.bytes = self.bytes.saturating_add(record_len);
        Ok(())
    }

    /// Keep one previous file at `inkling.log.1`.
    ///
    /// Rotation failures are ignored so the pending record is still appended.
    fn rotate(&mut self) -> io::Result<()> {
        // Close before renaming: Windows refuses to rename an open file.
        self.file.take();
        let archive = self.path.with_file_name(LOG_ARCHIVE);
        let _ = fs::remove_file(&archive);
        let _ = fs::rename(&self.path, &archive);
        let file = open_append(&self.path)?;
        self.bytes = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        self.file = Some(file);
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Create `path` and restrict it to the current user on Unix. Non-Unix hosts
/// rely on the platform's application-data ACLs.
fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn format_record(level: Level, message: &str) -> String {
    let mut record = String::with_capacity(message.len() + 48);
    record.push_str(&format_timestamp(SystemTime::now()));
    record.push(' ');
    record.push_str(level.as_str());
    record.push(' ');
    record.push_str(&sanitize(message));
    record.push('\n');
    record
}

/// Keep one record per line even if the message contains newlines.
fn sanitize(message: &str) -> String {
    if !message.contains('\n') && !message.contains('\r') {
        return message.to_owned();
    }
    message.replace('\r', "\\r").replace('\n', "\\n")
}

fn format_timestamp(now: SystemTime) -> String {
    let elapsed = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = elapsed.as_secs();
    let millis = elapsed.subsec_millis();
    let days = (seconds / 86_400) as i64;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        day_seconds / 3_600,
        (day_seconds % 3_600) / 60,
        day_seconds % 60,
    )
}

/// Convert days since 1970-01-01 to a civil UTC date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

fn install_panic_hook() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            write_panic_record(info);
            previous(info);
        }));
    });
}

fn write_panic_record(info: &PanicHookInfo<'_>) {
    let message = panic_payload(info);
    let location = info
        .location()
        .map(|location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        })
        .unwrap_or_else(|| "unknown location".to_owned());
    let thread = std::thread::current()
        .name()
        .map(str::to_owned)
        .unwrap_or_else(|| "<unnamed>".to_owned());
    write(
        Level::Error,
        &format!("panic: {message} at {location} (thread {thread})"),
    );
}

fn panic_payload(info: &PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{panic, sync::Mutex};

    /// Serializes tests that touch the process-wide logger and panic hook.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn read_log(data_dir: &Path) -> String {
        fs::read_to_string(data_dir.join(LOG_DIR).join(LOG_FILE)).unwrap_or_default()
    }

    #[test]
    fn records_include_timestamp_level_and_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = Logger::open(dir.path(), MAX_LOG_BYTES).unwrap();
        logger.write(Level::Info, "hello info").unwrap();
        logger.write(Level::Error, "hello error").unwrap();

        let contents = read_log(dir.path());
        let mut lines = contents.lines();
        let info = lines.next().expect("info record");
        let error = lines.next().expect("error record");
        assert!(info.contains(" INFO hello info"), "{info}");
        assert!(error.contains(" ERROR hello error"), "{error}");
        // ISO-8601 UTC timestamp precedes the level.
        assert!(info.contains('T') && info.ends_with("hello info"), "{info}");
        assert!(
            info.starts_with(|character: char| character.is_ascii_digit()),
            "{info}"
        );
    }

    #[test]
    fn log_rotates_when_size_limit_is_reached() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = Logger::open(dir.path(), 96).unwrap();
        for index in 0..10 {
            logger
                .write(
                    Level::Info,
                    &format!("rotation line {index} padding padding"),
                )
                .unwrap();
        }

        let archive = dir.path().join(LOG_DIR).join(LOG_ARCHIVE);
        assert!(archive.exists(), "archive should be created");
        let archived = fs::read_to_string(archive).unwrap();
        assert!(archived.contains("rotation line"), "{archived}");
        let current = read_log(dir.path());
        assert!(current.contains("rotation line"), "{current}");
        assert!(current.len() <= 96, "active log should respect the cap");
    }

    #[test]
    fn write_failure_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let mut logger = Logger::open(dir.path(), MAX_LOG_BYTES).unwrap();
        logger.file = None;
        assert!(logger.write(Level::Info, "no file").is_err());
    }

    #[test]
    fn unavailable_path_does_not_panic() {
        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        fs::write(&blocker, b"block").unwrap();

        assert!(!init(&blocker.join("nested")));
        log_info("logging is disabled");
        log_error("logging is disabled");
        assert!(!blocker.join("nested").join(LOG_DIR).exists());
    }

    #[cfg(unix)]
    #[test]
    fn log_dirs_and_files_are_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        assert!(init(&data));
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&data.join(LOG_DIR)), 0o700);
        assert_eq!(mode(&data.join(LOG_DIR).join(LOG_FILE)), 0o600);

        // A log left permissive by an older build is tightened on the next
        // launch too.
        let log_dir = data.join(LOG_DIR);
        let log_file = log_dir.join(LOG_FILE);
        fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&log_file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(init(&data));
        assert_eq!(mode(&log_dir), 0o700);
        assert_eq!(mode(&log_file), 0o600);
    }

    #[test]
    fn panic_hook_writes_panic_details() {
        let _guard = lock();
        let dir = tempfile::tempdir().unwrap();
        assert!(init(dir.path()));

        let result = panic::catch_unwind(|| panic!("diagnostics-panic-marker"));
        assert!(result.is_err());

        let contents = read_log(dir.path());
        assert!(contents.contains("ERROR"), "{contents}");
        assert!(
            contents.contains("panic: diagnostics-panic-marker"),
            "{contents}"
        );
        assert!(contents.contains("thread"), "{contents}");
    }
}
