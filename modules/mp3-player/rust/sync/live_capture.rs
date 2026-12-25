//! Duration-limited capture of one live source outside the searchable library.

use crate::library::config::ConfigStore;
use serde_json::Value;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{Child, Command},
    sync::watch,
    time::{timeout, timeout_at, Instant},
};

const CANCELLED: &str = "Recording cancelled";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_SOURCE_STDOUT: usize = 32 * 1024;
const MAX_STDERR: usize = 8 * 1024;

// ── DVR backfill ─────────────────────────────────────────────────────────────
// A YouTube live broadcast with a DVR manifest keeps past 5-second segments on
// the googlevideo servers far beyond the 30-second window the manifest lists
// (verified live on 2026-12-04: segments 19 hours old were served and decoded;
// requests 20 hours back failed). The recording therefore starts in the past:
// the requested duration is filled from the DVR history first, and only the
// remainder, if any, is captured from the live edge. A one-hour recording of a
// ten-hour-old broadcast finishes in minutes instead of an hour.

/// Every DVR segment holds exactly five seconds of media (`#EXTINF:5.0`).
const DVR_SEGMENT_SECONDS: f64 = 5.0;
/// Below a minute of recoverable history the merge pass is not worth it and
/// the plain live capture covers the duration anyway.
const DVR_MIN_SEGMENTS: u64 = 12;
/// At most one hour of the past is fetched (720 segments, ~3 min of downloads).
const DVR_MAX_SEGMENTS: u64 = 720;
/// Concurrent segment downloads. More parallelism only invites throttling.
const DVR_FETCH_CONCURRENCY: usize = 8;
/// Whole-backfill budget. 720 segments at the observed ~4 seg/s leave margin.
const DVR_OVERALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// One segment download must finish within this limit.
const DVR_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// A remux pass of even a two-hour tail is seconds of I/O; this is generous.
const MERGE_TIMEOUT: Duration = Duration::from_secs(120);
/// googlevideo serves the segments to any browser-looking client.
const FETCH_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36";
/// A minimum plausible segment body; anything smaller is a stub or an error page.
const MIN_SEGMENT_BYTES: u64 = 1000;
/// Final concat/remux product, the only file the caller knows about.
const RECORDING_OUTPUT: &str = "live.m4a";
/// The live-edge part written as MPEG-TS so it concatenates with DVR segments.
const RECORDING_LIVE_TS: &str = "live.ts";
/// Per-segment staging inside the task's staging directory.
const SEGMENTS_DIR: &str = "segments";

struct LiveStream {
    url: String,
    headers: String,
    copy_aac: bool,
}

/// The part of a broadcast to record: `length` of media, ending `ends_ago`
/// before the live edge. `ends_ago == 0` means the interval ends now, so the
/// live capture continues when the DVR history cannot cover the whole length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RecordInterval {
    pub length: Duration,
    pub ends_ago: Duration,
}

pub(super) async fn record_live(
    config: ConfigStore,
    source_url: String,
    staging_dir: PathBuf,
    interval: RecordInterval,
    mut cancel: watch::Receiver<bool>,
    on_progress: impl FnMut(f64) + Send + 'static,
) -> Result<PathBuf, String> {
    let duration = interval.length;
    let output = staging_dir.join(RECORDING_OUTPUT);
    let progress = ProgressPipe::new(on_progress);

    // Phase 1 — the recoverable past (DVR). Best-effort: whatever it returns,
    // the live phase still runs unless cancelled.
    let dvr = if duration.as_secs() >= DVR_MIN_SEGMENTS {
        match backfill_dvr(
            &config,
            &source_url,
            &staging_dir,
            interval,
            &mut cancel,
            &progress,
        )
        .await
        {
            Ok(report) => Some(report),
            Err(error) => {
                unidtk_api::log(format!(
                    "mp3-player: live DVR backfill skipped: {error}"
                ));
                None
            }
        }
    } else {
        None
    };
    if *cancel.borrow() {
        return Err(CANCELLED.into());
    }

    // Phase 2 — the live edge for whatever the DVR could not cover. An interval
    // that ends in the past never touches the live edge: the recording is
    // exactly the requested window, or partial when the DVR does not reach it.
    let live_need = if interval.ends_ago.is_zero() {
        duration.saturating_sub(Duration::from_secs_f64(dvr.as_ref().map_or(0.0, |r| r.seconds)))
    } else {
        Duration::ZERO
    };
    let stream = resolve_stream(&config, &source_url, &mut cancel).await?;
    let live_ts = staging_dir.join(RECORDING_LIVE_TS);
    let live_seconds = if live_need.as_secs() >= 1 {
        capture_stream(&stream, &live_ts, live_need, &mut cancel, progress.reader()).await?
    } else {
        0.0
    };

    // Phase 3 — merge DVR segments and the live tail into one M4A.
    let total =
        merge_recording(&staging_dir, &output, dvr.as_ref().map_or(0, |r| r.segments), live_seconds)
            .await?;
    if total <= 0.0 || !has_aac_packet(&output) {
        return Err("The recording produced no playable audio".into());
    }
    Ok(output)
}

