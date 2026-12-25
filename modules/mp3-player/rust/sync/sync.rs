use super::live_capture::{record_live, RecordInterval};
use crate::{
    json_util::{int_field, string_field, thumbnail_url},
    library::config::ConfigStore,
    library::db::{
        file_size, manual_playlist_id, now_ts, stable_hash, Database, DownloadedTrack, Playlist,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{watch, Semaphore},
};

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
    /// How far before the live edge the window ends, seconds (0 = now).
    #[serde(default)]
    pub record_ends_ago: u64,
}

#[derive(Default)]
struct TaskQueue {
    revision: u64,
    sequence: u64,
    entries: HashMap<String, TaskEntry>,
}

struct TaskEntry {
    task: SyncTask,
    source_key: String,
    sequence: u64,
    background: bool,
    cancel: watch::Sender<bool>,
    last_progress: Option<Instant>,
    thumbnail_url: Option<String>,
}

impl SyncTask {
    fn is_finished(&self) -> bool {
        self.finished_at.is_some()
    }

    fn finish(&mut self, state: &str, message: Option<&str>) {
        self.status = state.to_string();
        self.message = message.map(str::to_string);
        self.current = None;
        self.finished_at = Some(now_ts());
    }

    fn set_progress(&mut self, percent: f64) {
        self.progress_pct = Some(
            percent
                .clamp(0.0, 99.0)
                .max(self.progress_pct.unwrap_or(0.0)),
        );
    }

    fn playlist(&self, title: Option<&str>, thumbnail_path: Option<String>) -> Playlist {
        let name = title.unwrap_or(&self.label);
        Playlist {
            id: self.playlist_id.clone(),
            name: if name.is_empty() {
                "YouTube".to_string()
            } else {
                name.to_string()
            },
            source_url: self.source_url.clone(),
            last_sync: None,
            track_count: 0,
            thumbnail_path,
        }
    }
}

impl TaskQueue {
    fn changed(&mut self) {
        self.revision += 1;
        let mut finished: Vec<_> = self
            .entries
            .values()
            .filter(|entry| entry.task.is_finished())
            .collect();
        if finished.len() > RETAINED_FINISHED_TASKS {
            finished.sort_by_key(|entry| std::cmp::Reverse(entry.sequence));
            let excess: Vec<_> = finished
                .into_iter()
                .skip(RETAINED_FINISHED_TASKS)
                .map(|entry| entry.task.id.clone())
                .collect();
            for id in excess {
                self.entries.remove(&id);
            }
        }
    }
}

#[derive(Clone)]
pub struct SyncManager {
    queue: Arc<Mutex<TaskQueue>>,
    db: Database,
    config: ConfigStore,
    semaphore: Arc<Semaphore>,
    recording_slot: Arc<Semaphore>,
}

struct YtDlpRun {
    downloaded: i64,
    warning: Option<String>,
    /// True when yt-dlp failed for some entries that are not merely unavailable at the
    /// source: the playlist is not complete, and must not be marked as synced.
    incomplete: bool,
}

/// How a finished yt-dlp run is shown, and whether the playlist counts as synced.
/// Returns (status, message, mark_synced).
fn run_outcome(run: &YtDlpRun) -> (&'static str, String, bool) {
    match (&run.warning, run.incomplete) {
        (Some(warning), true) => (
            "partial",
            format!(
                "Partial sync: {} track(s) downloaded; the rest failed and will be retried: {warning}",
                run.downloaded
            ),
            false,
        ),
        (Some(warning), false) if run.downloaded == 0 => {
            ("done", format!("No new downloads; yt-dlp warning: {warning}"), true)
        }
        (Some(warning), false) => (
            "done",
            format!("Downloaded {} track(s); yt-dlp warning: {warning}", run.downloaded),
            true,
        ),
        (None, _) if run.downloaded == 0 => {
            ("done", "No new downloads; the library is already up to date".to_string(), true)
        }
        (None, _) => ("done", format!("Downloaded {} track(s)", run.downloaded), true),
    }
}

/// The longest a metadata scan or a yt-dlp self-update may run before it is killed.
const YT_DLP_SCAN_TIMEOUT: Duration = Duration::from_secs(180);

/// Run `command` to completion, or kill it and fail when `limit` passes. A stalled
/// network call would otherwise hold the sync task, or the updater, for ever.
async fn output_within(
    command: &mut Command,
    limit: Duration,
    what: &str,
) -> Result<std::process::Output, String> {
    command.kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(output) => output.map_err(|e| format!("{what}: {e}")),
        Err(_) => Err(format!(
            "{what} timed out after {} s and was stopped",
            limit.as_secs()
        )),
    }
}

#[derive(Debug, Clone)]
struct PlaylistSnapshot {
    title: Option<String>,
    thumbnail_url: Option<String>,
    entries: Vec<PlaylistEntry>,
    is_playlist: bool,
}

#[derive(Debug, Clone)]
struct PlaylistEntry {
    id: String,
    title: Option<String>,
    artist: Option<String>,
    duration_s: Option<i64>,
    thumbnail_url: Option<String>,
    url: String,
    position: i64,
    is_live: bool,
    is_upcoming: bool,
}

const RETAINED_FINISHED_TASKS: usize = 30;
const MAX_PENDING_TASKS: usize = 200;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const RECORDING_STAGING: &str = ".unidtk-recordings";
const MAX_RECORD_SECONDS: u64 = 24 * 60 * 60;

impl SyncManager {
    pub fn new(db: Database, config: ConfigStore) -> Self {
        let parallelism = config.get().sync_parallelism.max(1);
        Self {
            queue: Arc::new(Mutex::new(TaskQueue::default())),
            db,
            config,
            semaphore: Arc::new(Semaphore::new(parallelism)),
            recording_slot: Arc::new(Semaphore::new(1)),
        }
    }

