//! Durable filesystem audit trail and rotating file logging.
//!
//! Two complementary outputs, both owned by the binary (AGENTS.md #4):
//!
//! - `bot.log`: the full `tracing` stream mirrored to a size-capped rotating
//!   file, so process logs survive restarts and terminal loss.
//! - `audit.jsonl`: one JSON line per decision event (startup, shutdown,
//!   submission outcome, kill switch). Events travel through a bounded
//!   channel to a writer thread; the hot path never blocks — an overflow
//!   drops the event and counts it, preserving latency characteristics.
//!
//! Everything is append-only JSONL with atomic line writes, so the trail can
//! be tailed, shipped, or replayed without a schema server.

use serde_json::{json, Map, Value};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use tracing_subscriber::fmt::MakeWriter;

/// Default directory for `bot.log` and `audit.jsonl`.
pub(crate) const DEFAULT_AUDIT_DIR: &str = "logs";
const DEFAULT_MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_GENERATIONS: usize = 3;
const DEFAULT_CHANNEL_CAPACITY: usize = 4_096;

/// Configuration for both rotating outputs.
#[derive(Debug, Clone)]
pub(crate) struct AuditConfig {
    /// Directory holding `bot.log` and `audit.jsonl` (created on demand).
    pub(crate) dir: PathBuf,
    /// Maximum bytes per generation before rotation.
    pub(crate) max_file_bytes: u64,
    /// Rotated generations kept per file (`file.log.1` .. `file.log.N`).
    pub(crate) generations: usize,
    /// Bounded channel capacity; overflow drops instead of blocking.
    pub(crate) channel_capacity: usize,
}

impl AuditConfig {
    pub(crate) fn from_env() -> Self {
        let dir = std::env::var("ARB_AUDIT_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_AUDIT_DIR.to_string());
        Self {
            dir: PathBuf::from(dir),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            generations: DEFAULT_GENERATIONS,
            channel_capacity: DEFAULT_CHANNEL_CAPACITY,
        }
    }
}

/// Append-only rotating file: `name` is rotated to `name.1` .. `name.N`,
/// oldest generation deleted first. `written` counts bytes appended to the
/// active file since the last open or rotation.
pub(crate) struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    generations: usize,
    file: Option<File>,
    written: u64,
}

impl RotatingFile {
    pub(crate) fn open(path: PathBuf, max_bytes: u64, generations: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let written = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes,
            generations,
            file: None,
            written,
        })
    }

    /// Appends bytes, rotating first when the file would exceed the cap.
    /// Write errors are returned; a failed rotation clears the active handle
    /// so the next append retries from a fresh file.
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.written.saturating_add(bytes.len() as u64) > self.max_bytes {
            if let Err(err) = self.rotate() {
                self.file = None;
                self.written = 0;
                return Err(err);
            }
        }
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.file = Some(file);
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("rotating file handle missing"))?;
        file.write_all(bytes)?;
        file.flush()?;
        self.written = self.written.saturating_add(bytes.len() as u64);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        if self.generations > 0 {
            for generation in (1..self.generations).rev() {
                let from = self.suffixed(generation);
                let to = self.suffixed(generation + 1);
                if from.exists() {
                    let _ = std::fs::rename(&from, &to);
                }
            }
            if self.path.exists() {
                std::fs::rename(&self.path, self.suffixed(1))?;
            }
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
        self.written = 0;
        Ok(())
    }

    fn suffixed(&self, generation: usize) -> PathBuf {
        let mut name = self
            .path
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        name.push(format!(".{generation}"));
        self.path.with_file_name(name)
    }
}

/// `tracing` writer adapter over a shared [`RotatingFile`]. Write errors are
/// counted, never propagated, so a full disk cannot panic the log pipeline.
#[derive(Clone)]
pub(crate) struct FileLogWriter {
    file: Arc<Mutex<RotatingFile>>,
    write_errors: Arc<AtomicU64>,
}

pub(crate) struct FileLogGuard {
    file: Arc<Mutex<RotatingFile>>,
    errors: Arc<AtomicU64>,
}

impl Write for FileLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match file.append(buf) {
            Ok(()) => Ok(buf.len()),
            Err(_) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for FileLogWriter {
    type Writer = FileLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        FileLogGuard {
            file: Arc::clone(&self.file),
            errors: Arc::clone(&self.write_errors),
        }
    }
}

impl FileLogWriter {
    /// Opens `dir/name` for rotating writes, creating `dir` when missing.
    pub(crate) fn open(dir: &Path, name: &str, config: &AuditConfig) -> io::Result<Self> {
        let rotating =
            RotatingFile::open(dir.join(name), config.max_file_bytes, config.generations)?;
        Ok(Self {
            file: Arc::new(Mutex::new(rotating)),
            write_errors: Arc::new(AtomicU64::new(0)),
        })
    }

    pub(crate) fn write_errors(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }
}

enum Msg {
    Line(String),
    Flush(mpsc::SyncSender<()>),
}

