#[cfg(windows)]
mod live_capture;
#[cfg(windows)]
pub mod sync;

/// Android stub: yt-dlp/ffmpeg sync and live capture are Windows-only (they spawn
/// Windows executables and use ureq→rustls→ring for HTTP).
#[cfg(not(windows))]
pub mod sync {
    use crate::library::config::ConfigStore;
    use crate::library::db::Database;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SyncTask {
        pub id: String,
        pub playlist_id: String,
        pub label: String,
        pub source_url: String,
        pub status: String,
        pub progress_pct: Option<f64>,
        pub current: Option<String>,
        pub downloaded: i64,
        pub message: Option<String>,
        pub queued_at: i64,
        pub started_at: Option<i64>,
        pub finished_at: Option<i64>,
        pub revision: u64,
        pub kind: String,
        pub total: Option<i64>,
        pub completed: Option<i64>,
        pub record_seconds: Option<u64>,
        pub recorded_seconds: Option<f64>,
        #[serde(default)]
        pub record_ends_ago: u64,
    }

    #[derive(Clone)]
    pub struct SyncManager;

    impl SyncManager {
        pub fn new(_db: Database, _config: ConfigStore) -> Self {
            Self
        }

        pub fn start_url(&self, _url: String, _name: Option<String>) -> Result<String, String> {
            Err("Sync is not available on Android".to_string())
        }

        pub fn start_existing_playlist(&self, _playlist_id: String) -> Result<String, String> {
            Err("Sync is not available on Android".to_string())
        }

        pub fn start_all(&self) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }

        pub fn tasks(&self) -> Vec<SyncTask> {
            Vec::new()
        }

        pub fn start_recording(
            &self,
            _task_id: String,
            _duration_seconds: u64,
            _ends_ago_seconds: u64,
        ) -> Result<String, String> {
            Err("Live recording is not available on Android".to_string())
        }

        pub fn cancel(&self, _task_id: String) -> Result<(), String> {
            Ok(())
        }

        pub fn cancel_recordings(&self) {}

        pub fn retry(&self, _task_id: String) -> Result<String, String> {
            Err("Sync is not available on Android".to_string())
        }
    }

    pub fn ytdlp_last_update(_config: &ConfigStore) -> Option<u64> {
        None
    }

    pub async fn spawn_auto_update(_config: ConfigStore) {}

    pub async fn spawn_auto_playlist_sync(_sync: SyncManager, _config: ConfigStore) {}

    pub async fn update_yt_dlp(_config: ConfigStore) -> Result<String, String> {
        Err("yt-dlp update is not available on Android".to_string())
    }
}