    pub fn start_url(&self, url: String, name: Option<String>) -> Result<String, String> {
        let url = url.trim().to_string();
        let source = parse_source(&url)?;
        let key = source_key(&source);
        let candidate_id = manual_playlist_id(&url);
        let mut existing = self.db.get_playlist(&candidate_id)?;
        if existing.is_none() && key.starts_with("youtube:") {
            existing = self.db.list_playlists()?.into_iter().find(|playlist| {
                parse_source(&playlist.source_url).is_ok_and(|url| source_key(&url) == key)
            });
        }
        let mut playlist = existing.unwrap_or_else(|| Playlist {
            id: if key.starts_with("youtube:video:") {
                format!("youtube:{}", stable_hash(&key))
            } else {
                candidate_id
            },
            name: String::new(),
            source_url: url.clone(),
            last_sync: None,
            track_count: 0,
            thumbnail_path: None,
        });
        playlist.source_url = url;
        if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
            playlist.name = name;
        }
        self.start_playlist(playlist, false)
    }

    pub fn start_existing_playlist(&self, playlist_id: String) -> Result<String, String> {
        let playlist = self
            .db
            .get_playlist(&playlist_id)?
            .ok_or_else(|| format!("Playlist not found: {playlist_id}"))?;
        self.start_playlist(playlist, false)
    }

    pub fn start_all(&self) -> Result<Vec<String>, String> {
        self.start_stale(0)
    }

    /// Queue sync only for playlists that have never been synced or whose
    /// `last_sync` is older than `max_age_secs`. Used by the background
    /// auto-sync loop so restarts within the interval don't re-scan everything.
    pub fn start_stale(&self, max_age_secs: i64) -> Result<Vec<String>, String> {
        let now = now_ts();
        let playlists = self.db.list_playlists()?;
        let mut ids = Vec::new();
        for playlist in playlists {
            let id = playlist.id.clone();
            let name = playlist.name.clone();
            let Ok(url) = parse_source(&playlist.source_url) else {
                continue;
            };
            if (is_youtube(&url) && url.path().starts_with("/live/"))
                || self.db.playlist_is_recording(&id)?
            {
                continue;
            }
            let stale = match playlist.last_sync {
                Some(ts) => now.saturating_sub(ts) >= max_age_secs,
                None => true,
            };
            if max_age_secs > 0 && !stale {
                continue;
            }
            // One failing card must not block the rest of the pass: the old
            // `?` here aborted the whole scan, silently skipping every
            // playlist after the first failure.
            match self.start_playlist(playlist, true) {
                Ok(task_id) => ids.push(task_id),
                Err(error) => {
                    unidtk_api::log(format!(
                        "mp3-player: auto-sync: queuing {name} failed: {error}"
                    ));
                }
            }
        }
        Ok(ids)
    }
    pub fn tasks(&self) -> Vec<SyncTask> {
        let queue = self.queue.lock().expect("sync task lock poisoned");
        let mut entries: Vec<_> = queue.entries.values().collect();
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.sequence));
        entries
            .into_iter()
            .map(|entry| {
                let mut task = entry.task.clone();
                task.revision = queue.revision;
                task
            })
            .collect()
    }

    async fn run_task(self, task_id: String) {
        let permit = match self.semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(error) => {
                self.update(&task_id, |task| {
                    task.status = "error".to_string();
                    task.message = Some(format!("Sync queue closed: {error}"));
                    task.finished_at = Some(now_ts());
                });
                return;
            }
        };
        let _permit = permit;

        self.update(&task_id, |task| {
            task.status = "resolving".to_string();
            task.started_at = Some(now_ts());
            task.message = None;
        });

        let task = match self.get_task(&task_id) {
            Some(task) if !task.is_finished() => task,
            _ => return,
        };
        let result = self.run_yt_dlp(&task).await;
        match &result {
            Ok(Some(run)) => {
                let (status, message, mark_synced) = run_outcome(run);
                unidtk_api::log(format!(
                    "mp3-player: sync task {} ({}): {status}, synced={mark_synced}, downloaded={}, warning={:?}",
                    task.playlist_id, task.label, run.downloaded, run.warning
                ));
            }
            Ok(None) => {}
            Err(error) => {
                unidtk_api::log(format!(
                    "mp3-player: sync task {task_id} ({}): {error}",
                    task.playlist_id
                ));
            }
        }
        match result {
            Ok(Some(run)) => {
                let (status, message, mark_synced) = run_outcome(&run);
                if mark_synced {
                    if let Err(error) = self.db.mark_playlist_synced(&task.playlist_id) {
                        self.update(&task_id, |task| {
                            task.status = "error".to_string();
                            task.message = Some(sanitize_detail(&error));
                            task.finished_at = Some(now_ts());
                        });
                        return;
                    }
                }
                self.update(&task_id, |task| {
                    task.status = status.to_string();
                    if mark_synced {
                        task.progress_pct = Some(100.0);
                        task.completed = task.total;
                    }
                    task.current = None;
                    task.downloaded = run.downloaded;
                    task.message = Some(sanitize_detail(&message));
                    task.finished_at = Some(now_ts());
                });
            }
            Ok(None) => {}
            Err(error) => {
                self.update(&task_id, |task| {
                    task.status = "error".to_string();
                    task.message = Some(sanitize_detail(&error));
                    task.finished_at = Some(now_ts());
                });
            }
        }
    }

    async fn run_yt_dlp(&self, task: &SyncTask) -> Result<Option<YtDlpRun>, String> {
        match self.fetch_playlist_snapshot(&task.source_url).await {
            Ok(snapshot) if !snapshot.is_playlist && snapshot.entries.first().is_some_and(|entry| entry.is_live) => {
                self.offer_recording(task, snapshot);
                Ok(None)
            }
            Ok(snapshot) if !snapshot.is_playlist && snapshot.entries.first().is_some_and(|entry| entry.is_upcoming) => {
                self.update(&task.id, |task| {
                    task.kind = "live".to_string();
                    if let Some(title) = snapshot.title {
                        task.label = title;
                    }
                });
                Err("The live broadcast has not started yet".to_string())
            }
            Ok(snapshot) if !snapshot.entries.is_empty() => {
                self.run_incremental_snapshot(task, snapshot).await.map(Some)
            }
            Ok(_) if is_playlist_source(&task.source_url) => Err(
                "yt-dlp metadata scan returned an empty playlist; full playlist download was not started"
                    .to_string(),
            ),
            Ok(_) => Err("No playable source was found".to_string()),
            Err(error) => Err(error),
        }
    }

    async fn run_incremental_snapshot(
        &self,
        task: &SyncTask,
        snapshot: PlaylistSnapshot,
    ) -> Result<YtDlpRun, String> {
        let library_dir = PathBuf::from(&self.config.get().library_dir);
        fs::create_dir_all(&library_dir)
            .map_err(|error| format!("Failed to create library directory: {error}"))?;

        let title = snapshot.title.clone().or_else(|| {
            snapshot
                .entries
                .first()
                .and_then(|entry| entry.title.clone())
        });
        let playlist = task.playlist(title.as_deref(), snapshot.thumbnail_url);
        let total = snapshot.entries.len() as i64;
        self.update(&task.id, |task| {
            task.label = title.unwrap_or_else(|| playlist.name.clone());
            task.kind = if snapshot.is_playlist {
                "playlist"
            } else {
                "video"
            }
            .to_string();
            task.status = "checking".to_string();
            task.total = Some(total);
            task.completed = Some(0);
            task.progress_pct = Some(0.0);
        });

        // r[storage.no-raw-db] Commit final ordering only after a successful run.
        // During a retry, appends leave all previously playable positions intact.
        let linked: HashSet<_> = self
            .db
            .list_playlist_tracks_sorted(&task.playlist_id, None, None)?
            .into_iter()
            .map(|track| track.id)
            .collect();
        let library_index = build_library_index(&library_dir);
        let mut urls = Vec::new();
        let mut missing_positions = HashMap::<String, Vec<i64>>::new();
        let mut recovered = 0;
        let mut completed = 0;
        let mut live_skips = 0;

        for entry in &snapshot.entries {
            let known = self.db.get_track(&entry.id)?;
            let path = known
                .as_ref()
                .map(|track| &track.path)
                .filter(|path| finalized_audio_file(Path::new(path)))
                .or_else(|| library_index.get(&entry.id));
            if let Some(path) = path {
                let path_ref = Path::new(path);
                let track = DownloadedTrack {
                    id: entry.id.clone(),
                    title: known
                        .as_ref()
                        .map(|track| track.title.clone())
                        .or_else(|| entry.title.clone())
                        .unwrap_or_else(|| entry.id.clone()),
                    artist: known
                        .as_ref()
                        .and_then(|track| track.artist.clone())
                        .or_else(|| entry.artist.clone()),
                    album: known
                        .as_ref()
                        .and_then(|track| track.album.clone())
                        .or_else(|| snapshot.title.clone()),
                    duration_s: known
                        .as_ref()
                        .and_then(|track| track.duration_s)
                        .or(entry.duration_s),
                    ext: path_ref
                        .extension()
                        .map(|ext| ext.to_string_lossy().into_owned()),
                    filesize: file_size(path_ref),
                    thumbnail_path: known
                        .as_ref()
                        .and_then(|track| track.thumbnail_path.clone())
                        .or_else(|| find_thumbnail_for(path_ref))
                        .or_else(|| entry.thumbnail_url.clone()),
                    path: path.clone(),
                };
                if !linked.contains(&entry.id)
                    || known.as_ref().is_some_and(|known| known.path != track.path)
                {
                    self.db.append_synced_track(&playlist, &track)?;
                }
                completed += 1;
                recovered += i64::from(known.is_none());
            } else if entry.is_live || entry.is_upcoming {
                live_skips += 1;
                completed += 1;
            } else {
                let positions = missing_positions.entry(entry.id.clone()).or_default();
                if positions.is_empty() {
                    urls.push(entry.url.clone());
                }
                positions.push(entry.position);
            }
            self.update_progress(&task.id, |task| {
                task.completed = Some(completed);
                task.set_progress(aggregate_progress(completed, total, 0.0));
            });
        }

        let live_warning = (live_skips > 0)
            .then(|| format!("{live_skips} live or upcoming entries require a manual recording"));
        if urls.is_empty() {
            self.update(&task.id, |task| task.status = "finalizing".to_string());
            self.sync_playlist_order(&playlist.id, &snapshot.entries)?;
            return Ok(YtDlpRun {
                downloaded: recovered,
                warning: live_warning,
                incomplete: false,
            });
        }

        self.update(&task.id, |task| {
            task.status = "downloading".to_string();
            task.completed = Some(completed);
            task.downloaded = recovered;
            task.set_progress(aggregate_progress(completed, total, 0.0));
        });

        match self
            .run_yt_dlp_download(task, &playlist, &urls, missing_positions, completed)
            .await
        {
            Ok(mut run) => {
                run.downloaded += recovered;
                if run.warning.is_none() {
                    run.warning = live_warning;
                }
                if !run.incomplete {
                    self.update(&task.id, |task| task.status = "finalizing".to_string());
                    self.sync_playlist_order(&playlist.id, &snapshot.entries)?;
                }
                Ok(run)
            }
            Err(detail) if completed > live_skips => Ok(YtDlpRun {
                downloaded: self
                    .get_task(&task.id)
                    .map_or(recovered, |task| task.downloaded),
                warning: Some(detail),
                incomplete: true,
            }),
            Err(detail) => Err(detail),
        }
    }

    fn sync_playlist_order(
        &self,
        playlist_id: &str,
        entries: &[PlaylistEntry],
    ) -> Result<(), String> {
        let linked: HashSet<_> = self
            .db
            .list_playlist_tracks_sorted(playlist_id, None, None)?
            .into_iter()
            .filter(|track| finalized_audio_file(Path::new(&track.path)))
            .map(|track| track.id)
            .collect();
        let ordered: Vec<_> = entries
            .iter()
            .filter(|entry| linked.contains(&entry.id))
            .map(|entry| (entry.position, entry.id.clone()))
            .collect();
        self.db.sync_playlist_positions(playlist_id, &ordered)
    }

    async fn run_yt_dlp_download(
        &self,
        task: &SyncTask,
        playlist: &Playlist,
        urls: &[String],
        mut positions: HashMap<String, Vec<i64>>,
        mut completed: i64,
    ) -> Result<YtDlpRun, String> {
        let config = self.config.get();
        let library_dir = PathBuf::from(&config.library_dir);
        let output_template = library_dir
            .join("%(uploader)s")
            .join("%(title)s [%(id)s].%(ext)s");
        let total = completed
            + positions
                .values()
                .map(|slots| slots.len() as i64)
                .sum::<i64>();
        let starting_downloads = self.get_task(&task.id).map_or(0, |task| task.downloaded);

        let mut validated_urls = Vec::with_capacity(urls.len());
        for raw in urls {
            let parsed = parse_source(raw)?;
            validated_urls.push(parsed.as_str().to_string());
        }

        let mut command = Command::new(self.config.resolve_yt_dlp());
        apply_headless_flags(&mut command);
        command
            .kill_on_drop(true)
            .arg("--ignore-config")
            .arg("-f")
            .arg("bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio[ext=aac]/bestaudio")
            .arg("--cookies-from-browser")
            .arg(config.cookies_browser)
            .arg("--extractor-args")
            .arg("youtubetab:skip=authcheck")
            .arg("--match-filter")
            .arg("live_status!=?is_live & live_status!=?is_upcoming")
            .arg("--no-playlist")
            .arg("--add-metadata")
            .arg("--embed-thumbnail")
            .arg("--embed-metadata")
            .arg("--write-thumbnail")
            .arg("--no-overwrites")
            .arg("--print")
            .arg("after_move:%()j")
            .arg("--progress")
            .arg("--newline")
            .arg("--progress-template")
            .arg("download:download:%(info.id)s\t%(progress._percent_str)s\t%(info.title)s")
            .arg("--ignore-errors")
            .arg("-o")
            .arg(output_template)
            .arg("--batch-file")
            .arg("-")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::piped());

        let mut child = command
            .spawn()
            .map_err(|error| format!("Failed to start yt-dlp: {error}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "yt-dlp input is unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "yt-dlp stdout was not captured".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "yt-dlp stderr was not captured".to_string())?;
        let urls = validated_urls.join("\n") + "\n";
        let writer = tokio::spawn(async move { stdin.write_all(urls.as_bytes()).await });

        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_capture = stderr_lines.clone();
        let stderr_reader = tokio::spawn(async move {
            let mut lines = ByteLines::new(stderr);
            while let Ok(Some(raw)) = lines.next_line().await {
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(mut captured) = stderr_capture.lock() {
                    captured.push(line.chars().take(400).collect());
                    if captured.len() > 20 {
                        captured.remove(0);
                    }
                }
            }
        });

        let mut downloaded = 0;
        // yt-dlp writes to stdout through the Windows console code page, and
        // some titles carry bytes that are not valid UTF-8: `lines()` fails
        // with "invalid utf-8 sequence" and the whole run is reported as
        // partial, so a playlist would never be marked as synced. Read raw
        // byte lines and decode them lossily instead.
        let mut lines = ByteLines::new(stdout);
        let read: Result<(), String> = async {
            while let Some(line) = lines
                .next_line()
                .await
                .map_err(|error| format!("Failed reading yt-dlp output: {error}"))?
            {
                let line = String::from_utf8_lossy(&line);
                let trimmed = line.trim();
                if let Some((id, percent, title)) = parse_progress_line(trimmed) {
                    let count = positions.get(id).map_or(0, Vec::len) as f64;
                    self.update_progress(&task.id, |task| {
                        task.current = Some(title.to_string());
                        task.set_progress(aggregate_progress(
                            completed,
                            total,
                            count * percent / 100.0,
                        ));
                    });
                } else if trimmed.starts_with('{') {
                    let value = serde_json::from_str::<Value>(trimmed)
                        .map_err(|error| format!("yt-dlp returned invalid JSON: {error}"))?;
                    if let Some(track) = extract_track(&value, &library_dir) {
                        let track = transcode_unsupported_audio_to_m4a(track).await;
                        if let Some(slots) = positions.remove(&track.id) {
                            self.db.append_synced_track(playlist, &track)?;
                            completed += slots.len() as i64;
                            downloaded += 1;
                            self.update(&task.id, |task| {
                                task.downloaded = starting_downloads + downloaded;
                                task.completed = Some(completed);
                                task.current = Some(track.title.clone());
                                task.set_progress(aggregate_progress(completed, total, 0.0));
                            });
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = read {
            let _ = child.kill().await;
            writer.abort();
            stderr_reader.abort();
            return Err(error);
        }

        let status = child
            .wait()
            .await
            .map_err(|error| format!("Failed waiting for yt-dlp: {error}"))?;
        let _ = stderr_reader.await;
        if !status.success() {
            let detail = format_yt_dlp_failure(&status.to_string(), &stderr_lines);
            let (errors, unavailable) = yt_dlp_error_stats(&stderr_lines);
            if errors > 0 && errors == unavailable {
                return Ok(YtDlpRun {
                    downloaded,
                    warning: Some(format!(
                        "{unavailable} unavailable video(s) in the source were skipped"
                    )),
                    incomplete: false,
                });
            }
            return if downloaded > 0 {
                Ok(YtDlpRun {
                    downloaded,
                    warning: Some(detail),
                    incomplete: true,
                })
            } else {
                Err(detail)
            };
        }
        writer
            .await
            .map_err(|error| format!("Download input failed: {error}"))?
            .map_err(|error| format!("Sending links to yt-dlp failed: {error}"))?;
        if !positions.is_empty() {
            let detail = format!(
                "{} individual sources produced no playable audio",
                positions.len()
            );
            return if downloaded > 0 {
                Ok(YtDlpRun {
                    downloaded,
                    warning: Some(detail),
                    incomplete: true,
                })
            } else {
                Err(detail)
            };
        }
        Ok(YtDlpRun {
            downloaded,
            warning: None,
            incomplete: false,
        })
    }

    async fn fetch_playlist_snapshot(&self, source_url: &str) -> Result<PlaylistSnapshot, String> {
        let validated = parse_source(source_url)?;
        let config = self.config.get();
        let mut command = Command::new(self.config.resolve_yt_dlp());
        apply_headless_flags(&mut command);
        command
            .arg("--ignore-config")
            .arg("--cookies-from-browser")
            .arg(config.cookies_browser)
            .arg("--extractor-args")
            .arg("youtubetab:skip=authcheck")
            .arg("--flat-playlist")
            .arg("--dump-single-json")
            .arg("--ignore-errors")
            .arg("--no-warnings")
            .arg("--")
            .arg(validated.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = output_within(
            &mut command,
            YT_DLP_SCAN_TIMEOUT,
            "Scanning playlist metadata with yt-dlp",
        )
        .await?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            let detail = stderr.trim();
            return Err(if detail.is_empty() {
                format!("yt-dlp metadata scan exited with {}", output.status)
            } else {
                format!(
                    "yt-dlp metadata scan exited with {}: {detail}",
                    output.status
                )
            });
        }

        let json = stdout
            .lines()
            .find(|line| line.trim_start().starts_with('{'))
            .ok_or_else(|| {
                if stderr.trim().is_empty() {
                    "yt-dlp metadata scan did not return JSON".to_string()
                } else {
                    format!("yt-dlp could not open the source: {}", stderr.trim())
                }
            })?;
        let value = serde_json::from_str::<Value>(json)
            .map_err(|e| format!("yt-dlp metadata JSON was invalid: {e}"))?;
        Ok(extract_playlist_snapshot(&value, source_url))
    }

    fn start_playlist(&self, playlist: Playlist, background: bool) -> Result<String, String> {
        let key = source_key(&parse_source(&playlist.source_url)?);
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        if let Some(active) = queue.entries.values_mut().find(|entry| {
            !entry.task.is_finished()
                && (entry.source_key == key || entry.task.playlist_id == playlist.id)
        }) {
            active.background &= background;
            return Ok(active.task.id.clone());
        }
        if queue
            .entries
            .values()
            .filter(|entry| !entry.task.is_finished())
            .count()
            >= MAX_PENDING_TASKS
        {
            return Err("Too many downloads are waiting in the queue".to_string());
        }

        queue.sequence += 1;
        let sequence = queue.sequence;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let task_id = format!("sync-{}-{}-{sequence}", now.as_nanos(), std::process::id());
        let name = playlist.name.trim();
        let task = SyncTask {
            id: task_id.clone(),
            playlist_id: playlist.id,
            label: if parse_source(name).is_ok() {
                String::new()
            } else {
                name.to_string()
            },
            source_url: playlist.source_url,
            status: "queued".to_string(),
            progress_pct: None,
            current: None,
            downloaded: 0,
            message: None,
            queued_at: now_ts(),
            started_at: None,
            finished_at: None,
            revision: 0,
            kind: "unknown".to_string(),
            total: None,
            completed: None,
            record_seconds: None,
            recorded_seconds: None,
            record_ends_ago: 0,
        };
        let (cancel, _) = watch::channel(false);
        queue.entries.insert(
            task_id.clone(),
            TaskEntry {
                task,
                source_key: key,
                sequence,
                background,
                cancel,
                last_progress: None,
                thumbnail_url: playlist.thumbnail_path,
            },
        );
        queue.changed();
        drop(queue);
        self.emit();

        let manager = self.clone();
        let run_id = task_id.clone();
        unidtk_api::async_runtime::spawn(async move { manager.run_task(run_id).await });
        Ok(task_id)
    }

    fn offer_recording(&self, task: &SyncTask, snapshot: PlaylistSnapshot) {
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        let Some(entry) = queue.entries.get_mut(&task.id) else {
            return;
        };
        entry.task.kind = "live".to_string();
        if let Some(title) = snapshot.title {
            entry.task.label = title;
        }
        entry.thumbnail_url = snapshot.thumbnail_url;
        if entry.background {
            entry.task.finish(
                "cancelled",
                Some("Live broadcasts require a manual recording"),
            );
        } else {
            entry.task.status = "awaiting_duration".to_string();
            entry.task.finished_at = None;
        }
        queue.changed();
        drop(queue);
        self.emit();
    }

    pub fn start_recording(
        &self,
        task_id: String,
        duration_seconds: u64,
        ends_ago_seconds: u64,
    ) -> Result<String, String> {
        if ends_ago_seconds > MAX_RECORD_SECONDS {
            return Err("The recording cannot end further back than 24 hours".to_string());
        }
        if !(1..=MAX_RECORD_SECONDS).contains(&duration_seconds) {
            return Err("Choose a recording length between 1 second and 24 hours".to_string());
        }
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        let entry = queue
            .entries
            .get_mut(&task_id)
            .ok_or_else(|| "Download task was not found".to_string())?;
        if entry.task.kind == "live"
            && entry.task.record_seconds.is_some()
            && !entry.task.is_finished()
        {
            return Ok(task_id);
        }
        if entry.task.status != "awaiting_duration" {
            return Err("This task is not waiting for a recording duration".to_string());
        }
        entry.task.status = "queued".to_string();
        entry.task.record_seconds = Some(duration_seconds);
        entry.task.record_ends_ago = ends_ago_seconds;
        let cancel = entry.cancel.subscribe();
        let thumbnail = entry.thumbnail_url.clone();
        queue.changed();
        drop(queue);
        self.emit();

        let manager = self.clone();
        let run_id = task_id.clone();
        unidtk_api::async_runtime::spawn(async move {
            manager
                .run_recording(
                    &run_id,
                    RecordInterval {
                        length: Duration::from_secs(duration_seconds),
                        ends_ago: Duration::from_secs(ends_ago_seconds),
                    },
                    cancel,
                    thumbnail,
                )
                .await;
        });
        Ok(task_id)
    }

    pub fn cancel(&self, task_id: String) -> Result<(), String> {
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        let entry = queue
            .entries
            .get_mut(&task_id)
            .ok_or_else(|| "Download task was not found".to_string())?;
        if entry.task.status == "cancelled" {
            return Ok(());
        }
        if !cancel_recording(entry) {
            return Err("This recording can no longer be cancelled".to_string());
        }
        queue.changed();
        drop(queue);
        self.emit();
        Ok(())
    }

    pub fn cancel_recordings(&self) {
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        let mut changed = false;
        for entry in queue.entries.values_mut() {
            changed |= cancel_recording(entry);
        }
        if changed {
            queue.changed();
            drop(queue);
            self.emit();
        }
    }

    pub fn retry(&self, task_id: String) -> Result<String, String> {
        let task = self
            .get_task(&task_id)
            .ok_or_else(|| "Download task was not found".to_string())?;
        if !matches!(task.status.as_str(), "error" | "partial" | "cancelled") {
            return Err("Only failed or cancelled tasks can be retried".to_string());
        }
        self.start_url(task.source_url, Some(task.label))
    }

    async fn run_recording(
        &self,
        task_id: &str,
        interval: RecordInterval,
        mut cancel: watch::Receiver<bool>,
        thumbnail: Option<String>,
    ) {
        let duration = interval.length;
        let permit = tokio::select! {
            permit = self.recording_slot.acquire() => permit,
            _ = cancelled(&mut cancel) => return,
        };
        let Ok(_permit) = permit else { return };
        let Some(task) = self.get_task(task_id) else {
            return;
        };
        if task.is_finished() || *cancel.borrow() {
            return;
        }

        self.update(task_id, |task| {
            task.status = "recording".to_string();
            task.started_at = Some(now_ts());
            task.recorded_seconds = Some(0.0);
            task.progress_pct = Some(0.0);
        });
        if *cancel.borrow() {
            self.update(task_id, |task| task.finish("cancelled", None));
            return;
        }

        let library_dir = PathBuf::from(&self.config.get().library_dir);
        let staging_dir = library_dir.join(RECORDING_STAGING).join(task_id);
        let mut created_staging = false;
        let mut seconds = 0.0_f64;
        // The progress closure must own everything it touches ('static): the
        // manager clone, the task id and the full duration, not borrows of
        // this method's frame.
        let progress_manager = self.clone();
        let progress_task_id = task_id.to_string();
        let progress_duration = duration;
        let seconds_cell = Arc::new(Mutex::new(0.0_f64));
        let progress_seconds_cell = seconds_cell.clone();
        let result = async {
            let staging_root = staging_dir
                .parent()
                .ok_or_else(|| "Failed to locate the recording folder".to_string())?;
            fs::create_dir_all(staging_root)
                .map_err(|error| format!("Failed to prepare the recording folder: {error}"))?;
            fs::create_dir(&staging_dir)
                .map_err(|error| format!("Failed to create the recording folder: {error}"))?;
            created_staging = true;
            let output = record_live(
                self.config.clone(),
                task.source_url.clone(),
                staging_dir.clone(),
                interval,
                cancel.clone(),
                move |elapsed| {
                    let total = progress_duration.as_secs_f64();
                    let mut cell = match progress_seconds_cell.lock() {
                        Ok(cell) => cell,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    *cell = cell.max(elapsed);
                    let recorded = *cell;
                    drop(cell);
                    progress_manager.update_progress(&progress_task_id, |task| {
                        task.recorded_seconds = Some(recorded);
                        task.set_progress(recorded * 100.0 / total);
                    });
                },
            )
            .await?;
            seconds = seconds_cell.lock().map(|cell| *cell).unwrap_or(0.0);
            self.begin_recording_finalization(task_id, seconds)?;
            self.publish_recording(&task, &output, &library_dir, thumbnail, seconds)
        }
        .await;

        // The source is a single uniquely named directory created for this attempt.
        if created_staging {
            let _ = fs::remove_file(staging_dir.join("live.m4a"));
            let _ = fs::remove_file(staging_dir.join("live.ts"));
            let _ = fs::remove_dir_all(staging_dir.join("segments"));
            let _ = fs::remove_dir(&staging_dir);
        }
        self.update(task_id, |task| match result {
            Ok(()) if seconds + 1.0 < duration.as_secs_f64() => {
                task.downloaded = 1;
                task.finish(
                    "partial",
                    Some("The broadcast ended early. The recorded audio was saved"),
                );
            }
            Ok(()) => {
                task.progress_pct = Some(100.0);
                task.downloaded = 1;
                task.finish("done", None);
            }
            Err(_) if *cancel.borrow() => task.finish("cancelled", None),
            Err(error) => task.finish("error", Some(&sanitize_detail(&error))),
        });
    }

    fn begin_recording_finalization(&self, task_id: &str, seconds: f64) -> Result<(), String> {
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        let entry = queue
            .entries
            .get_mut(task_id)
            .ok_or_else(|| "Download task was not found".to_string())?;
        if *entry.cancel.borrow() || entry.task.is_finished() {
            return Err("Recording cancelled".to_string());
        }
        entry.task.status = "finalizing".to_string();
        entry.task.recorded_seconds = Some(seconds);
        queue.changed();
        drop(queue);
        self.emit();
        Ok(())
    }

    fn publish_recording(
        &self,
        task: &SyncTask,
        staged: &Path,
        library_dir: &Path,
        thumbnail: Option<String>,
        seconds: f64,
    ) -> Result<(), String> {
        let folder = library_dir.join("Live recordings");
        fs::create_dir_all(&folder)
            .map_err(|error| format!("Failed to prepare the library folder: {error}"))?;
        let id = format!("live-{}", task.id);
        let stem: String = task
            .label
            .chars()
            .map(|ch| {
                if ch.is_control() || "<>:\"/\\|?*".contains(ch) {
                    '_'
                } else {
                    ch
                }
            })
            .take(80)
            .collect();
        let filename = format!("{} [{id}].m4a", stem.trim());
        let path = folder.join(filename);
        let filesize = file_size(staged)
            .filter(|size| *size > 0)
            .ok_or_else(|| "The finished recording is empty".to_string())?;
        let track = DownloadedTrack {
            id,
            title: task.label.clone(),
            artist: None,
            album: Some(task.label.clone()),
            duration_s: (seconds > 0.0).then(|| seconds.round() as i64),
            path: path.to_string_lossy().into_owned(),
            ext: Some("m4a".to_string()),
            filesize: Some(filesize),
            thumbnail_path: thumbnail.clone(),
        };
        let playlist = task.playlist(None, thumbnail);
        self.db.stage_recording(&playlist, &track)?;
        if let Err(error) = fs::rename(staged, path) {
            let _ = self.db.discard_pending_recording(&track.id);
            return Err(format!(
                "Failed to save the recording in the library: {error}"
            ));
        }
        self.db.publish_synced_track(&playlist, 0, &track, true)
    }

    fn get_task(&self, task_id: &str) -> Option<SyncTask> {
        self.queue
            .lock()
            .expect("sync task lock poisoned")
            .entries
            .get(task_id)
            .map(|entry| entry.task.clone())
    }

    fn update(&self, task_id: &str, update: impl FnOnce(&mut SyncTask)) {
        self.apply_update(task_id, false, update);
    }

    fn update_progress(&self, task_id: &str, update: impl FnOnce(&mut SyncTask)) {
        self.apply_update(task_id, true, update);
    }

    fn apply_update(&self, task_id: &str, progress: bool, update: impl FnOnce(&mut SyncTask)) {
        let mut queue = self.queue.lock().expect("sync task lock poisoned");
        let Some(entry) = queue.entries.get_mut(task_id) else {
            return;
        };
        if entry.task.is_finished() {
            return;
        }
        if progress {
            let now = Instant::now();
            if entry
                .last_progress
                .is_some_and(|last| now.duration_since(last) < PROGRESS_INTERVAL)
            {
                return;
            }
            entry.last_progress = Some(now);
        }
        update(&mut entry.task);
        queue.changed();
        drop(queue);
        self.emit();
    }

    fn emit(&self) {
        unidtk_api::emit(
            "sync-tasks",
            serde_json::to_value(self.tasks()).unwrap_or(Value::Null),
        );
    }
}

fn cancel_recording(entry: &mut TaskEntry) -> bool {
    if entry.task.kind != "live"
        || !matches!(
            entry.task.status.as_str(),
            "queued" | "recording" | "awaiting_duration"
        )
    {
        return false;
    }
    entry.cancel.send_replace(true);
    if entry.task.status != "recording" {
        entry.task.finish("cancelled", None);
    }
    true
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        let requested = *cancel.borrow_and_update();
        if requested || cancel.changed().await.is_err() {
            break;
        }
    }
}

fn aggregate_progress(completed: i64, total: i64, fraction: f64) -> f64 {
    (completed as f64 + fraction) * 100.0 / total.max(1) as f64
}

pub(crate) fn parse_source(input: &str) -> Result<url::Url, String> {
    let invalid = || "Enter a valid HTTP or HTTPS media URL".to_string();
    if input.is_empty()
        || input.starts_with('-')
        || input.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid());
    }
    let url = url::Url::parse(input).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(invalid());
    }
    Ok(url)
}

fn is_youtube(url: &url::Url) -> bool {
    matches!(
        url.host_str(),
        Some(
            "www.youtube.com" | "youtube.com" | "music.youtube.com" | "m.youtube.com" | "youtu.be"
        )
    )
}

fn source_key(url: &url::Url) -> String {
    if is_youtube(url) {
        if let Some((_, list)) = url.query_pairs().find(|(name, value)| {
            name == "list"
                && !value.is_empty()
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        }) {
            return format!("youtube:playlist:{list}");
        }
        let id = if url.path() == "/watch" {
            url.query_pairs()
                .find(|(name, _)| name == "v")
                .map(|(_, id)| id.into_owned())
        } else {
            let path = url.path();
            let path_id = if url.host_str() == Some("youtu.be") {
                path.strip_prefix('/')
            } else {
                ["/live/", "/shorts/", "/embed/"]
                    .into_iter()
                    .find_map(|prefix| path.strip_prefix(prefix))
            };
            path_id.map(|id| id.trim_end_matches('/').to_string())
        };
        if let Some(id) = id.filter(|id| crate::library::db::is_youtube_id(id)) {
            return format!("youtube:video:{id}");
        }
    }
    let mut url = url.clone();
    url.set_fragment(None);
    format!("url:{url}")
}

fn sanitize_detail(message: &str) -> String {
    if message.contains(":\\")
        || message.contains(":/") && !message.contains("://")
        || message.contains("/home/")
        || message.contains("/Users/")
    {
        return "The download tool reported a local file or browser-session error".to_string();
    }
    message
        .split_whitespace()
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if lower.contains("http://") || lower.contains("https://") {
                "[URL]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(500)
        .collect()
}

// yt-dlp refuses to work reliably once its build is >90 days old (YouTube
// keeps changing the signature/cipher logic it depends on), and the sync UI
// has no human in the loop to notice the warning and click "Update yt-dlp".
// So every shell that builds an AppState gets this for free at startup.
const AUTO_UPDATE_INTERVAL_SECS: u64 = 20 * 60 * 60;

fn ytdlp_marker_path(config: &ConfigStore) -> PathBuf {
    config.path().with_file_name(".ytdlp_last_update")
}

/// Time (unix seconds) of the last automatic yt-dlp check, for the submodule status
/// in the settings registry.
pub fn ytdlp_last_update(config: &ConfigStore) -> Option<u64> {
    fs::read_to_string(ytdlp_marker_path(config))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
}

/// Best-effort, throttled background self-update. Runs at most once per
/// AUTO_UPDATE_INTERVAL_SECS so we don't hit yt-dlp's GitHub release check
/// (and add startup latency) on every single launch.
pub async fn spawn_auto_update(config: ConfigStore) {
    if !config.get().auto_update_enabled || crate::commands::should_stop_background() {
        return;
    }
    let marker = ytdlp_marker_path(&config);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Ok(text) = fs::read_to_string(&marker) {
        if let Ok(last) = text.trim().parse::<u64>() {
            if now.saturating_sub(last) < AUTO_UPDATE_INTERVAL_SECS {
                return;
            }
        }
    }
    if update_yt_dlp(config).await.is_ok() {
        let _ = fs::write(&marker, now.to_string());
    }
}

/// Delay before the first auto-sync pass so yt-dlp update / app attach settle.
const AUTO_SYNC_STARTUP_DELAY_SECS: u64 = 90;

/// Periodically re-sync every local playlist against its YouTube/YTM source:
/// new tracks download, removed tracks are pruned from the playlist links.
/// Controlled by `auto_sync_enabled` / `auto_sync_interval_hours` in config.toml.
pub async fn spawn_auto_playlist_sync(sync: SyncManager, config: ConfigStore) {
    tokio::time::sleep(Duration::from_secs(AUTO_SYNC_STARTUP_DELAY_SECS)).await;

    loop {
        if crate::commands::is_shutting_down() {
            break;
        }
        let cfg = config.get();
        unidtk_api::log(format!(
            "mp3-player: auto-sync pass: enabled={} suspended={} interval={}h",
            cfg.auto_sync_enabled,
            crate::commands::is_suspended(),
            cfg.auto_sync_interval_hours
        ));
        if cfg.auto_sync_enabled && !crate::commands::should_stop_background() {
            let max_age_secs = (cfg.auto_sync_interval_hours * 3600.0).round() as i64;
            match sync.start_stale(max_age_secs.max(1)) {
                Ok(ids) if !ids.is_empty() => {
                    unidtk_api::log(format!(
                        "mp3-player: auto-sync queued {} playlist(s)",
                        ids.len()
                    ));
                    unidtk_api::emit(
                        "sync-auto",
                        serde_json::json!({
                            "queued": ids.len(),
                            "taskIds": ids,
                        }),
                    );
                }
                Ok(_) => {}
                Err(_) => {
                    // Soft-fail: next interval retries. Avoid panicking the loop.
                }
            }
        }

        let sleep_secs = (config.get().auto_sync_interval_hours * 3600.0)
            .clamp(15.0 * 60.0, 7.0 * 24.0 * 3600.0) as u64;
        tokio::time::sleep(Duration::from_secs(sleep_secs.max(60))).await;
    }
}

/// Hide the Windows console that console-subsystem tools (yt-dlp.exe) flash
/// when spawned from a GUI host. Without CREATE_NO_WINDOW auto-sync pops a
/// black terminal for every playlist scan/download.
fn apply_headless_flags(command: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = command;
}

pub async fn update_yt_dlp(config: ConfigStore) -> Result<String, String> {
    let mut command = Command::new(config.resolve_yt_dlp());
    apply_headless_flags(&mut command);
    command
        .arg("-U")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = output_within(&mut command, YT_DLP_SCAN_TIMEOUT, "yt-dlp -U").await?;
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if output.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(format!("yt-dlp -U failed: {}", text.trim()))
    }
}

/// Byte lines of a piped child stream. `BufReader::lines()` aborts on the first
/// byte that is not valid UTF-8 — yt-dlp titles carry such bytes — so the raw
/// bytes are kept and decoded with [`String::from_utf8_lossy`] by the caller.
struct ByteLines<R> {
    reader: BufReader<R>,
}

impl<R: tokio::io::AsyncRead + Unpin> ByteLines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::new(reader),
        }
    }

    async fn next_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        use tokio::io::AsyncBufReadExt as _;
        let mut buffer = Vec::new();
        let read = self.reader.read_until(b'\n', &mut buffer).await?;
        if read == 0 {
            return Ok(None);
        }
        if buffer.last() == Some(&b'\n') {
            buffer.pop();
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
        }
        Ok(Some(buffer))
    }
}

