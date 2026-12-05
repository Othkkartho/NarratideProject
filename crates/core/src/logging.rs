//! File-backed error logging into `./log/` in the current working directory.
//!
//! Creates `./log/error-YYYY-MM-DD.log` lazily when an error actually occurs,
//! integrates with `tracing_subscriber` via [`ErrorFileLayer`], and provides a
//! panic hook and log inspection summary for the Desktop Settings view and CLI.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

static LOG_WRITE_LOCK: Mutex<()> = Mutex::new(());
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

/// Summary of the `./log/` directory and the latest error log tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorLogSummary {
    pub log_dir: String,
    pub files: Vec<String>,
    pub latest_tail: String,
}

/// Returns `<current_working_dir>/log`.
pub fn default_log_dir() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("log")
}

/// Writes an error entry to `<log_dir>/error-YYYY-MM-DD.log`, creating `log_dir` lazily.
///
/// Best-effort: never panics or propagates I/O errors to callers.
pub fn log_error_to_dir(log_dir: &Path, context: &str, message: &str) {
    let (date, timestamp) = utc_date_and_timestamp(SystemTime::now());
    let file_path = log_dir.join(format!("error-{date}.log"));
    let clean_ctx = if context.trim().is_empty() {
        "app"
    } else {
        context.trim()
    };
    let clean_msg = message.replace('\r', "");

    let _guard = LOG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if fs::create_dir_all(log_dir).is_err() {
        return;
    }
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)
    else {
        return;
    };
    let _ = writeln!(file, "[{timestamp}] [ERROR] [{clean_ctx}] {clean_msg}");
}

/// Writes an error entry to `<current_working_dir>/log/error-YYYY-MM-DD.log`.
pub fn log_error(context: &str, message: &str) {
    log_error_to_dir(&default_log_dir(), context, message);
}

/// Installs a process-wide panic hook that records panics to `./log/` before delegating.
pub fn install_panic_hook() {
    install_panic_hook_for_dir(default_log_dir());
}

/// Installs a panic hook targeting an explicit `log_dir` (idempotent across calls).
pub fn install_panic_hook_for_dir(log_dir: PathBuf) {
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "unknown panic payload".to_string()
            };
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown location".to_string());

            log_error_to_dir(&log_dir, "panic", &format!("{payload} (at {location})"));
            prev(info);
        }));
    });
}

/// Lists error log files under `log_dir` and returns the last `max_lines` of the newest file.
pub fn inspect_error_logs(log_dir: &Path, max_lines: usize) -> ErrorLogSummary {
    let dir_display = log_dir.display().to_string();
    let Ok(entries) = fs::read_dir(log_dir) else {
        return ErrorLogSummary {
            log_dir: dir_display,
            files: Vec::new(),
            latest_tail: String::new(),
        };
    };

    let mut files: Vec<String> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_string();
            name.ends_with(".log").then_some(name)
        })
        .collect();
    files.sort();
    files.reverse();

    let latest_tail = files
        .first()
        .and_then(|name| fs::read_to_string(log_dir.join(name)).ok())
        .map(|content| {
            let lines: Vec<&str> = content.lines().collect();
            let keep = max_lines.max(1);
            let start = lines.len().saturating_sub(keep);
            lines[start..].join("\n")
        })
        .unwrap_or_default();

    ErrorLogSummary {
        log_dir: dir_display,
        files,
        latest_tail,
    }
}

/// `tracing_subscriber::Layer` that persists `Level::ERROR` events into `./log/`.
#[derive(Debug, Clone)]
pub struct ErrorFileLayer {
    log_dir: PathBuf,
}

impl ErrorFileLayer {
    /// Creates a layer writing to `<current_working_dir>/log`.
    pub fn current_dir() -> Self {
        Self {
            log_dir: default_log_dir(),
        }
    }

    /// Creates a layer writing to `log_dir`.
    pub fn new(log_dir: impl Into<PathBuf>) -> Self {
        Self {
            log_dir: log_dir.into(),
        }
    }
}