/// Shared progress sink: one writer at a time (the DVR fetch pool or the ffmpeg
/// reader), reporting absolute recorded seconds to the sync task.
#[derive(Clone)]
struct ProgressPipe {
    state: std::sync::Arc<std::sync::Mutex<ProgressState>>,
}

struct ProgressState {
    seconds: f64,
    sink: Box<dyn FnMut(f64) + Send + 'static>,
}

impl ProgressPipe {
    fn new(sink: impl FnMut(f64) + Send + 'static) -> Self {
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(ProgressState {
                seconds: 0.0,
                sink: Box::new(sink),
            })),
        }
    }

    /// Monotonic absolute position; concurrent reporters cannot go backwards.
    fn report(&self, seconds: f64) {
        if let Ok(mut state) = self.state.lock() {
            if seconds > state.seconds {
                state.seconds = seconds;
                let position = state.seconds;
                (state.sink)(position);
            }
        }
    }

    /// A read-only adapter for the capture phase.
    fn reader(&self) -> impl FnMut(f64) + Send + '_ {
        move |seconds| self.report(seconds)
    }
}

/// What the DVR phase recovered.
struct DvrReport {
    /// Staged segment files (each holds [`DVR_SEGMENT_SECONDS`] of media).
    segments: u64,
    /// Media seconds the staged segments hold.
    seconds: f64,
}

// ── DVR backfill implementation ──────────────────────────────────────────────

/// A parsed DVR playlist: the sequence number of the oldest listed segment and
/// one full segment URL as a template for `/sq/<number>` substitution.
struct DvrManifest {
    oldest_listed: u64,
    segment_template: String,
}

/// Parse the DVR playlist text. Pure, so tests can feed it fixture playlists.
fn parse_dvr_playlist(text: &str) -> Result<DvrManifest, String> {
    if !text.contains("#EXTM3U") {
        return Err("The live stream has no DVR playlist (audio-only itag?)".to_string());
    }
    let oldest_listed = text
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .ok_or_else(|| "The DVR playlist has no media sequence".to_string())?;
    let segment = text
        .lines()
        .find(|line| line.starts_with("http"))
        .ok_or_else(|| "The DVR playlist lists no segments".to_string())?;
    let base = segment
        .split("/sq/")
        .next()
        .ok_or_else(|| "The DVR segment URL has no sequence number".to_string())?
        .to_string();
    let tail = segment
        .split("/goap/")
        .nth(1)
        .map(|tail| format!("/goap/{tail}"))
        .unwrap_or_default();
    Ok(DvrManifest {
        oldest_listed,
        segment_template: format!("{base}/sq/{{sq}}{tail}"),
    })
}

/// Build the segment URL for one sequence number from the template.
fn segment_url(template: &str, sequence: u64) -> String {
    template.replace("{sq}", &sequence.to_string())
}

/// How many past segments the requested duration wants.
fn dvr_segment_plan(requested: Duration) -> u64 {
    let segments = (requested.as_secs_f64() / DVR_SEGMENT_SECONDS).ceil() as u64;
    segments.min(DVR_MAX_SEGMENTS)
}

/// The sequence number of the newest segment the interval needs. Zero offset
/// means the window ends just before the live edge; a larger offset moves the
/// whole window further into the past.
fn dvr_window_end(oldest_listed: u64, ends_ago: Duration, plan: u64) -> u64 {
    let offset = (ends_ago.as_secs_f64() / DVR_SEGMENT_SECONDS).ceil() as u64;
    // Two fresh segments are left alone (the newest listed one is often still
    // incomplete), so the live-edge case is `oldest_listed - 1`.
    oldest_listed
        .saturating_sub(1)
        .saturating_sub(offset)
        .max(plan.saturating_sub(1))
}