fn parse_progress_line(line: &str) -> Option<(&str, f64, &str)> {
    let mut fields = line.strip_prefix("download:")?.splitn(3, '\t');
    let id = fields.next()?;
    let percent = fields
        .next()?
        .trim()
        .trim_end_matches('%')
        .trim()
        .parse::<f64>()
        .ok()?;
    let title = fields.next().unwrap_or_default();
    percent
        .is_finite()
        .then_some((id, percent.clamp(0.0, 100.0), title))
}

/// Counts the yt-dlp error lines, and how many of them mean "entry unavailable at the
/// source" (deleted/private/region-locked). Such skips must not mark the sync as failed:
/// there is nothing more to download, the playlist is simply shorter than the source.
fn yt_dlp_error_stats(stderr_lines: &Arc<Mutex<Vec<String>>>) -> (usize, usize) {
    let Ok(guard) = stderr_lines.lock() else {
        return (0, 0);
    };
    let mut errors = 0usize;
    let mut unavailable = 0usize;
    for line in guard.iter() {
        if !line.contains("ERROR:") {
            continue;
        }
        errors += 1;
        let lower = line.to_ascii_lowercase();
        if lower.contains("video unavailable")
            || lower.contains("this video is not available")
            || lower.contains("private video")
            || lower.contains("members-only")
            || lower.contains("not available in your country")
            || lower.contains("has already been recorded in the archive")
        {
            unavailable += 1;
        }
    }
    (errors, unavailable)
}

