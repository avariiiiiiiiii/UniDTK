//! ACID user-data store (`unidtk.redb`) — UniDTK's own redb database.
//!
//! Lives in the core: the core owns the store, modules only receive a handle
//! to it. What the core itself persists here:
//! - `widget_settings` — the widget layout/config JSON (frontend reads and
//!   writes it through the `get_widget_config` / `save_widget_config` commands);
//!
//! The Explorer's tabs and sort lived in a table `explorer_tabs` here; they are
//! the Explorer module's now (`explorer_migration.rs` moved them once).
//!
//! The music library lives in the same file inside the mp3-player key slice of
//! the module KV table (`module_db.rs`); the kernel moves the old `tracks` /
//! `playlists` tables there once (`library_migration.rs`) and never hands the
//! raw engine to a module. Logs live in the separate
//! [`crate::log_store::LogStore`] (`unidtk_logs.redb`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

// --- Widgets ---
/// Key in `widget_settings` that records the one-time import of the legacy folder directory.
const LEGACY_FOLDERS_MARKER: &str = "legacy_folders_imported";

const WIDGET_SETTINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("widget_settings");
const FOLDERS: TableDefinition<&str, &[u8]> = TableDefinition::new("folders");

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderItem {
    pub id: String,
    pub name: String,
    pub target: String,
    /// Command-line arguments a resolved `.lnk` carried (empty for most items).
    #[serde(default)]
    pub args: String,
    pub kind: String, // "url", "file", "folder"
    /// Optional explicit icon source (`path` or `path,index`) extracted from `.url` / `.lnk`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderRecord {
    pub id: String,
    pub name: String,
    pub icon_svg: String,
    #[serde(default)]
    pub items: Vec<FolderItem>,
}

/// The core's own database.
pub struct UniDtkDatabase {
    db: Arc<Database>,
}

/// Bound redb's page cache so the kernel does not grow toward redb's 1 GiB default.
/// Tuned to the actual ~4 MiB database size to keep idle Private Commit tight.
const DATA_CACHE_BYTES: usize = 1024 * 1024;

