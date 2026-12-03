//! Duration-limited capture of one live source outside the searchable library.

use crate::library::config::ConfigStore;
use serde_json::Value;
use std::{
    fs::File,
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

struct LiveStream {
    url: String,
    headers: String,
    copy_aac: bool,
}

pub(super) async fn record_live(
    config: &ConfigStore,
    source_url: &str,
    staging_dir: &Path,
    duration: Duration,
    mut cancel: watch::Receiver<bool>,
    on_progress: impl FnMut(f64) + Send,
) -> Result<PathBuf, String> {
    let stream = resolve_stream(config, source_url, &mut cancel).await?;
    let output = staging_dir.join("live.m4a");
    let seconds = capture_stream(&stream, &output, duration, &mut cancel, on_progress).await?;
    if seconds <= 0.0 || !has_aac_packet(&output) {
        return Err("The recording produced no playable audio".into());
    }
    Ok(output)
}

async fn resolve_stream(
    config: &ConfigStore,
    source_url: &str,
    cancel: &mut watch::Receiver<bool>,
) -> Result<LiveStream, String> {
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
        .arg(source_url);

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
}