impl<S> Layer<S> for ErrorFileLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() != Level::ERROR {
            return;
        }
        let mut visitor = ErrorFieldVisitor::default();
        event.record(&mut visitor);
        let formatted = visitor.format_message();
        let target = event.metadata().target();
        log_error_to_dir(&self.log_dir, target, &formatted);
    }
}

#[derive(Default)]
struct ErrorFieldVisitor {
    message: Option<String>,
    fields: BTreeMap<String, String>,
}

impl ErrorFieldVisitor {
    fn format_message(self) -> String {
        let mut out = self.message.unwrap_or_default();
        for (k, v) in self.fields {
            if !out.is_empty() {
                out.push(' ');
            }
            let _ = write!(&mut out, "{k}={v}");
        }
        if out.is_empty() {
            "tracing error event (no message)".to_string()
        } else {
            out
        }
    }
}

impl Visit for ErrorFieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(rendered);
        } else {
            self.fields.insert(field.name().to_string(), rendered);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields
                .insert(field.name().to_string(), value.to_string());
        }
    }
}

/// Converts `SystemTime` into UTC `(YYYY-MM-DD, YYYY-MM-DDTHH:MM:SSZ)` using Howard Hinnant's
/// `civil_from_days` algorithm without external time crates.
fn utc_date_and_timestamp(now: SystemTime) -> (String, String) {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days);
    let date = format!("{year:04}-{month:02}-{day:02}");
    let timestamp = format!("{date}T{hour:02}:{minute:02}:{second:02}Z");
    (date, timestamp)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tracing_subscriber::prelude::*;

    use super::*;

    #[test]
    fn utc_epoch_formats_expected_date_and_time() {
        let (d, ts) = utc_date_and_timestamp(UNIX_EPOCH);
        assert_eq!(d, "1970-01-01");
        assert_eq!(ts, "1970-01-01T00:00:00Z");

        // 2026-12-05T06:47:03Z = 1796424423s? Let's verify 2024-02-29T12:00:00Z (leap day).
        // 19773 days since 1970-01-01 = 2024-02-29.
        let leap = UNIX_EPOCH + std::time::Duration::from_secs(19_782 * 86_400 + 12 * 3_600);
        let (ld, lts) = utc_date_and_timestamp(leap);
        assert_eq!(ld, "2024-02-29");
        assert_eq!(lts, "2024-02-29T12:00:00Z");
    }

    #[test]
    fn log_error_to_dir_creates_lazily_and_appends() {
        let tmp = tempdir().unwrap();
        let log_dir = tmp.path().join("log");
        assert!(!log_dir.exists());

        log_error_to_dir(&log_dir, "llm", "first failure");
        log_error_to_dir(&log_dir, "pipeline", "second failure");

        assert!(log_dir.is_dir());
        let summary = inspect_error_logs(&log_dir, 10);
        assert_eq!(summary.files.len(), 1);
        assert!(summary.files[0].starts_with("error-"));
        assert!(summary.latest_tail.contains("[ERROR] [llm] first failure"));
        assert!(summary
            .latest_tail
            .contains("[ERROR] [pipeline] second failure"));
    }

    #[test]
    fn error_file_layer_captures_only_error_events() {
        let tmp = tempdir().unwrap();
        let log_dir = tmp.path().join("log");
        let subscriber = tracing_subscriber::registry().with(ErrorFileLayer::new(&log_dir));

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("ordinary info message");
            tracing::warn!("warning message");
            tracing::error!(stage = "drafting", "critical llm error");
        });

        let summary = inspect_error_logs(&log_dir, 20);
        assert_eq!(summary.files.len(), 1);
        assert!(!summary.latest_tail.contains("ordinary info"));
        assert!(!summary.latest_tail.contains("warning message"));
        assert!(summary.latest_tail.contains("critical llm error"));
        assert!(summary.latest_tail.contains("stage=drafting"));
    }
}