/// Asynchronous JSONL decision-audit logger. `emit` never blocks: events are
/// handed to a bounded channel and a dedicated writer thread serializes them
/// to `audit.jsonl`. Overflow drops the event and increments `dropped()`.
pub(crate) struct AuditLogger {
    tx: Option<mpsc::SyncSender<Msg>>,
    dropped: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for AuditLogger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLogger")
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .field("write_errors", &self.write_errors.load(Ordering::Relaxed))
            .finish()
    }
}

impl AuditLogger {
    /// Starts the writer thread for `dir/audit.jsonl`.
    pub(crate) fn open(dir: &Path, config: &AuditConfig) -> io::Result<Arc<Self>> {
        let rotating = RotatingFile::open(
            dir.join("audit.jsonl"),
            config.max_file_bytes,
            config.generations,
        )?;
        let (tx, rx) = mpsc::sync_channel::<Msg>(config.channel_capacity);
        let write_errors = Arc::new(AtomicU64::new(0));
        let worker_errors = Arc::clone(&write_errors);
        let handle = std::thread::Builder::new()
            .name("audit-writer".into())
            .spawn(move || {
                let mut rotating = rotating;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        Msg::Line(line) => Self::write_line(&mut rotating, &line, &worker_errors),
                        Msg::Flush(ack) => {
                            ack.send(()).ok();
                        }
                    }
                }
            })
            .map_err(|err| io::Error::other(format!("audit writer thread: {err}")))?;
        Ok(Arc::new(Self {
            tx: Some(tx),
            dropped: Arc::new(AtomicU64::new(0)),
            write_errors,
            handle: Some(handle),
        }))
    }

    fn write_line(rotating: &mut RotatingFile, line: &str, errors: &AtomicU64) {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        if rotating.append(&bytes).is_err() {
            errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one decision event. `kind` is a stable snake_case tag;
    /// `fields` carries the structured payload. Never blocks the caller.
    pub(crate) fn emit(&self, kind: &str, fields: Value) {
        let Some(tx) = &self.tx else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let mut record = Map::new();
        record.insert(
            "ts_unix_ns".into(),
            json!(arb_types::now_unix_ns().0.to_string()),
        );
        record.insert("kind".into(), json!(kind));
        if let Value::Object(extra) = fields {
            for (key, value) in extra {
                record.insert(key, value);
            }
        }
        let line = Value::Object(record).to_string();
        match tx.try_send(Msg::Line(line)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Waits until the writer thread has processed everything emitted so far.
    pub(crate) fn flush(&self) {
        let Some(tx) = &self.tx else {
            return;
        };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if tx.send(Msg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(crate) fn write_errors(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }
}

impl Drop for AuditLogger {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            handle.join().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bot-audit-test-{tag}-{}-{}",
            std::process::id(),
            arb_types::now_unix_ns().0
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config(dir: &Path, max_bytes: u64, capacity: usize) -> AuditConfig {
        AuditConfig {
            dir: dir.to_path_buf(),
            max_file_bytes: max_bytes,
            generations: 2,
            channel_capacity: capacity,
        }
    }

    #[test]
    fn rotating_file_appends_and_rotates() {
        let dir = temp_dir("rotate");
        let mut file = RotatingFile::open(dir.join("a.log"), 64, 2).unwrap();
        for index in 0..8 {
            file.append(format!("line-{index:020}\n").as_bytes())
                .unwrap();
        }
        let active = std::fs::read_to_string(dir.join("a.log")).unwrap();
        let first = std::fs::read_to_string(dir.join("a.log.1")).unwrap();
        assert!(active.starts_with("line-"));
        assert!(!first.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn logger_persists_valid_json_lines() {
        let dir = temp_dir("jsonl");
        let logger = AuditLogger::open(&dir, &config(&dir, 1 << 20, 64)).unwrap();
        logger.emit("startup", json!({"mode": "test"}));
        logger.emit("cycle_outcome", json!({"outcome": "submitted"}));
        logger.emit("shutdown", json!({"exit_code": 0}));
        logger.flush();
        let raw = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 3);
        for line in &lines {
            let value: Value = serde_json::from_str(line).unwrap();
            assert!(value.get("ts_unix_ns").is_some());
            assert!(value.get("kind").is_some());
        }
        assert_eq!(logger.dropped(), 0);
        assert_eq!(logger.write_errors(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn channel_overflow_drops_without_blocking() {
        let dir = temp_dir("overflow");
        let logger = AuditLogger::open(&dir, &config(&dir, 1 << 20, 2)).unwrap();
        for index in 0..200 {
            logger.emit("flood", json!({"index": index}));
        }
        logger.flush();
        let raw = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        let persisted = raw.lines().count();
        assert_eq!(persisted + logger.dropped() as usize, 200);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_log_writer_is_a_valid_make_writer() {
        let dir = temp_dir("makewriter");
        let writer = FileLogWriter::open(&dir, "bot.log", &config(&dir, 1 << 20, 64)).unwrap();
        let mut guard = MakeWriter::make_writer(&writer);
        guard.write_all(b"hello from tracing\n").unwrap();
        let raw = std::fs::read_to_string(dir.join("bot.log")).unwrap();
        assert_eq!(raw, "hello from tracing\n");
        assert_eq!(writer.write_errors(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