impl UniDtkDatabase {
    /// Open or create the database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create dir: {e}"))?;
        }

        let mut builder = Database::builder();
        builder.set_cache_size(DATA_CACHE_BYTES);
        let db = if path.exists() {
            builder.open(path).map_err(|e| format!("Failed to open redb: {e}"))?
        } else {
            builder.create(path).map_err(|e| format!("Failed to create redb: {e}"))?
        };

        // Avoid a synchronous fsync write transaction on normal startups when
        // both kernel tables already exist.
        let needs_init = match db.begin_read() {
            Ok(read_txn) => {
                read_txn.open_table(WIDGET_SETTINGS).is_err()
                    || read_txn.open_table(FOLDERS).is_err()
            }
            Err(_) => true,
        };
        if needs_init {
            let txn = db.begin_write().map_err(|e| format!("Failed to begin write: {e}"))?;
            {
                let _ = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
                let _ = txn.open_table(FOLDERS).map_err(|e| e.to_string())?;
            }
            txn.commit().map_err(|e| format!("Failed to commit: {e}"))?;
        }

        Ok(Self { db: Arc::new(db) })
    }

    /// Canonical path: `%LOCALAPPDATA%\UniDTK\unidtk.redb` on Windows, or
    /// `<filesDir>/unidtk.redb` on Android (`r[install.paths-in-one-place]`).
    pub fn default_path() -> PathBuf {
        unidtk_api::paths::data_dir().join("unidtk.redb")
    }

    /// Raw engine handle for kernel-side plumbing only ([`crate::module_db`]
    /// and the one-shot [`crate::library_migration`]). Never given to modules.
    pub fn raw_db(&self) -> Arc<Database> {
        self.db.clone()
    }

    // ─── Widget config ───────────────────────────────────────────────────────

    pub fn get_widget_config(&self) -> Result<Option<serde_json::Value>, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
        match table.get("config").map_err(|e| e.to_string())? {
            Some(value) => {
                let bytes = value.value();
                let val: serde_json::Value = serde_json::from_slice(bytes)
                    .map_err(|e| format!("Failed to deserialize widget config: {e}"))?;
                Ok(Some(val))
            }
            None => Ok(None),
        }
    }

    pub fn set_widget_config(&self, config: &serde_json::Value) -> Result<(), String> {
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
            table.insert("config", bytes.as_slice()).map_err(|e| e.to_string())?;
        }
        txn.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// One read-modify-write of the layout in a single write transaction: redb serializes
    /// writers, so a merge cannot interleave with another merge or with a whole-blob save.
    /// `change` gets the stored layout (`None` before the first save) and returns the new
    /// one; an error leaves the stored bytes untouched.
    pub fn update_widget_config(
        &self,
        change: impl FnOnce(Option<serde_json::Value>) -> Result<serde_json::Value, String>,
    ) -> Result<serde_json::Value, String> {
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        let updated = {
            let mut table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
            let stored = match table.get("config").map_err(|e| e.to_string())? {
                Some(value) => Some(
                    serde_json::from_slice::<serde_json::Value>(value.value())
                        .map_err(|e| format!("Failed to deserialize widget config: {e}"))?,
                ),
                None => None,
            };
            let updated = change(stored)?;
            let bytes = serde_json::to_vec(&updated).map_err(|e| e.to_string())?;
            table.insert("config", bytes.as_slice()).map_err(|e| e.to_string())?;
            updated
        };
        txn.commit().map_err(|e| e.to_string())?;
        Ok(updated)
    }

    // ─── Disabled modules ─────────────────────────────────────────────────────
    // A separate key in `widget_settings` (not part of the whole layout JSON
    // blob), so writing the layout never clobbers the disabled list.

    pub fn get_disabled_modules(&self) -> Result<Vec<String>, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
        match table.get("disabled_modules").map_err(|e| e.to_string())? {
            Some(value) => {
                let bytes = value.value();
                bincode::deserialize(bytes)
                    .map_err(|e| format!("Failed to deserialize disabled modules: {e}"))
            }
            None => Ok(Vec::new()),
        }
    }

    /// The stored list, or an empty one when the stored value is damaged (it cannot be
    /// decoded). `report` is told why. A damaged value must not make every later toggle
    /// fail: the next `set_disabled_modules` replaces it. A database error is still an error.
    pub fn get_disabled_modules_or_reset(&self, report: impl FnOnce(&str)) -> Result<Vec<String>, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
        match table.get("disabled_modules").map_err(|e| e.to_string())? {
            Some(value) => match bincode::deserialize::<Vec<String>>(value.value()) {
                Ok(list) => Ok(list),
                Err(error) => {
                    report(&error.to_string());
                    Ok(Vec::new())
                }
            },
            None => Ok(Vec::new()),
        }
    }

    pub fn set_disabled_modules(&self, ids: &[String]) -> Result<(), String> {
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
            let bytes = bincode::serialize(ids).map_err(|e| e.to_string())?;
            table
                .insert("disabled_modules", bytes.as_slice())
                .map_err(|e| e.to_string())?;
        }
        txn.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    // ─── Desktop host mode ────────────────────────────────────────────────────

    pub fn get_desk_host(&self) -> Result<String, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
        let Some(value) = table.get("desk_host").map_err(|e| e.to_string())? else {
            return Ok("web".to_string());
        };
        let Ok(raw) = std::str::from_utf8(value.value()) else {
            return Ok("web".to_string());
        };
        Ok(match raw.trim() {
            "native" => "native".to_string(),
            _ => "web".to_string(),
        })
    }

    pub fn set_desk_host(&self, mode: &str) -> Result<(), String> {
        let normalized = match mode {
            "web" | "native" => mode,
            other => {
                return Err(format!(
                    "Invalid desk_host '{other}'; expected 'web' or 'native'"
                ))
            }
        };
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
            table
                .insert("desk_host", normalized.as_bytes())
                .map_err(|e| e.to_string())?;
        }
        txn.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_ota_config(&self) -> Result<crate::updater::OtaConfig, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
        let Some(value) = table.get("ota_config").map_err(|e| e.to_string())? else {
            return Ok(crate::updater::OtaConfig::default());
        };
        Ok(serde_json::from_slice(value.value()).unwrap_or_default())
    }

    pub fn set_ota_config(&self, config: &crate::updater::OtaConfig) -> Result<(), String> {
        let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
            table
                .insert("ota_config", bytes.as_slice())
                .map_err(|e| e.to_string())?;
        }
        txn.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    // ─── Folders ─────────────────────────────────────────────────────────────

    pub fn list_folders(&self) -> Result<Vec<FolderRecord>, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(FOLDERS).map_err(|e| e.to_string())?;
        let mut result = Vec::new();
        for item in table.iter().map_err(|e| e.to_string())? {
            let (key, val) = item.map_err(|e| e.to_string())?;
            match serde_json::from_slice::<FolderRecord>(val.value()) {
                Ok(record) => result.push(record),
                // A record that cannot be read is skipped, not hidden: say which one.
                Err(error) => crate::log_line(format!(
                    "folders: record {:?} cannot be read and is skipped: {error}",
                    key.value()
                )),
            }
        }
        result.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(result)
    }

    #[allow(dead_code)]
    pub fn get_folder(&self, id: &str) -> Result<Option<FolderRecord>, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(FOLDERS).map_err(|e| e.to_string())?;
        match table.get(id).map_err(|e| e.to_string())? {
            Some(val) => {
                let rec = serde_json::from_slice(val.value()).map_err(|e| e.to_string())?;
                Ok(Some(rec))
            }
            None => Ok(None),
        }
    }

    pub fn save_folder(&self, folder: &FolderRecord) -> Result<(), String> {
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut table = txn.open_table(FOLDERS).map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec(folder).map_err(|e| e.to_string())?;
            table.insert(folder.id.as_str(), bytes.as_slice()).map_err(|e| e.to_string())?;
        }
        txn.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_folder(&self, id: &str) -> Result<bool, String> {
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        let existed = {
            let mut table = txn.open_table(FOLDERS).map_err(|e| e.to_string())?;
            let res = table.remove(id).map_err(|e| e.to_string())?;
            res.is_some()
        };
        txn.commit().map_err(|e| e.to_string())?;
        Ok(existed)
    }

    fn legacy_folders_imported(&self) -> Result<bool, String> {
        let txn = self.db.begin_read().map_err(|e| e.to_string())?;
        let table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
        Ok(table.get(LEGACY_FOLDERS_MARKER).map_err(|e| e.to_string())?.is_some())
    }

    fn mark_legacy_folders_imported(&self) -> Result<(), String> {
        let txn = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut table = txn.open_table(WIDGET_SETTINGS).map_err(|e| e.to_string())?;
            table.insert(LEGACY_FOLDERS_MARKER, b"1".as_slice()).map_err(|e| e.to_string())?;
        }
        txn.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Import the legacy folders from a directory on disk, once: the first time the
    /// `folders` table is empty and the directory exists. It is remembered (also when the
    /// table already has folders), so deleting every folder later does not bring the
    /// old ones back at the next start.
    pub fn auto_migrate_disk_folders(&self, folders_dir: &Path) -> Result<usize, String> {
        if !folders_dir.is_dir() || self.legacy_folders_imported()? {
            return Ok(0);
        }
        let current = self.list_folders()?;
        if !current.is_empty() {
            self.mark_legacy_folders_imported()?;
            return Ok(0);
        }

        let mut count = 0;
        let read_dir = std::fs::read_dir(folders_dir).map_err(|e| e.to_string())?;
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let folder_id = match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };

            let mut folder_name = folder_id.clone();
            let meta_path = path.join("metadata.json");
            if meta_path.is_file() {
                if let Ok(data) = std::fs::read_to_string(&meta_path) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&data) {
                        if let Some(n) = val.get("name").and_then(|v| v.as_str()) {
                            folder_name = n.to_string();
                        }
                    }
                }
            }

            let mut icon_svg = String::new();
            let icon_path = path.join("icon.svg");
            if icon_path.is_file() {
                if let Ok(data) = std::fs::read_to_string(&icon_path) {
                    icon_svg = data;
                }
            }

            let shortcuts_path = path.join("shortcuts");
            let mut items = Vec::new();
            if shortcuts_path.is_dir() {
                if let Ok(shortcut_entries) = std::fs::read_dir(&shortcuts_path) {
                    for sentry in shortcut_entries.flatten() {
                        let spath = sentry.path();
                        let sname = match spath.file_name().and_then(|n| n.to_str()) {
                            Some(n) => n.to_string(),
                            None => continue,
                        };
                        if sname.starts_with('.') || sname.eq_ignore_ascii_case("readme.txt") {
                            continue;
                        }
                        let is_dir = spath.is_dir();
                        let ext = spath.extension().and_then(|e| e.to_str()).unwrap_or("");
                        let display_name = if is_dir {
                            sname.clone()
                        } else {
                            spath.file_stem().and_then(|s| s.to_str()).unwrap_or(&sname).to_string()
                        };
                        let kind = if is_dir {
                            "folder"
                        } else if ext.eq_ignore_ascii_case("url") {
                            "url"
                        } else {
                            "file"
                        }.to_string();

                        items.push(FolderItem {
                            id: sname,
                            name: display_name,
                            target: spath.to_string_lossy().to_string(),
                            args: String::new(),
                            kind,
                            icon: String::new(),
                        });
                    }
                }
            }

            self.save_folder(&FolderRecord {
                id: folder_id,
                name: folder_name,
                icon_svg,
                items,
            })?;
            count += 1;
        }

        self.mark_legacy_folders_imported()?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auto_migrate_disk_folders() {
        let base_dir = std::env::temp_dir().join(format!("test_auto_migrate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        let disk_folders = base_dir.join("folders");
        let fld = disk_folders.join("my_apps");
        let sc = fld.join("shortcuts");
        std::fs::create_dir_all(&sc).unwrap();

        std::fs::write(fld.join("metadata.json"), r#"{"name":"My Apps"}"#).unwrap();
        std::fs::write(fld.join("icon.svg"), "<svg>icon</svg>").unwrap();
        std::fs::write(sc.join("app.lnk"), "dummy lnk").unwrap();
        std::fs::write(sc.join("readme.txt"), "skip me").unwrap();

        let db = UniDtkDatabase::open(base_dir.join("test.redb")).unwrap();
        let migrated = db.auto_migrate_disk_folders(&disk_folders).unwrap();
        assert_eq!(migrated, 1);

        let folders = db.list_folders().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].id, "my_apps");
        assert_eq!(folders[0].name, "My Apps");
        assert_eq!(folders[0].items.len(), 1);
        assert_eq!(folders[0].items[0].name, "app");

        // Calling again when not empty returns 0 without re-importing
        let second = db.auto_migrate_disk_folders(&disk_folders).unwrap();
        assert_eq!(second, 0);

        // Deleting every folder does not bring the legacy ones back.
        assert!(db.delete_folder("my_apps").unwrap());
        assert_eq!(db.auto_migrate_disk_folders(&disk_folders).unwrap(), 0);
        assert!(db.list_folders().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn a_damaged_disabled_list_is_replaced_not_fatal() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_db_disabled_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = UniDtkDatabase::open(dir.join("test.redb")).unwrap();

        // Not a decodable list: a length that promises more bytes than there are.
        let txn = db.db.begin_write().unwrap();
        {
            let mut table = txn.open_table(WIDGET_SETTINGS).unwrap();
            table.insert("disabled_modules", [0xFFu8, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 1].as_slice()).unwrap();
        }
        txn.commit().unwrap();

        assert!(db.get_disabled_modules().is_err());
        let mut reported = None;
        let list = db.get_disabled_modules_or_reset(|why| reported = Some(why.to_string())).unwrap();
        assert!(list.is_empty());
        assert!(reported.is_some());

        db.set_disabled_modules(&["vpn".to_string()]).unwrap();
        assert_eq!(db.get_disabled_modules().unwrap(), vec!["vpn".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_folders_crud() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_db_folders_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = UniDtkDatabase::open(dir.join("test.redb")).unwrap();
        assert_eq!(db.list_folders().unwrap().len(), 0);

        let folder = FolderRecord {
            id: "test_fld".to_string(),
            name: "Work".to_string(),
            icon_svg: "<svg></svg>".to_string(),
            items: vec![FolderItem {
                id: "item1".to_string(),
                name: "Docs".to_string(),
                target: "https://docs.google.com".to_string(),
                args: String::new(),
                kind: "url".to_string(),
                icon: String::new(),
            }],
        };

        db.save_folder(&folder).unwrap();
        assert_eq!(db.get_folder("test_fld").unwrap().unwrap(), folder);
        assert_eq!(db.list_folders().unwrap().len(), 1);

        assert!(db.delete_folder("test_fld").unwrap());
        assert!(db.get_folder("test_fld").unwrap().is_none());
        assert_eq!(db.list_folders().unwrap().len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_open_database() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_db_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = UniDtkDatabase::open(dir.join("test.redb")).unwrap();

        let config = serde_json::json!({ "positions": { "clock": { "x": 100, "y": 200 } } });
        assert!(db.get_widget_config().unwrap().is_none());
        db.set_widget_config(&config).unwrap();
        assert_eq!(db.get_widget_config().unwrap().unwrap(), config);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_data_and_log_handles_are_independent() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_db_split_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let data = UniDtkDatabase::open(dir.join("unidtk.redb")).unwrap();
        let logs = crate::log_store::LogStore::open(dir.join("unidtk_logs.redb")).unwrap();

        let config = serde_json::json!({ "positions": {} });
        data.set_widget_config(&config).unwrap();
        logs.insert_batch(&[crate::log_store::LogEntry {
            id: 1,
            ts: 1,
            level: "INFO".to_string(),
            source: "backend".to_string(),
            module: "test".to_string(),
            message: "probe".to_string(),
            meta: None,
        }])
        .unwrap();

        assert_eq!(data.get_widget_config().unwrap().unwrap(), config);
        assert_eq!(logs.count(), 1);

        // The two stores must never share a file.
        assert_ne!(
            UniDtkDatabase::default_path(),
            crate::log_store::LogStore::default_path()
        );
        assert_eq!(
            UniDtkDatabase::default_path().file_name().unwrap(),
            "unidtk.redb"
        );
        assert_eq!(
            crate::log_store::LogStore::default_path().file_name().unwrap(),
            "unidtk_logs.redb"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desk_host_defaults_to_web() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_desk_host_def_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = UniDtkDatabase::open(dir.join("test.redb")).unwrap();
        assert_eq!(db.get_desk_host().unwrap(), "web");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desk_host_roundtrips_native_and_preserves_widget_config() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_desk_host_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = UniDtkDatabase::open(dir.join("test.redb")).unwrap();
        let config = serde_json::json!({ "positions": { "clock": { "x": 10, "y": 20 } } });
        db.set_widget_config(&config).unwrap();

        db.set_desk_host("native").unwrap();
        assert_eq!(db.get_desk_host().unwrap(), "native");
        assert_eq!(db.get_widget_config().unwrap().unwrap(), config);

        db.set_desk_host("web").unwrap();
        assert_eq!(db.get_desk_host().unwrap(), "web");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_desk_host_invalid_or_corrupted_value_degrades_to_web() {
        let dir = std::env::temp_dir().join(format!("test_unidtk_desk_host_bad_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = UniDtkDatabase::open(dir.join("test.redb")).unwrap();
        assert!(db.set_desk_host("bogus").is_err());

        {
            let txn = db.raw_db().begin_write().unwrap();
            {
                let mut table = txn.open_table(WIDGET_SETTINGS).unwrap();
                table.insert("desk_host", b"corrupt-bytes".as_slice()).unwrap();
            }
            txn.commit().unwrap();
        }
        assert_eq!(db.get_desk_host().unwrap(), "web");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
