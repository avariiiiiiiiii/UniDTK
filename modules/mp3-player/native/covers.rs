//! Bounded cover art path store for tracks and playlists.
//!
//! Local files load straight through Rune's off-thread `ImageCache` (`View::image_file`).
//! Remote HTTP(S) URLs and YouTube thumbnails are resolved and cached on disk by the backend's
//! `get_track_cover` command; this store deduplicates in-flight fetches, bounds memory, and
//! drops replies from older connection epochs.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use unidtk_shell::widget::Act;

use crate::logic::{cover_of, is_youtube_id, Cover};
use crate::Player;

const MAX_ENTRIES: usize = 256;
pub const COVER_WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Pending(u64),
    Ready(String),
    Missing,
}

#[derive(Default)]
pub struct CoverStore {
    epoch: u64,
    entries: HashMap<String, Entry>,
    order: VecDeque<String>,
}

impl CoverStore {
    pub fn reset_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        // Keep already-resolved local paths; only retry pending/missing fetches after reconnect.
        self.entries.retain(|_, entry| matches!(entry, Entry::Ready(_)));
        self.order.retain(|key| self.entries.contains_key(key));
    }

    pub fn path_for(&self, key: &str) -> Option<&str> {
        match self.entries.get(key) {
            Some(Entry::Ready(path)) => Some(path.as_str()),
            _ => None,
        }
    }

    /// Ensures the cover for `track` (or bare `track_id` when track metadata hasn't arrived yet)
    /// is resolved into a local file path. Returns `true` when an entry was stored synchronously.
    pub fn ensure_track(&mut self, track_id: &str, track: Option<&Value>, act: &mut Act<'_>) -> bool {
        if track_id.is_empty() {
            return false;
        }
        let key = format!("track:{track_id}");
        if self.entries.contains_key(&key) {
            return false;
        }
        let cover = track.and_then(cover_of).or_else(|| {
            is_youtube_id(track_id).then(|| Cover::YouTube(track_id.to_string()))
        });
        match cover {
            Some(Cover::File(path)) if Path::new(&path).is_file() => {
                self.insert(key, Entry::Ready(path));
                true
            }
            Some(Cover::File(_)) => {
                // Local path recorded in DB is missing on disk: ask backend for sibling or YouTube fallback.
                self.request_remote(key, track_id.to_string(), None, act);
                false
            }
            Some(Cover::Remote(url)) => {
                self.request_remote(key, track_id.to_string(), Some(url), act);
                false
            }
            Some(Cover::YouTube(id)) => {
                self.request_remote(key, id, None, act);
                false
            }
            None => {
                self.insert(key, Entry::Missing);
                false
            }
        }
    }

    /// Ensures the cover for a playlist record is resolved locally. `list_playlists` already
    /// substitutes the first track's local thumbnail when available; remote URLs are cached via
    /// `get_track_cover`.
    pub fn ensure_playlist(&mut self, playlist: &Value, act: &mut Act<'_>) -> bool {
        let Some(pid) = playlist["id"].as_str().filter(|s| !s.is_empty()) else {
            return false;
        };
        let key = format!("playlist:{pid}");
        if self.entries.contains_key(&key) {
            return false;
        }
        let Some(thumb) = playlist["thumbnail_path"].as_str().filter(|s| !s.is_empty()) else {
            self.insert(key, Entry::Missing);
            return false;
        };
        let lower = thumb.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            self.request_remote(key, String::new(), Some(thumb.to_string()), act);
            false
        } else if Path::new(thumb).is_file() {
            self.insert(key, Entry::Ready(thumb.to_string()));
            true
        } else {
            self.insert(key, Entry::Missing);
            false
        }
    }

    pub fn track_path(&self, track_id: &str) -> Option<&str> {
        self.path_for(&format!("track:{track_id}"))
    }

    pub fn playlist_path(&self, playlist_id: &str) -> Option<&str> {
        self.path_for(&format!("playlist:{playlist_id}"))
    }

    /// Clears a cached playlist entry (e.g. after playlist refresh) so new covers load.
    pub fn invalidate_playlists(&mut self) {
        self.entries.retain(|k, _| !k.starts_with("playlist:"));
        self.order.retain(|k| self.entries.contains_key(k));
    }

    fn request_remote(&mut self, key: String, track_id: String, url: Option<String>, act: &mut Act<'_>) {
        let epoch = self.epoch;
        self.insert(key.clone(), Entry::Pending(epoch));
        let args = match url {
            Some(url) => json!({ "trackId": track_id, "url": url }),
            None => json!({ "trackId": track_id, "url": Value::Null }),
        };
        act.call_within("get_track_cover", args, COVER_WAIT, move |player: &mut Player, result, act| {
            if player.covers.finish_remote(&key, epoch, result) {
                act.redraw();
            }
        });
    }

    pub(crate) fn finish_remote(&mut self, key: &str, epoch: u64, result: Result<Value, String>) -> bool {
        if self.epoch != epoch {
            return false;
        }
        if !matches!(self.entries.get(key), Some(Entry::Pending(e)) if *e == epoch) {
            return false;
        }
        match result {
            Ok(Value::String(path)) if !path.is_empty() && Path::new(&path).is_file() => {
                self.insert(key.to_string(), Entry::Ready(path));
                true
            }
            _ => {
                self.insert(key.to_string(), Entry::Missing);
                false
            }
        }
    }

    fn insert(&mut self, key: String, entry: Entry) {
        if !self.entries.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, entry);
        while self.entries.len() > MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_store_drops_stale_epoch_and_bounds_entries() {
        let dir = std::env::temp_dir().join(format!("unidtk-native-cover-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("ok.jpg");
        std::fs::write(&file, b"\xff\xd8\xff\xe0").unwrap();
        let path = file.to_string_lossy().into_owned();

        let mut store = CoverStore::default();
        store.insert("track:a".into(), Entry::Pending(0));
        store.reset_epoch();
        // Reply from epoch 0 is ignored after reconnect bumped the epoch.
        assert!(!store.finish_remote("track:a", 0, Ok(Value::String(path.clone()))));
        assert_eq!(store.track_path("a"), None);

        // Current epoch reply lands cleanly.
        let epoch = store.epoch;
        store.insert("track:a".into(), Entry::Pending(epoch));
        assert!(store.finish_remote("track:a", epoch, Ok(Value::String(path.clone()))));
        assert_eq!(store.track_path("a"), Some(path.as_str()));

        // Bounding keeps at most MAX_ENTRIES items.
        for i in 0..(MAX_ENTRIES + 20) {
            store.insert(format!("track:extra-{i}"), Entry::Missing);
        }
        assert!(store.entries.len() <= MAX_ENTRIES);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
