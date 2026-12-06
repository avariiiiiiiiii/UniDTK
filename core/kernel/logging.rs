//! Async logging facade: bounded queue + one batched transaction per flush.
//!
//! Producers (any thread) build a [`LogEntry`] and enqueue it. A single flusher
//! thread batches entries and writes them to [`LogStore`] (one commit per batch,
//! `Durability::Eventual`) and to the plain-text `unidtk.log`.
//!
//! Guarantees:
//! - `WARN`/`ERROR` are never dropped: they block on a full queue.
//! - `INFO`/`DEBUG` may be dropped when the queue saturates; the loss count is
//!   exposed via [`dropped_count`] and merged into [`stats`].
//! - Idle costs zero wakeups: the flusher blocks on `recv()` until work arrives.
//! - [`flush`] drains the queue synchronously (panic hook, app shutdown).

use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};

use crate::log_store::{LogEntry, LogRetention, LogStore};

pub(crate) const CORE_LOG_LIMIT: u64 = 5 * 1024 * 1024;
const PRE_INIT_CAPACITY: usize = 2048;
const QUEUE_CAPACITY: usize = 4096;
const BATCH_WINDOW_MS: u64 = 200;
const BATCH_MAX: usize = 2048;

/// Global atomic counter for unique log IDs.
static LOG_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
/// Entries dropped because the queue was saturated (INFO/DEBUG only).
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Entries accepted by the queue, and entries that have reached both sinks. The
/// flusher takes entries out of the channel before it writes them, so an empty
/// channel does not mean everything is written: `flush` compares these two.
static ENQUEUED: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);
/// The longest `flush` waits for a batch the flusher is still writing.
const FLUSH_WAIT: Duration = Duration::from_millis(1000);

struct QueuedEntry {
    entry: LogEntry,
    write_file: bool,
}

struct Queue {
    tx: Sender<QueuedEntry>,
    rx: Receiver<QueuedEntry>,
    store: Arc<LogStore>,
}

#[derive(Default)]
struct PreInitBuffer {
    entries: VecDeque<LogEntry>,
    closed: bool,
}

impl PreInitBuffer {
    fn push(&mut self, entry: LogEntry, dropped: &AtomicU64) -> bool {
        if self.closed {
            return false;
        }
        if self.entries.len() < PRE_INIT_CAPACITY {
            self.entries.push_back(entry);
            return true;
        }
        if matches!(entry.level.as_str(), "WARN" | "ERROR") {
            if let Some(pos) = self
                .entries
                .iter()
                .position(|e| !matches!(e.level.as_str(), "WARN" | "ERROR"))
            {
                self.entries.remove(pos);
                dropped.fetch_add(1, Ordering::Relaxed);
                self.entries.push_back(entry);
                return true;
            }
            if self.entries.len() < QUEUE_CAPACITY {
                self.entries.push_back(entry);
                return true;
            }
        }
        dropped.fetch_add(1, Ordering::Relaxed);
        false
    }

    fn drain_and_close(&mut self) -> Vec<LogEntry> {
        self.closed = true;
        self.entries.drain(..).collect()
    }
}

static QUEUE: OnceLock<Queue> = OnceLock::new();
static PRE_INIT: OnceLock<Mutex<PreInitBuffer>> = OnceLock::new();
static LOG_FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

/// Rotate `path` to `<path>.1` once at startup when size exceeds `limit`.
pub(crate) fn rotate_log_if_needed(path: &Path, limit: u64) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() <= limit {
        return false;
    }
    let mut aside = path.as_os_str().to_owned();
    aside.push(".1");
    let aside_path = PathBuf::from(aside);
    if std::fs::rename(path, &aside_path).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&aside_path);
    std::fs::rename(path, &aside_path).is_ok()
}

/// Rotate `unidtk.log` if larger than `CORE_LOG_LIMIT`, then open the plain-text
/// file sink so pre-`LogStore` startup lines hit disk immediately.
pub fn init_early_file(path: PathBuf) -> bool {
    let rotated = rotate_log_if_needed(&path, CORE_LOG_LIMIT);
    init_file(Some(path));
    rotated
}

/// Open the plain-text file sink if it has not been opened yet.
pub fn ensure_file(path: PathBuf) {
    init_file(Some(path));
}

/// Stop retaining early entries in memory when `LogStore::open` fails or the
/// kernel shuts down before opening `unidtk_logs.redb`.
pub fn discard_pre_init() {
    if let Ok(mut pre) = PRE_INIT
        .get_or_init(|| Mutex::new(PreInitBuffer::default()))
        .lock()
    {
        pre.closed = true;
        pre.entries.clear();
    }
}