fn format_yt_dlp_failure(status: &str, stderr_lines: &Arc<Mutex<Vec<String>>>) -> String {
    let lines = stderr_lines
        .lock()
        .map(|captured| {
            let mut tail: Vec<_> = captured.iter().rev().take(4).cloned().collect();
            tail.reverse();
            tail
        })
        .unwrap_or_default();

    if lines.is_empty() {
        format!("yt-dlp exited with status {status}")
    } else {
        format!("yt-dlp exited with status {status}: {}", lines.join(" | "))
    }
}

fn is_playlist_source(source_url: &str) -> bool {
    parse_source(source_url).is_ok_and(|url| source_key(&url).starts_with("youtube:playlist:"))
}

fn extract_playlist_snapshot(value: &Value, source_url: &str) -> PlaylistSnapshot {
    let title = string_field(value, &["playlist_title", "playlist", "title"]);
    let thumbnail_url = thumbnail_url(value);
    let mut entries = Vec::new();

    if let Some(items) = value.get("entries").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            if let Some(entry) = extract_playlist_entry(item, source_url, (index + 1) as i64) {
                entries.push(entry);
            }
        }
    } else if let Some(entry) = extract_playlist_entry(value, source_url, 1) {
        entries.push(entry);
    }

    PlaylistSnapshot {
        title,
        thumbnail_url,
        entries,
        is_playlist: value.get("entries").is_some(),
    }
}

