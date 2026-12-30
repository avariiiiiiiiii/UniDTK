//! Android in-process kernel runtime handle (peer of `kernel_app.rs`).
//!
//! Holds shared `db`, `logs`, and `registry` handles inside the single Android launcher process,
//! without Win32 windows, system tray icons, or COM file dialogs.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crate::log_store::LogStore;
use crate::registry::Registry;
use crate::unidtk_db::UniDtkDatabase;

struct KernelInner {
    db: OnceLock<Arc<UniDtkDatabase>>,
    logs: OnceLock<Arc<LogStore>>,
    registry: OnceLock<Arc<Registry>>,
}

#[derive(Clone)]
pub struct KernelHandle {
    inner: Arc<KernelInner>,
}

impl KernelHandle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(KernelInner {
                db: OnceLock::new(),
                logs: OnceLock::new(),
                registry: OnceLock::new(),
            }),
        }
    }

    pub fn set_db(&self, db: Arc<UniDtkDatabase>) {
        let _ = self.inner.db.set(db);
    }

    pub fn db(&self) -> Option<Arc<UniDtkDatabase>> {
        self.inner.db.get().cloned()
    }

    pub fn set_logs(&self, logs: Arc<LogStore>) {
        let _ = self.inner.logs.set(logs);
    }

    pub fn logs(&self) -> Option<Arc<LogStore>> {
        self.inner.logs.get().cloned()
    }

    pub fn set_registry(&self, registry: Arc<Registry>) {
        let _ = self.inner.registry.set(registry);
    }

    pub fn registry(&self) -> Option<Arc<Registry>> {
        self.inner.registry.get().cloned()
    }

    pub fn run_on_main_thread<F>(&self, f: F) -> Result<(), String>
    where
        F: FnOnce() + Send + 'static,
    {
        std::thread::spawn(f);
        Ok(())
    }

    pub fn exit(&self, _code: i32) {
        // Android launchers never terminate themselves via `exit()`.
    }
}

pub struct SingleInstanceGuard;

#[allow(dead_code)]
pub fn acquire_single_instance(_args: &[String]) -> Result<Option<SingleInstanceGuard>, String> {
    Ok(Some(SingleInstanceGuard))
}

#[allow(dead_code)]
pub fn init_window_and_tray(_handle: &KernelHandle) -> Result<(), String> {
    Ok(())
}

#[allow(dead_code)]
pub fn run_message_loop() {}

pub fn pick_file_or_folder(_folder: bool) -> Result<Option<PathBuf>, String> {
    Err("native file picker is handled via Android SAF".into())
}