/// Initialize the global log pipeline. Call once at startup, after the log
/// store opened. `file` is the plain-text `unidtk.log` sink (optional).
pub fn init(store: Arc<LogStore>, file: Option<PathBuf>) {
    if QUEUE.get().is_some() {
        return;
    }
    // Seed the id counter above the current max so a fresh process never
    // overwrites entries committed by a previous one.
    if let Ok(max_id) = store.max_id() {
        LOG_ID_COUNTER.fetch_max(max_id + 1, Ordering::SeqCst);
    }
    init_file(file);

    let (tx, rx) = bounded::<QueuedEntry>(QUEUE_CAPACITY);
    let mut pre = PRE_INIT
        .get_or_init(|| Mutex::new(PreInitBuffer::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let buffered = pre.drain_and_close();
    for mut entry in buffered {
        entry.id = next_id();
        if tx
            .try_send(QueuedEntry {
                entry,
                write_file: false,
            })
            .is_ok()
        {
            ENQUEUED.fetch_add(1, Ordering::SeqCst);
        }
    }
    let _ = QUEUE.set(Queue {
        tx,
        rx: rx.clone(),
        store,
    });
    drop(pre);

    std::thread::Builder::new()
        .name("unidtk-log-flusher".into())
        .spawn(move || flusher_loop(rx))
        .expect("spawn log flusher");
}

/// Entries dropped due to queue saturation (INFO/DEBUG only).
pub fn dropped_count() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Append a backend log line.
pub fn log_backend(module: &str, message: impl AsRef<str>) {
    log_backend_at("INFO", module, message);
}

/// Append a backend log line at `level` (`INFO`, `WARN` or `ERROR`).
pub fn log_backend_at(level: &str, module: &str, message: impl AsRef<str>) {
    enqueue(LogEntry {
        id: 0,
        ts: now_millis(),
        level: normalize_level(Some(level)).to_string(),
        source: "backend".to_string(),
        module: module.to_string(),
        message: message.as_ref().to_string(),
        meta: None,
    });
}

/// Append a frontend log line. The page names the level; anything it does not
/// recognise is recorded as `INFO`.
pub fn log_frontend(message: &str, level: Option<&str>) {
    enqueue(LogEntry {
        id: 0,
        ts: now_millis(),
        level: normalize_level(level).to_string(),
        source: "frontend".to_string(),
        module: "frontend".to_string(),
        message: clamp_message(message, MAX_FRONTEND_MESSAGE_BYTES),
        meta: None,
    });
}

/// The page is untrusted input to the journal: one message may not be larger
/// than this, or a single call could fill the journal and the log file.
const MAX_FRONTEND_MESSAGE_BYTES: usize = 8 * 1024;

/// Cuts a message to `max` bytes on a character boundary and says how much was left out.
fn clamp_message(message: &str, max: usize) -> String {
    if message.len() <= max {
        return message.to_string();
    }
    let mut end = max;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [{} more bytes]", &message[..end], message.len() - end)
}

/// One journal entry is one line of `unidtk.log`: a line break inside a message
/// (a pasted stack trace, or text imitating a log line) must not start a new line.
fn single_line(message: &str) -> String {
    message.replace("\r\n", " | ").replace(['\r', '\n'], " | ")
}

/// List log entries (newest first) with optional filters.
pub fn list_entries(
    limit: usize,
    level_filter: Option<&str>,
    source_filter: Option<&str>,
) -> Result<Vec<LogEntry>, String> {
    match store() {
        Some(store) => store.list(limit, level_filter, source_filter),
        None => Ok(Vec::new()),
    }
}

/// Clear all logs.
pub fn clear_logs() -> Result<u64, String> {
    match store() {
        Some(store) => store.clear(),
        None => Ok(0),
    }
}

/// Log statistics (counters) plus the dropped-entries counter.
pub fn stats() -> Result<serde_json::Value, String> {
    let Some(store) = store() else {
        return Ok(serde_json::json!({ "total": 0 }));
    };
    let mut value = store.stats()?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("dropped".to_string(), serde_json::json!(dropped_count()));
    }
    Ok(value)
}

/// Run a retention sweep immediately (startup and cap overflow).
pub fn sweep() -> Result<u64, String> {
    match store() {
        Some(store) => store.sweep(LogRetention::default()),
        None => Ok(0),
    }
}

/// Drain the queue synchronously into both sinks. Safe to call from the panic
/// hook: it never blocks on new work and never panics.
pub fn flush() {
    let Some(queue) = QUEUE.get() else {
        return;
    };
    let target = ENQUEUED.load(Ordering::SeqCst);
    let mut batch = Vec::new();
    while batch.len() < QUEUE_CAPACITY * 2 {
        match queue.rx.try_recv() {
            Ok(entry) => batch.push(entry),
            Err(_) => break,
        }
    }
    if !batch.is_empty() {
        write_batch(&batch);
    }
    // A batch the flusher took before this call may still be on its way to disk:
    // wait for it, but not for ever (the flusher may be gone).
    wait_until_written(&WRITTEN, target, FLUSH_WAIT);
    // Sync Eventual commits cleanly so the next cold start avoids redb recovery.
    let _ = queue.store.sync_checkpoint();
}

/// Wait until `written` reaches `target`; false if `timeout` ran out first.
fn wait_until_written(written: &AtomicU64, target: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while written.load(Ordering::SeqCst) < target {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

// ── internals ────────────────────────────────────────────────────────────────

fn store() -> Option<Arc<LogStore>> {
    QUEUE.get().map(|q| Arc::clone(&q.store))
}

fn send_to_queue(queue: &Queue, mut entry: LogEntry, write_file: bool) {
    entry.id = next_id();
    let critical = matches!(entry.level.as_str(), "WARN" | "ERROR");
    let item = QueuedEntry { entry, write_file };
    if critical {
        // Blocking send: critical lines survive even a saturated queue.
        if queue.tx.send(item).is_ok() {
            ENQUEUED.fetch_add(1, Ordering::SeqCst);
        }
    } else {
        match queue.tx.try_send(item) {
            Ok(()) => {
                ENQUEUED.fetch_add(1, Ordering::SeqCst);
            }
            Err(TrySendError::Full(_)) => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

fn enqueue(entry: LogEntry) {
    if let Some(queue) = QUEUE.get() {
        send_to_queue(queue, entry, true);
        return;
    }
    let mut pre = PRE_INIT
        .get_or_init(|| Mutex::new(PreInitBuffer::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(queue) = QUEUE.get() {
        drop(pre);
        send_to_queue(queue, entry, true);
        return;
    }
    // Early startup window before LogStore::open: write to `unidtk.log` immediately
    // so early lines survive crashes, and buffer boundedly for redb replay on init.
    append_file_iter(std::iter::once(&entry));
    if !pre.closed {
        pre.push(entry, &DROPPED);
    }
}

fn flusher_loop(rx: Receiver<QueuedEntry>) {
    // Retention is disk work: keep it off the startup/UI thread.
    let _ = sweep();
    loop {
        // Blocks with zero wakeups while idle.
        let first = match rx.recv() {
            Ok(entry) => entry,
            Err(_) => break, // channel closed (process exit)
        };
        let mut batch = Vec::with_capacity(64);
        batch.push(first);
        let deadline = Instant::now() + Duration::from_millis(BATCH_WINDOW_MS);
        while batch.len() < BATCH_MAX {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(entry) => batch.push(entry),
                Err(_) => break,
            }
        }
        write_batch(&batch);
    }
}

fn write_batch(batch: &[QueuedEntry]) {
    if batch.is_empty() {
        return;
    }
    if let Some(queue) = QUEUE.get() {
        let entries: Vec<LogEntry> = batch.iter().map(|item| item.entry.clone()).collect();
        let _ = queue.store.insert_batch(&entries);
        // Cap enforcement without a periodic timer: sweep only when over.
        if queue.store.count() > LogRetention::default().max_entries {
            let _ = queue.store.sweep(LogRetention::default());
        }
    }
    append_file_iter(batch.iter().filter(|item| item.write_file).map(|item| &item.entry));
    WRITTEN.fetch_add(batch.len() as u64, Ordering::SeqCst);
}

fn init_file(path: Option<PathBuf>) {
    let slot = LOG_FILE.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = slot.lock() else {
        return;
    };
    if guard.is_some() {
        return;
    }
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    *guard = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok();
}

fn append_file_iter<'a>(entries: impl Iterator<Item = &'a LogEntry>) {
    let mut iter = entries.peekable();
    if iter.peek().is_none() {
        return;
    }
    let Some(slot) = LOG_FILE.get() else {
        return;
    };
    let Ok(mut guard) = slot.lock() else {
        return;
    };
    let Some(file) = guard.as_mut() else {
        return;
    };
    for entry in iter {
        let timestamp = format_timestamp(entry.ts);
        let prefix = if entry.source == "frontend" {
            "[frontend] "
        } else {
            ""
        };
        let _ = writeln!(file, "[{timestamp}] {prefix}{}", single_line(&entry.message));
    }
    let _ = file.flush();
}

fn format_timestamp(unix_millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(unix_millis)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_else(|| unix_millis.to_string())
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn next_id() -> u64 {
    LOG_ID_COUNTER.fetch_add(1, Ordering::SeqCst)
}

/// The three levels the store keeps. `WARN` and `ERROR` are never dropped when
/// the queue is full, so a caller cannot invent a level that escapes that rule.
fn normalize_level(level: Option<&str>) -> &'static str {
    match level.map(str::to_ascii_uppercase).as_deref() {
        Some("WARN" | "WARNING") => "WARN",
        Some("ERROR") => "ERROR",
        _ => "INFO",
    }
}

#[cfg(test)]
mod tests {
    use super::{clamp_message, normalize_level, single_line, wait_until_written};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn flush_waits_for_a_batch_that_is_still_being_written() {
        let written = Arc::new(AtomicU64::new(3));
        let late = Arc::clone(&written);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            late.store(5, Ordering::SeqCst);
        });
        assert!(wait_until_written(&written, 5, Duration::from_secs(2)));
        writer.join().unwrap();
        // Nobody writes any more: the wait ends, it does not hang the exit.
        assert!(!wait_until_written(&written, 6, Duration::from_millis(30)));
        assert!(wait_until_written(&written, 5, Duration::ZERO));
    }

    #[test]
    fn an_oversized_message_is_cut_on_a_character_and_says_so() {
        let long = "я".repeat(100);
        let cut = clamp_message(&long, 11);
        assert!(cut.starts_with(&"я".repeat(5)));
        assert!(cut.ends_with("more bytes]"));
        assert!(cut.len() < long.len());
        assert_eq!(clamp_message("short", 11), "short");
    }

    #[test]
    fn a_line_break_in_a_message_does_not_start_a_new_log_line() {
        let forged = "first\r\n[2026-01-01 00:00:00.000] setup: done\nthird";
        let line = single_line(forged);
        assert!(!line.contains('\n') && !line.contains('\r'));
        assert!(line.contains("first | [2026-01-01"));
    }

    #[test]
    fn levels_are_normalized_to_the_three_the_store_keeps() {
        assert_eq!(normalize_level(None), "INFO");
        assert_eq!(normalize_level(Some("info")), "INFO");
        assert_eq!(normalize_level(Some("WARN")), "WARN");
        assert_eq!(normalize_level(Some("warning")), "WARN");
        assert_eq!(normalize_level(Some("error")), "ERROR");
        assert_eq!(normalize_level(Some("ERROR")), "ERROR");
        assert_eq!(normalize_level(Some("debug")), "INFO");
        assert_eq!(normalize_level(Some("FATAL!")), "INFO");
    }

    #[test]
    fn rotate_log_if_needed_rotates_and_replaces_existing_backup() {
        let dir = std::env::temp_dir().join(format!("unidtk_log_rotate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("unidtk.log");
        let backup = dir.join("unidtk.log.1");

        assert_eq!(super::CORE_LOG_LIMIT, 5 * 1024 * 1024);
        assert!(!super::rotate_log_if_needed(&log, 10));

        std::fs::write(&log, b"1234567890").unwrap();
        assert!(!super::rotate_log_if_needed(&log, 10));
        assert!(log.is_file());

        std::fs::write(&backup, b"stale backup").unwrap();
        std::fs::write(&log, b"12345678901").unwrap();
        assert!(super::rotate_log_if_needed(&log, 10));
        assert!(!log.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"12345678901");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_init_buffer_retains_early_entries_and_prioritizes_warn_error() {
        let mut buf = super::PreInitBuffer::default();
        let dropped = AtomicU64::new(0);
        let make = |level: &str, msg: &str| super::LogEntry {
            id: 0,
            ts: 1000,
            level: level.to_string(),
            source: "backend".to_string(),
            module: "unidtk".to_string(),
            message: msg.to_string(),
            meta: None,
        };

        for i in 0..super::PRE_INIT_CAPACITY {
            assert!(buf.push(make("INFO", &format!("info-{i}")), &dropped));
        }
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        // Buffer full: INFO is dropped, WARN evicts oldest INFO and is retained.
        assert!(!buf.push(make("INFO", "overflow-info"), &dropped));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(buf.push(make("ERROR", "critical-early"), &dropped));
        assert_eq!(dropped.load(Ordering::Relaxed), 2);

        let drained = buf.drain_and_close();
        assert_eq!(drained.len(), super::PRE_INIT_CAPACITY);
        assert_eq!(drained[0].message, "info-1");
        assert_eq!(drained.last().unwrap().message, "critical-early");
        assert!(!buf.push(make("ERROR", "after-close"), &dropped));
    }
}