fn extract_playlist_entry(
    value: &Value,
    source_url: &str,
    fallback_position: i64,
) -> Option<PlaylistEntry> {
    let id = string_field(value, &["id", "display_id", "url"])?;
    let id = id
        .trim()
        .trim_start_matches("https://music.youtube.com/watch?v=")
        .trim_start_matches("https://www.youtube.com/watch?v=")
        .trim_start_matches("https://youtube.com/watch?v=")
        .split(['&', '#'])
        .next()
        .unwrap_or(&id)
        .to_string();
    if id.is_empty() {
        return None;
    }
    let title = string_field(value, &["title", "track", "fulltitle"]);
    let artist = string_field(value, &["artist", "uploader", "creator", "channel"]);
    let duration_s = int_field(value, &["duration"]).or_else(|| {
        value
            .get("duration")
            .and_then(Value::as_f64)
            .map(|seconds| seconds.round() as i64)
    });
    let position =
        int_field(value, &["playlist_index", "playlist_autonumber"]).unwrap_or(fallback_position);
    let url = string_field(value, &["webpage_url", "original_url", "url"])
        .and_then(|url| parse_source(&url).ok())
        .map(|url| url.to_string())
        .unwrap_or_else(|| {
            if source_url.contains("music.youtube.com") {
                format!("https://music.youtube.com/watch?v={id}")
            } else {
                format!("https://www.youtube.com/watch?v={id}")
            }
        });

    Some(PlaylistEntry {
        id,
        title,
        artist,
        duration_s,
        thumbnail_url: thumbnail_url(value),
        url,
        position,
        is_live: value.get("is_live").and_then(Value::as_bool) == Some(true)
            || value.get("live_status").and_then(Value::as_str) == Some("is_live"),
        is_upcoming: value.get("live_status").and_then(Value::as_str) == Some("is_upcoming"),
    })
}