/// GET a small text resource (the DVR playlist). The playlist host accepts a
/// plain browser UA; no cookies are replayed to it.
async fn fetch_text(url: &str) -> Option<String> {
    let url = url.to_string();
    unidtk_api::async_runtime::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(15))
            .build();
        let response = agent
            .get(&url)
            .set("User-Agent", FETCH_USER_AGENT)
            .call()
            .ok()?;
        let mut text = String::new();
        let mut reader = std::io::Read::take(response.into_reader(), 1024 * 1024);
        std::io::Read::read_to_string(&mut reader, &mut text).ok()?;
        Some(text)
    })
    .await
    .ok()
    .flatten()
}

/// Resolve the stream as the live capture does, then fetch the DVR playlist and
/// parse it.
async fn resolve_dvr_manifest(
    config: &ConfigStore,
    source_url: &str,
    cancel: &mut watch::Receiver<bool>,
) -> Result<DvrManifest, String> {
    let stream = resolve_stream(config, source_url, cancel).await?;
    let playlist = fetch_text(&stream.url)
        .await
        .ok_or_else(|| "The live stream did not return a DVR playlist".to_string())?;
    parse_dvr_playlist(&playlist)
}

/// Fill the beginning of the recording from the DVR history. Downloads the
/// segments covering `interval` (capped) into `segments_dir`, skipping ones a
/// previous attempt already staged.
async fn backfill_dvr(
    config: &ConfigStore,
    source_url: &str,
    staging_dir: &Path,
    interval: RecordInterval,
    cancel: &mut watch::Receiver<bool>,
    progress: &ProgressPipe,
) -> Result<DvrReport, String> {
    if *cancel.borrow() {
        return Err(CANCELLED.into());
    }
    let manifest = resolve_dvr_manifest(config, source_url, cancel).await?;
    let plan = dvr_segment_plan(interval.length);
    if plan < DVR_MIN_SEGMENTS {
        return Err(format!(
            "The requested {} s is below the {} s worth fetching from the DVR history",
            interval.length.as_secs(),
            (DVR_MIN_SEGMENTS as f64 * DVR_SEGMENT_SECONDS) as u64
        ));
    }
    // Leave the freshest listed segment alone: it is often still incomplete on
    // the server side. History continues below `oldest_listed`; deeper past is
    // addressed by subtracting sequence numbers.
    let last = dvr_window_end(manifest.oldest_listed, interval.ends_ago, plan);
    let first = last.saturating_sub(plan.saturating_sub(1));
    if last < first {
        return Err("The DVR history is shorter than the requested length".to_string());
    }
    let segments_dir = staging_dir.join(SEGMENTS_DIR);
    fs::create_dir_all(&segments_dir)
        .map_err(|error| format!("Failed to prepare the segment folder: {error}"))?;

    let total = last - first + 1;
    let started = Instant::now();
    let staged = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let failures = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(DVR_FETCH_CONCURRENCY));
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(*cancel.borrow()));
    let watcher_flag = cancel_flag.clone();
    let mut cancel_rx = cancel.clone();
    let watcher = unidtk_api::async_runtime::spawn(async move {
        while !watcher_flag.load(std::sync::atomic::Ordering::Relaxed) {
            if tokio::select! {
                changed = cancel_rx.changed() => changed.is_err() || *cancel_rx.borrow(),
                _ = tokio::time::sleep(Duration::from_millis(250)) => false,
            } {
                watcher_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    });

    let mut set = tokio::task::JoinSet::new();
    for sequence in first..=last {
        let url = segment_url(&manifest.segment_template, sequence);
        let dir = segments_dir.clone();
        let staged = staged.clone();
        let failures = failures.clone();
        let cancel_flag = cancel_flag.clone();
        let progress = progress.clone();
        let permits = permits.clone();
        set.spawn(async move {
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            // One of `DVR_FETCH_CONCURRENCY` workers: the semaphore bounds the
            // fetch pool, the timeout bounds one download.
            let Ok(_guard) = permits.acquire().await else {
                return;
            };
            if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let target = dir.join(format!("{sequence:012}.ts"));
            let outcome = timeout(DVR_FETCH_TIMEOUT, fetch_segment(&url, &target)).await;
            let result = match outcome {
                Ok(result) => result,
                Err(_) => Err("segment fetch timed out".to_string()),
            };
            match result {
                Ok(_) => {
                    let done = staged.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    progress.report(done as f64 * DVR_SEGMENT_SECONDS);
                }
                Err(_) => {
                    failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
    }
    let join_all = async {
        while set.join_next().await.is_some() {}
    };
    if timeout(DVR_OVERALL_TIMEOUT, join_all).await.is_err() {
        cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        return Err("The DVR backfill timed out".to_string());
    }
    watcher.abort();
    if *cancel.borrow() {
        return Err(CANCELLED.into());
    }

    let ok = count_segments(&segments_dir);
    if ok < DVR_MIN_SEGMENTS {
        return Err(format!("Only {ok} of {total} DVR segments were downloaded"));
    }
    let failed = failures.load(std::sync::atomic::Ordering::Relaxed);
    if failed > 0 {
        unidtk_api::log(format!(
            "mp3-player: live DVR backfill: {failed} of {total} segments failed and were skipped"
        ));
    }
    unidtk_api::log(format!(
        "mp3-player: live DVR backfill: {ok} segments ({} s) in {} s",
        (ok as f64 * DVR_SEGMENT_SECONDS) as u64,
        started.elapsed().as_secs()
    ));
    Ok(DvrReport {
        segments: ok,
        seconds: ok as f64 * DVR_SEGMENT_SECONDS,
    })
}

/// Download one segment to `target` atomically (temp name, then rename).
async fn fetch_segment(url: &str, target: &Path) -> Result<u64, String> {
    let url = url.to_string();
    let target = target.to_path_buf();
    let tmp = target.with_extension("part");
    let tmp_path = tmp.clone();
    let written = unidtk_api::async_runtime::spawn_blocking(move || {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(20))
            .build();
        let response = agent
            .get(&url)
            .set("User-Agent", FETCH_USER_AGENT)
            .call()
            .map_err(|error| format!("fetch: {error}"))?;
        let mut file = fs::File::create(&tmp_path).map_err(|error| format!("create: {error}"))?;
        let mut reader = std::io::Read::take(response.into_reader(), 16 * 1024 * 1024);
        std::io::copy(&mut reader, &mut file).map_err(|error| format!("read: {error}"))?;
        file.flush().ok();
        file.metadata()
            .map(|meta| meta.len())
            .map_err(|error| format!("stat: {error}"))
    })
    .await
    .map_err(|error| format!("join: {error}"))??;
    if written < MIN_SEGMENT_BYTES {
        let _ = fs::remove_file(&tmp);
        return Err(format!("stub segment: {written} B"));
    }
    fs::rename(&tmp, &target).map_err(|error| format!("rename: {error}"))?;
    Ok(written)
}

/// Count staged, plausible segment files.
fn count_segments(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry.path().extension().is_some_and(|ext| ext == "ts")
                        && entry
                            .metadata()
                            .map_or(false, |meta| meta.len() >= MIN_SEGMENT_BYTES)
                })
                .count() as u64
        })
        .unwrap_or(0)
}

