//! Application log: in-memory ring buffer for the Logs page plus a log file.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_LINES: usize = 4000;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct LogLine {
    pub level: Level,
    pub time: String,
    pub text: String,
}

struct Logger {
    lines: Mutex<VecDeque<LogLine>>,
    file: Mutex<Option<File>>,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn clock() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let s = secs % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, (s / 60) % 60, s % 60)
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.level() <= Level::Info || m.target().starts_with("mesaved")
    }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = LogLine { level: r.level(), time: clock(), text: r.args().to_string() };
        if let Ok(mut f) = self.file.lock() {
            if let Some(f) = f.as_mut() {
                let _ = writeln!(f, "{} {:<5} {}", line.time, line.level, line.text);
            }
        }
        if cfg!(debug_assertions) {
            eprintln!("{} {:<5} {}", line.time, line.level, line.text);
        }
        if let Ok(mut l) = self.lines.lock() {
            if l.len() >= MAX_LINES {
                l.pop_front();
            }
            l.push_back(line);
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            if let Some(f) = f.as_mut() {
                let _ = f.flush();
            }
        }
    }
}

/// Install the logger (idempotent), appending to `path`.
pub fn init(path: &std::path::Path) {
    let path = path.to_path_buf();
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    if fs::metadata(&path).map(|m| m.len() > MAX_FILE_BYTES).unwrap_or(false) {
        let _ = fs::rename(&path, path.with_extension("log.old"));
    }
    let file = OpenOptions::new().create(true).append(true).open(&path).ok();
    let logger = LOGGER.get_or_init(|| Logger { lines: Mutex::new(VecDeque::new()), file: Mutex::new(file) });
    if log::set_logger(logger).is_ok() {
        log::set_max_level(if cfg!(debug_assertions) { LevelFilter::Debug } else { LevelFilter::Info });
    }
}

pub fn snapshot() -> Vec<LogLine> {
    LOGGER.get().map(|l| l.lines.lock().map(|v| v.iter().cloned().collect()).unwrap_or_default()).unwrap_or_default()
}

pub fn clear() {
    if let Some(l) = LOGGER.get() {
        if let Ok(mut v) = l.lines.lock() {
            v.clear();
        }
    }
}