fn extract_track(value: &Value, library_dir: &Path) -> Option<DownloadedTrack> {
    let id = string_field(value, &["id", "display_id"])?;
    let title = string_field(value, &["title", "track", "fulltitle"]).unwrap_or_else(|| id.clone());
    let artist = string_field(value, &["artist", "uploader", "creator", "channel"]);
    let album = string_field(value, &["album"]);
    let duration_s = int_field(value, &["duration"]).or_else(|| {
        value
            .get("duration")
            .and_then(Value::as_f64)
            .map(|seconds| seconds.round() as i64)
    });
    let requested = value
        .get("requested_downloads")
        .and_then(Value::as_array)
        .and_then(|items| items.first());
    let path = requested
        .and_then(|download| string_field(download, &["filepath", "filename", "_filename"]))
        .or_else(|| string_field(value, &["filepath", "_filename", "filename"]))
        .filter(|path| finalized_audio_file(Path::new(path)))
        .or_else(|| locate_download_by_id(library_dir, &id));
    let path = path?;
    let path_ref = Path::new(&path);
    let ext = path_ref
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .or_else(|| string_field(value, &["ext"]));
    let filesize = requested
        .and_then(|download| int_field(download, &["filesize", "filesize_approx"]))
        .or_else(|| int_field(value, &["filesize", "filesize_approx"]))
        .or_else(|| file_size(path_ref));
    let thumbnail_path = find_thumbnail_for(path_ref).or_else(|| thumbnail_url(value));
    Some(DownloadedTrack {
        id,
        title,
        artist,
        album,
        duration_s,
        path,
        ext,
        filesize,
        thumbnail_path,
    })
}