/// Concatenate the staged DVR segments and the live tail into one M4A. Both
/// parts are already AAC, so one remux pass copies the packets.
async fn merge_recording(
    staging_dir: &Path,
    output: &Path,
    dvr_segments: u64,
    live_seconds: f64,
) -> Result<f64, String> {
    let mut list = String::new();
    if dvr_segments > 0 {
        let segments_dir = staging_dir.join(SEGMENTS_DIR);
        let mut paths: Vec<String> = fs::read_dir(&segments_dir)
            .map_err(|error| format!("Failed to read the segment folder: {error}"))?
            .flatten()
            .filter(|entry| {
                entry.path().extension().is_some_and(|ext| ext == "ts")
                    && entry
                        .metadata()
                        .map_or(false, |meta| meta.len() >= MIN_SEGMENT_BYTES)
            })
            .map(|entry| entry.path().to_string_lossy().into_owned())
            .collect();
        paths.sort();
        for path in &paths {
            list.push_str(&format!("file '{}'\n", path.replace('\'', "'\\''")));
        }
    }
    let live_ts = staging_dir.join(RECORDING_LIVE_TS);
    if live_seconds > 0.0 {
        if !live_ts.exists() {
            return Err("The live-edge capture was not saved".to_string());
        }
        list.push_str(&format!(
            "file '{}'\n",
            live_ts.to_string_lossy().replace('\'', "'\\''")
        ));
    }
    if list.is_empty() {
        return Err("Nothing was recorded".to_string());
    }
    let list_path = staging_dir.join("concat.txt");
    fs::write(&list_path, list)
        .map_err(|error| format!("Failed to write the concat list: {error}"))?;

    let mut command = Command::new("ffmpeg.exe");
    command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path)
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-c:a", "copy", "-f", "ipod", "-y"])
        .arg(output);

    let cancel_guard = never_cancelled();
    let (mut child, _job) = start_child(&mut command, "FFmpeg-merge", &cancel_guard.1)?;
    // The sender must outlive the child: a dropped sender means "channel
    // closed", which start_child reports as a cancellation.
    let _cancel_sender = cancel_guard.0;
    let result = timeout(MERGE_TIMEOUT, child.wait()).await;
    let _ = child.kill().await;
    match result {
        Ok(Ok(status)) if status.success() => {
            let _ = fs::remove_file(&list_path);
            let _ = fs::remove_dir_all(staging_dir.join(SEGMENTS_DIR));
            let _ = fs::remove_file(&live_ts);
            Ok(dvr_segments as f64 * DVR_SEGMENT_SECONDS + live_seconds)
        }
        Ok(Ok(status)) => Err(format!("The merge pass exited with {status}")),
        Ok(Err(error)) => Err(format!("The merge pass failed: {error}")),
        Err(_) => Err("The merge pass timed out".to_string()),
    }
}