/// Pure-Rust `symphonia` supports AAC/MP4/MP3/FLAC/Vorbis/ALAC/WAV, not Opus/WebM.
/// When `yt-dlp` falls back to `.opus` or `.webm`, transcode it to AAC `.m4a`
/// via `ffmpeg.exe` so downloaded tracks remain directly playable.
async fn transcode_unsupported_audio_to_m4a(mut track: DownloadedTrack) -> DownloadedTrack {
    let src_path = Path::new(&track.path);
    let ext = src_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(ext.as_deref(), Some("opus" | "webm")) {
        return track;
    }

    let target_m4a = src_path.with_extension("m4a");
    let Some(stem) = src_path.file_stem().and_then(|s| s.to_str()) else {
        return track;
    };
    let tmp_m4a = src_path.with_file_name(format!("{stem}.tmp.m4a"));
    let _ = fs::remove_file(&tmp_m4a);

    let mut command = Command::new("ffmpeg.exe");
    apply_headless_flags(&mut command);
    command
        .kill_on_drop(true)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(src_path)
        .args([
            "-vn",
            "-sn",
            "-dn",
            "-map_metadata",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-f",
            "ipod",
            "-y",
        ])
        .arg(&tmp_m4a)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let outcome = tokio::time::timeout(Duration::from_secs(120), command.output()).await;
    match outcome {
        Ok(Ok(output)) if output.status.success() && file_size(&tmp_m4a).is_some_and(|s| s > 0) => {
            if let Err(err) = fs::rename(&tmp_m4a, &target_m4a) {
                unidtk_api::log(format!("sync: ffmpeg rename to m4a failed: {err}"));
                let _ = fs::remove_file(&tmp_m4a);
                return track;
            }
            let _ = fs::remove_file(src_path);
            track.path = target_m4a.to_string_lossy().into_owned();
            track.ext = Some("m4a".to_string());
            track.filesize = file_size(&target_m4a);
            track.thumbnail_path = find_thumbnail_for(&target_m4a).or(track.thumbnail_path);
            track
        }
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            unidtk_api::log(format!(
                "sync: ffmpeg transcode fallback failed ({}): {}",
                output.status,
                stderr.trim()
            ));
            let _ = fs::remove_file(&tmp_m4a);
            track
        }
        Ok(Err(err)) => {
            unidtk_api::log(format!("sync: ffmpeg.exe unavailable for opus/webm fallback: {err}"));
            let _ = fs::remove_file(&tmp_m4a);
            track
        }
        Err(_) => {
            unidtk_api::log("sync: ffmpeg transcode fallback timed out");
            let _ = fs::remove_file(&tmp_m4a);
            track
        }
    }
}