/// A cancel channel that never fires: the merge pass finishes in seconds.
/// The sender is returned with the receiver — dropping it alone would close
/// the channel, which [`start_child`] reads as a cancellation.
fn never_cancelled() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

async fn resolve_stream(
    config: &ConfigStore,
    source_url: &str,
    cancel: &mut watch::Receiver<bool>,
) -> Result<LiveStream, String> {
    let validated = crate::sync::sync::parse_source(source_url)?;
    let mut command = Command::new(config.resolve_yt_dlp());
    command
        .args([
            "--ignore-config",
            "--simulate",
            "--no-mark-watched",
            "--no-live-from-start",
            "--no-playlist",
            "--socket-timeout",
            "12",
            "--extractor-retries",
            "1",
            "--cookies-from-browser",
        ])
        .arg(config.get().cookies_browser)
        .args([
            "-f",
            "bestaudio[ext=m4a]/bestaudio/worst[acodec!=none]",
            "--print",
            "%(url)j",
            "--print",
            "%(http_headers)j",
            "--print",
            "%(acodec)j",
            "--",
        ])
        .arg(validated.as_str());

    let (mut child, _job) = start_child(&mut command, "yt-dlp", cancel)?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let result = tokio::select! {
        biased;
        _ = cancel.wait_for(|cancelled| *cancelled) => Err(CANCELLED.to_string()),
        output = timeout(LOOKUP_TIMEOUT, async {
            tokio::try_join!(child.wait(), read_tail(stdout, MAX_SOURCE_STDOUT), read_tail(stderr, MAX_STDERR))
        }) => match output {
            Ok(Ok((status, stdout, stderr))) if status.success() => decode_source(&stdout, &stderr),
            Ok(Ok((_, _, stderr))) => Err(source_error(&stderr)),
            Ok(Err(_)) => Err("Could not read the stream information from yt-dlp".into()),
            Err(_) => Err("Timed out while opening the live stream".into()),
        },
    };
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

fn decode_source(stdout: &[u8], stderr: &[u8]) -> Result<LiveStream, String> {
    let stdout = String::from_utf8_lossy(stdout);
    let mut lines = stdout.lines();
    let url = lines
        .next()
        .and_then(|line| serde_json::from_str::<String>(line).ok())
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .ok_or_else(|| source_error(stderr))?;
    let headers = lines
        .next()
        .and_then(|line| serde_json::from_str::<Value>(line).ok())
        .unwrap_or_default();
    let codec = lines
        .next()
        .and_then(|line| serde_json::from_str::<String>(line).ok())
        .unwrap_or_default();
    let mut safe_headers = String::new();
    for name in [
        "User-Agent",
        "Accept",
        "Accept-Language",
        "Referer",
        "Origin",
    ] {
        if let Some(value) = headers[name].as_str().filter(|v| !v.contains(['\r', '\n'])) {
            safe_headers.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    Ok(LiveStream {
        url,
        headers: safe_headers,
        copy_aac: codec.starts_with("mp4a") || codec == "aac",
    })
}

fn source_error(stderr: &[u8]) -> String {
    let detail = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if detail.contains("sign in")
        || detail.contains("error extracting cookies")
        || detail.contains("could not find") && detail.contains("cookie")
        || detail.contains("could not copy") && detail.contains("cookie")
        || detail.contains("failed to decrypt") && detail.contains("cookie")
    {
        "YouTube sign-in or browser cookies are required to open this stream".into()
    } else if detail.contains("not available") || detail.contains("private") {
        "No available audio format for this live stream".into()
    } else if detail.contains("timed out") || detail.contains("timeout") {
        "Timed out while opening the live stream".into()
    } else {
        "yt-dlp could not open the live stream".into()
    }
}

async fn capture_stream(
    stream: &LiveStream,
    output: &Path,
    duration: Duration,
    cancel: &mut watch::Receiver<bool>,
    on_progress: impl FnMut(f64) + Send,
) -> Result<f64, String> {
    let mut command = Command::new("ffmpeg.exe");
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
        "-stats_period",
        "0.5",
        "-nostats",
        "-rw_timeout",
        "10000000",
        "-protocol_whitelist",
        "http,https,tcp,tls,httpproxy,crypto",
    ]);
    if !stream.headers.is_empty() {
        command.arg("-headers").arg(&stream.headers);
    }
    command
        .arg("-i")
        .arg(&stream.url)
        .arg("-t")
        .arg(duration.as_secs().to_string())
        .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-c:a"]);
    if stream.copy_aac {
        command.arg("copy");
    } else {
        command.args(["aac", "-b:a", "160k"]);
    }
    command.args(["-f", "ipod", "-n"]).arg(output);

    let (mut child, _job) = start_child(&mut command, "FFmpeg", cancel)?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let result = tokio::select! {
        biased;
        _ = cancel.wait_for(|cancelled| *cancelled) => Err(CANCELLED.into()),
        capture = timeout(duration.saturating_add(PROGRESS_TIMEOUT), async {
            tokio::try_join!(
                async { child.wait().await.map_err(|_| "Could not wait for FFmpeg".to_string()) },
                read_progress(stdout, on_progress),
                async { read_tail(stderr, MAX_STDERR).await.map_err(|_| "Could not read FFmpeg diagnostics".to_string()) },
            )
        }) => match capture {
            Ok(Ok((status, seconds, _))) if status.success() => Ok(seconds),
            Ok(Ok((_, _, stderr))) => Err(capture_error(&stderr)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("Timed out while recording the live stream".into()),
        },
    };
    if result.is_err() {
        let _ = child.kill().await;
    }
    result
}

fn capture_error(stderr: &[u8]) -> String {
    let detail = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if detail.contains("no space left") || detail.contains("disk full") {
        "The recording disk is full".into()
    } else if detail.contains("permission denied") {
        "Could not write the live recording to disk".into()
    } else if detail.contains("timed out") || detail.contains("timeout") {
        "Timed out while recording the live stream".into()
    } else if detail.contains("http error") || detail.contains("connection") {
        "The live stream connection was interrupted".into()
    } else {
        "FFmpeg could not finish the live recording".into()
    }
}

async fn read_progress(
    stdout: impl AsyncRead + Unpin,
    mut on_progress: impl FnMut(f64),
) -> Result<f64, String> {
    let mut position = 0.0;
    let mut deadline = Instant::now() + PROGRESS_TIMEOUT;
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = timeout_at(deadline, lines.next_line())
        .await
        .map_err(|_| "Timed out waiting for audio from the live stream".to_string())?
        .map_err(|_| "Could not read FFmpeg recording progress".to_string())?
    {
        if let Some(seconds) = media_position(&line).filter(|seconds| *seconds > position) {
            position = seconds;
            deadline = Instant::now() + PROGRESS_TIMEOUT;
            on_progress(position);
        }
    }
    Ok(position)
}

fn media_position(line: &str) -> Option<f64> {
    let micros = line.strip_prefix("out_time_us=")?.parse::<u64>().ok()?;
    Some(Duration::from_micros(micros).as_secs_f64())
}

async fn read_tail(mut input: impl AsyncRead + Unpin, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 2048];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            return Ok(bytes);
        }
        let incoming = &buffer[read.saturating_sub(limit)..read];
        let excess = (bytes.len() + incoming.len()).saturating_sub(limit);
        bytes.drain(..excess);
        bytes.extend_from_slice(incoming);
    }
}

fn has_aac_packet(path: &Path) -> bool {
    use symphonia::core::{
        codecs::CODEC_TYPE_AAC, formats::FormatOptions, io::MediaSourceStream,
        meta::MetadataOptions, probe::Hint,
    };
    let Ok(file) = File::open(path) else {
        return false;
    };
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let Ok(probed) = symphonia::default::get_probe().format(
        &hint,
        source,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        return false;
    };
    let mut format = probed.format;
    let [track] = format.tracks() else {
        return false;
    };
    let track_id = track.id;
    track.codec_params.codec == CODEC_TYPE_AAC
        && format
            .next_packet()
            .is_ok_and(|packet| packet.track_id() == track_id && !packet.data.is_empty())
}

fn start_child(
    command: &mut Command,
    program: &str,
    cancel: &watch::Receiver<bool>,
) -> Result<(Child, ProcessJob), String> {
    if *cancel.borrow() || cancel.has_changed().is_err() {
        return Err(CANCELLED.into());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        command.creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0);
    }
    let child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{program} was not found")
        } else {
            format!("Could not start {program}")
        }
    })?;
    #[cfg(windows)]
    let job = contain_and_resume(&child)
        .ok_or_else(|| format!("Could not isolate the {program} recording process"))?;
    #[cfg(not(windows))]
    let job = ();
    Ok((child, job))
}