fn locate_download_by_id(library_dir: &Path, id: &str) -> Option<String> {
    let entries = fs::read_dir(library_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() != RECORDING_STAGING {
                if let Some(found) = locate_download_by_id(&path, id) {
                    return Some(found);
                }
            }
        } else if finalized_audio_file(&path)
            && path
                .file_stem()
                .map(|stem| stem.to_string_lossy().contains(&format!("[{id}]")))
                .unwrap_or(false)
        {
            return Some(path.to_string_lossy().to_string());
        }
    }
    None
}

fn finalized_audio_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some(
            "m4a"
                | "mp3"
                | "opus"
                | "ogg"
                | "webm"
                | "flac"
                | "aac"
                | "wav"
                | "mka"
                | "mp4"
                | "m4b"
                | "oga"
        )
    ) && fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

/// Walk `library_dir` once and return a map from yt-dlp track id (extracted
/// from `Title [ID].ext`) to the absolute file path. Audio extensions only —
/// thumbnail siblings (.jpg/.webp) are skipped so they don't shadow the audio.
fn build_library_index(library_dir: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut stack = vec![library_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != RECORDING_STAGING {
                    stack.push(path);
                }
                continue;
            }
            if !finalized_audio_file(&path) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // yt-dlp template "%(title)s [%(id)s]" → grab the last [...] group.
            if let (Some(open), Some(close)) = (stem.rfind('['), stem.rfind(']')) {
                if open < close {
                    let id = &stem[open + 1..close];
                    if !id.is_empty() {
                        out.entry(id.to_string())
                            .or_insert_with(|| path.to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    out
}

pub fn find_thumbnail_for(audio_path: &Path) -> Option<String> {
    let dir = audio_path.parent()?;
    let mut stem = audio_path.file_stem()?.to_string_lossy().to_string();
    // Strip trailing .part or intermediate audio extension if present
    if stem.ends_with(".part") {
        stem = stem[..stem.len() - 5].to_string();
    }
    for ext in [
        ".m4a", ".mp3", ".opus", ".ogg", ".webm", ".flac", ".aac", ".wav",
    ] {
        if stem.to_ascii_lowercase().ends_with(ext) {
            stem = stem[..stem.len() - ext.len()].to_string();
            break;
        }
    }
    for ext in ["webp", "jpg", "jpeg", "png"] {
        let candidate = dir.join(format!("{stem}.{ext}"));
        if candidate.exists() {
            return Some(candidate.to_string_lossy().to_string());
        }
    }
    // Also try matching by [ID] if present in stem
    if let (Some(open), Some(close)) = (stem.rfind('['), stem.rfind(']')) {
        if open < close {
            let id = &stem[open + 1..close];
            if !id.is_empty() {
                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                            if matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "webp" | "jpg" | "jpeg" | "png"
                            ) {
                                if let Some(entry_stem) = path.file_stem().and_then(|s| s.to_str())
                                {
                                    if entry_stem.contains(&format!("[{id}]")) {
                                        return Some(path.to_string_lossy().to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod outcome_tests {
    use super::{output_within, run_outcome, YtDlpRun};
    use std::time::Duration;

    fn run(downloaded: i64, warning: Option<&str>, incomplete: bool) -> YtDlpRun {
        YtDlpRun {
            downloaded,
            warning: warning.map(str::to_string),
            incomplete,
        }
    }

    #[test]
    fn a_partial_failure_is_reported_and_is_not_marked_synced() {
        let (status, message, mark) = run_outcome(&run(3, Some("2 failed"), true));
        assert_eq!(status, "partial");
        assert!(message.contains("Partial sync") && message.contains("3 track"));
        assert!(!mark);
    }

    #[test]
    fn skipped_unavailable_entries_and_clean_runs_are_done_and_synced() {
        for (r, expect) in [
            (run(0, Some("4 unavailable"), false), "No new downloads"),
            (
                run(2, Some("1 unavailable"), false),
                "Downloaded 2 track(s); yt-dlp warning",
            ),
            (run(0, None, false), "already up to date"),
            (run(5, None, false), "Downloaded 5 track(s)"),
        ] {
            let (status, message, mark) = run_outcome(&r);
            assert_eq!(status, "done");
            assert!(message.contains(expect), "{message}");
            assert!(mark);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_stalled_process_is_stopped_at_the_limit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut slow = tokio::process::Command::new("cmd");
            slow.args(["/C", "ping -n 20 127.0.0.1 >nul"]);
            let started = std::time::Instant::now();
            let result = output_within(&mut slow, Duration::from_millis(300), "slow tool").await;
            assert!(result.unwrap_err().contains("timed out"));
            assert!(started.elapsed() < Duration::from_secs(5));

            let mut quick = tokio::process::Command::new("cmd");
            quick.args(["/C", "echo ok"]);
            let output = output_within(&mut quick, Duration::from_secs(10), "quick tool")
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&output.stdout).contains("ok"));
        });
    }
}

#[cfg(test)]
mod queue_tests {
    use super::{
        aggregate_progress, extract_playlist_snapshot, parse_progress_line, parse_source,
        sanitize_detail, source_key, ByteLines,
    };
    use serde_json::json;

    #[test]
    fn equivalent_youtube_urls_share_a_source() {
        let live = parse_source("https://www.youtube.com/live/rFZHOHl-L8A?si=tracking").unwrap();
        let watch = parse_source("https://youtube.com/watch?v=rFZHOHl-L8A").unwrap();
        assert_eq!(source_key(&live), source_key(&watch));
        assert!(parse_source("--output=x").is_err());
        assert!(parse_source("https://example.com/x\nhttps://example.com/y").is_err());
    }

    #[test]
    fn watch_metadata_identifies_an_active_live_source() {
        let value = json!({"id":"rFZHOHl-L8A","title":"Example live","live_status":"is_live"});
        let snapshot =
            extract_playlist_snapshot(&value, "https://www.youtube.com/watch?v=rFZHOHl-L8A");
        assert!(!snapshot.is_playlist);
        assert!(snapshot.entries[0].is_live);
        assert_eq!(snapshot.title.as_deref(), Some("Example live"));
    }

    #[test]
    fn a_track_progress_sample_is_a_fraction_of_the_queue() {
        let (_, percent, title) = parse_progress_line("download:id\t 50.0%\tТрек").unwrap();
        assert_eq!(title, "Трек");
        assert_eq!(aggregate_progress(2, 5, percent / 100.0), 50.0);
        assert!(parse_progress_line("download:id\tNA\tTrack").is_none());
    }

    /// yt-dlp titles carry bytes that are not valid UTF-8; the byte line
    /// reader must keep the line and let the caller decode it lossily.
    #[tokio::test]
    async fn a_line_with_invalid_utf8_bytes_is_read_whole() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            writer.write_all(b"ok line\r\nbad \xff\x00 name\nlast").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let mut lines = ByteLines::new(reader);
        let first = lines.next_line().await.unwrap().unwrap();
        assert_eq!(String::from_utf8_lossy(&first), "ok line");
        let second = lines.next_line().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&second).starts_with("bad "));
        let third = lines.next_line().await.unwrap().unwrap();
        assert_eq!(String::from_utf8_lossy(&third), "last");
        assert!(lines.next_line().await.unwrap().is_none());
    }

    #[test]
    fn details_omit_signed_urls_and_local_browser_paths() {
        assert_eq!(
            sanitize_detail("Failed https://example.test/signed?t=secret"),
            "Failed [URL]"
        );
        assert!(
            !sanitize_detail("Can't read C:\\Users\\Someone\\cookies.sqlite").contains("Someone")
        );
    }
}