#[cfg(windows)]
type ProcessJob = std::os::windows::io::OwnedHandle;
#[cfg(not(windows))]
type ProcessJob = ();

/// Attach the suspended process to a private job before it can start descendants.
#[cfg(windows)]
fn contain_and_resume(child: &Child) -> Option<ProcessJob> {
    use std::os::windows::io::FromRawHandle;
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::HANDLE,
            System::{
                Diagnostics::ToolHelp::{
                    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD,
                    THREADENTRY32,
                },
                JobObjects::{
                    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                },
                Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
            },
        },
    };
    let process = HANDLE(child.raw_handle()?);
    let pid = child.id()?;
    // The private job and temporary handles are ours. Each is closed on every return path.
    unsafe {
        let raw_job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
        let job = ProcessJob::from_raw_handle(raw_job.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            raw_job,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
        .ok()?;
        AssignProcessToJobObject(raw_job, process).ok()?;

        let raw_snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).ok()?;
        let _snapshot = ProcessJob::from_raw_handle(raw_snapshot.0);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        Thread32First(raw_snapshot, &mut entry).ok()?;
        while entry.th32OwnerProcessID != pid {
            Thread32Next(raw_snapshot, &mut entry).ok()?;
        }
        let raw_thread = OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID).ok()?;
        let _thread = ProcessJob::from_raw_handle(raw_thread.0);
        (ResumeThread(raw_thread) == 1).then_some(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn contained_process_can_resume_and_exit() {
        let (_sender, cancel) = watch::channel(false);
        let mut command = Command::new("cmd.exe");
        command.args(["/d", "/c", "exit", "0"]);
        let (mut child, _job) = start_child(&mut command, "cmd.exe", &cancel).unwrap();
        let exit = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(exit.success());
    }

    #[test]
    fn only_ffmpeg_media_time_advances_progress() {
        assert_eq!(media_position("out_time_us=1250000"), Some(1.25));
        assert_eq!(media_position("out_time_us=N/A"), None);
        assert_eq!(media_position("out_time_us=-10000"), None);
        assert_eq!(media_position("speed=1x"), None);
    }

    #[test]
    fn stream_headers_and_error_details_exclude_secrets() {
        let stream = decode_source(
            br#""https://example.com/index.m3u8"
{"User-Agent":"example","Cookie":"secret","Referer":"https://example.com/\r\nCookie: injected"}
"mp4a.40.5""#,
            b"",
        )
        .unwrap();
        assert_eq!(stream.headers, "User-Agent: example\r\n");
        assert!(stream.copy_aac);
        assert_eq!(
            capture_error(b"HTTP error on https://example.com/secret"),
            "The live stream connection was interrupted"
        );
    }

    const DVR_PLAYLIST: &str = "#EXTM3U\n\
#EXT-X-TARGETDURATION:6\n\
#EXT-X-MEDIA-SEQUENCE:1856201\n\
#EXTINF:5.0,\n\
https://rr8---sn.example.googlevideo.com/videoplayback/id/ABC.1/itag/91/sq/1856201/goap/lmt%3D752/dur/5.000/file/seg.ts\n\
#EXTINF:5.0,\n\
https://rr8---sn.example.googlevideo.com/videoplayback/id/ABC.1/itag/91/sq/1856202/goap/lmt%3D752/dur/5.000/file/seg.ts\n\
#EXT-X-ENDLIST\n";

    #[test]
    fn dvr_playlist_parses_sequence_and_template() {
        let manifest = parse_dvr_playlist(DVR_PLAYLIST).unwrap();
        assert_eq!(manifest.oldest_listed, 1856201);
        let url = segment_url(&manifest.segment_template, 1855000);
        assert!(url.starts_with("https://rr8---sn.example.googlevideo.com/videoplayback/id/ABC.1/itag/91/sq/1855000/"));
        assert!(url.ends_with("/goap/lmt%3D752/dur/5.000/file/seg.ts"));
        assert!(!url.contains("{sq}"));
    }

    #[test]
    fn a_non_dvr_answer_is_rejected() {
        assert!(parse_dvr_playlist("<html>error</html>").is_err());
        assert!(parse_dvr_playlist("#EXTM3U\n#EXTINF:5.0,\nhttp://x/seg.ts\n").is_err());
        assert!(parse_dvr_playlist("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n").is_err());
    }

    #[test]
    fn segment_plan_caps_at_one_hour() {
        assert_eq!(dvr_segment_plan(Duration::from_secs(30 * 60)), 360);
        assert_eq!(dvr_segment_plan(Duration::from_secs(24 * 60 * 60)), DVR_MAX_SEGMENTS);
        // 11 s needs 3 segments (ceil); the DVR_MIN_SEGMENTS gate is checked
        // separately in `backfill_dvr`.
        assert_eq!(dvr_segment_plan(Duration::from_secs(11)), 3);
        assert_eq!(dvr_segment_plan(Duration::from_secs(1)), 1);
    }

    #[test]
    fn an_interval_ending_in_the_past_moves_the_window_back() {
        // Live edge: two fresh segments stay untouched.
        assert_eq!(dvr_window_end(10_000, Duration::ZERO, 12), 9_999);
        // One hour ago: 720 segments earlier.
        assert_eq!(
            dvr_window_end(10_000, Duration::from_secs(3600), 12),
            10_000 - 1 - 720
        );
        // A deep history is clamped so the plan still fits above zero.
        assert_eq!(dvr_window_end(100, Duration::from_secs(3600), 12), 11);
        // The offset is rounded up to whole segments.
        assert_eq!(dvr_window_end(10_000, Duration::from_secs(5), 12), 9_998);
    }

    #[test]
    fn progress_pipe_never_goes_backwards() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<f64>::new()));
        let sink_seen = seen.clone();
        let pipe = ProgressPipe::new(move |value| sink_seen.lock().unwrap().push(value));
        pipe.report(10.0);
        pipe.report(5.0);
        pipe.report(12.0);
        pipe.report(12.0);
        assert_eq!(*seen.lock().unwrap(), vec![10.0, 12.0]);
    }

    #[tokio::test]
    async fn merge_skips_missing_parts_and_fails_on_an_empty_list() {
        let dir = std::env::temp_dir().join(format!(
            "unidtk-merge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("out.m4a");
        let error = merge_recording(&dir, &output, 0, 0.0).await.unwrap_err();
        assert!(error.contains("Nothing was recorded"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }
}
