//! Track and playlist cover lookup and bounded disk cache for native shells.
//!
//! Rune's `ImageCache` has no native HTTP client, so remote cover URLs and YouTube
//! thumbnails are fetched and cached on disk here under `%LOCALAPPDATA%\UniDTK\cache\music-covers`.

use std::fs;
#[cfg(windows)]
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::library::db::{is_youtube_id, Database};

#[cfg(windows)]
const MAX_COVER_BYTES: usize = 4 * 1024 * 1024;
#[cfg(windows)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
#[cfg(windows)]
const READ_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(windows)]
const SOCKS_PORT: u16 = 12908;
#[cfg(windows)]
const USER_AGENT: &str = "unidtk-mp3-player/1.0";
const CACHE_EXTS: [&str; 4] = ["jpg", "png", "webp", "gif"];
const SIBLING_EXTS: [&str; 4] = ["webp", "jpg", "jpeg", "png"];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolves a local file path for `track_id` (or explicit remote `url`), downloading and
/// caching remote/YouTube covers into the user cache directory when needed.
pub fn resolve_track_cover(
    db: &Database,
    track_id: &str,
    url: Option<&str>,
) -> Result<Option<String>, String> {
    let cache_dir = unidtk_api::paths::cache_dir().join("music-covers");
    resolve_track_cover_in(db, &cache_dir, track_id, url, false)
}

pub(crate) fn resolve_track_cover_in(
    db: &Database,
    cache_dir: &Path,
    track_id: &str,
    url: Option<&str>,
    allow_local_http: bool,
) -> Result<Option<String>, String> {
    let track_id = track_id.trim();
    let track = if track_id.is_empty() {
        None
    } else {
        db.get_track(track_id)?
    };

    // 1. Prefer an existing local thumbnail or sibling image next to the audio file.
    if let Some(ref track) = track {
        if let Some(ref thumb) = track.thumbnail_path {
            if !is_http_url(thumb) && Path::new(thumb).is_file() {
                return Ok(Some(thumb.clone()));
            }
        }
        if let Some(sibling) = find_local_sibling(Path::new(&track.path)) {
            return Ok(Some(sibling.to_string_lossy().into_owned()));
        }
    }

    // 2. Pick the remote cover source: explicit URL, DB remote URL, or YouTube thumbnail.
    let explicit = url.map(str::trim).filter(|s| !s.is_empty());
    if let Some(candidate) = explicit {
        if !is_http_url(candidate) {
            return Ok(Path::new(candidate).is_file().then(|| candidate.to_string()));
        }
    }
    let remote = explicit
        .map(str::to_string)
        .or_else(|| {
            track
                .as_ref()
                .and_then(|t| t.thumbnail_path.as_deref())
                .filter(|p| is_http_url(p))
                .map(str::to_string)
        })
        .or_else(|| {
            is_youtube_id(track_id)
                .then(|| format!("https://i.ytimg.com/vi/{track_id}/hqdefault.jpg"))
        });

    let Some(remote_url) = remote else {
        return Ok(None);
    };
    if !validate_cover_url(&remote_url, allow_local_http) {
        return Err("invalid cover URL".to_string());
    }

    fetch_and_cache_url(cache_dir, &remote_url)
}

fn is_http_url(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub(crate) fn find_local_sibling(audio_path: &Path) -> Option<PathBuf> {
    let stem = audio_path.file_stem()?;
    let parent = audio_path.parent()?;
    for ext in SIBLING_EXTS {
        let mut candidate = parent.join(stem);
        candidate.set_extension(ext);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn validate_cover_url(url: &str, allow_local: bool) -> bool {
    let url = url.trim();
    if url.is_empty() || url.len() > 2048 || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let rest = if let Some(r) = url.strip_prefix("https://").or_else(|| url.strip_prefix("HTTPS://")) {
        r
    } else if let Some(r) = url.strip_prefix("http://").or_else(|| url.strip_prefix("HTTP://")) {
        r
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ip, _)) = bracketed.split_once(']') else {
            return false;
        };
        ip
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return false;
    }
    if allow_local {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
        return false;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return !is_non_public_ip(ip);
    }
    true
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn detect_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return Some("jpg");
    }
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some("gif");
    }
    None
}

fn url_hash(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn existing_cached(cache_dir: &Path, hash: &str) -> Option<PathBuf> {
    for ext in CACHE_EXTS {
        let candidate = cache_dir.join(format!("{hash}.{ext}"));
        if fs::metadata(&candidate).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            return Some(candidate);
        }
    }
    None
}

fn fetch_and_cache_url(cache_dir: &Path, url: &str) -> Result<Option<String>, String> {
    let hash = url_hash(url);
    if let Some(hit) = existing_cached(cache_dir, &hash) {
        return Ok(Some(hit.to_string_lossy().into_owned()));
    }
    if crate::commands::should_stop_background() {
        return Ok(None);
    }

    let bytes = match fetch_bytes(url, false) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(_) => {
            if crate::commands::should_stop_background() {
                return Ok(None);
            }
            match fetch_bytes(url, true) {
                Ok(Some(bytes)) => bytes,
                Ok(None) | Err(_) => return Ok(None),
            }
        }
    };

    let Some(ext) = detect_image_ext(&bytes) else {
        return Ok(None);
    };

    fs::create_dir_all(cache_dir).map_err(|e| format!("cover cache dir: {e}"))?;
    let final_path = cache_dir.join(format!("{hash}.{ext}"));
    if fs::metadata(&final_path).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        return Ok(Some(final_path.to_string_lossy().into_owned()));
    }

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!("{hash}.{ext}.part.{}.{seq}", std::process::id()));
    fs::write(&tmp_path, &bytes).map_err(|e| format!("write cover cache: {e}"))?;
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        if fs::metadata(&final_path).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            return Ok(Some(final_path.to_string_lossy().into_owned()));
        }
        return Err(format!("commit cover cache: {err}"));
    }
    Ok(Some(final_path.to_string_lossy().into_owned()))
}

#[cfg(windows)]
fn fetch_bytes(url: &str, use_socks: bool) -> Result<Option<Vec<u8>>, String> {
    let mut builder = ureq::AgentBuilder::new()
        .user_agent(USER_AGENT)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .redirects(3);
    if use_socks {
        let proxy = ureq::Proxy::new(format!("socks5://127.0.0.1:{SOCKS_PORT}"))
            .map_err(|e| format!("socks proxy: {e}"))?;
        builder = builder.proxy(proxy);
    }
    let agent = builder.build();
    let response = match agent.get(url).call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(404 | 410 | 403, _)) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let mut buf = Vec::new();
    let mut limited = response.into_reader().take((MAX_COVER_BYTES + 1) as u64);
    limited.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.is_empty() || buf.len() > MAX_COVER_BYTES {
        return Ok(None);
    }
    Ok(Some(buf))
}

/// Android: no HTTP client (ureq→rustls→ring needs a C toolchain); remote cover
/// fetching is unavailable. Local sibling covers still work.
#[cfg(not(windows))]
fn fetch_bytes(_url: &str, _use_socks: bool) -> Result<Option<Vec<u8>>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::db::{memory_module_db, DownloadedTrack};
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn url_validation_rejects_local_and_non_http() {
        assert!(validate_cover_url("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg", false));
        assert!(validate_cover_url("http://cdn.example.com/art.png", false));
        assert!(!validate_cover_url("file:///C:/Windows/win.ini", false));
        assert!(!validate_cover_url("https://127.0.0.1/secret.jpg", false));
        assert!(!validate_cover_url("https://localhost/secret.jpg", false));
        assert!(!validate_cover_url("https://192.168.1.5/cover.jpg", false));
        assert!(!validate_cover_url("https://[::1]/cover.jpg", false));
        assert!(!validate_cover_url("https://user:pass@example.com/cover.jpg", false));
    }

    #[test]
    fn magic_byte_sniffing_detects_supported_images_only() {
        assert_eq!(detect_image_ext(&[0xff, 0xd8, 0xff, 0xe0]), Some("jpg"));
        assert_eq!(detect_image_ext(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(detect_image_ext(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some("webp"));
        assert_eq!(detect_image_ext(b"GIF89a..."), Some("gif"));
        assert_eq!(detect_image_ext(b"<html>404</html>"), None);
    }

    #[test]
    fn local_sibling_cover_beats_remote_fetch() {
        let dir = std::env::temp_dir().join(format!("unidtk-cover-sib-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("song.m4a");
        let thumb = dir.join("song.webp");
        fs::write(&audio, b"audio").unwrap();
        fs::write(&thumb, b"RIFF\x00\x00\x00\x00WEBPVP8 ").unwrap();

        let db = Database::new(memory_module_db());
        db.upsert_track("pl", 1, &DownloadedTrack {
            id: "dQw4w9WgXcQ".into(),
            title: "Song".into(),
            artist: None,
            album: None,
            duration_s: Some(120),
            path: audio.to_string_lossy().into_owned(),
            ext: Some("m4a".into()),
            filesize: None,
            thumbnail_path: None,
        }).unwrap();

        let resolved = resolve_track_cover_in(&db, &dir.join("cache"), "dQw4w9WgXcQ", None, false).unwrap();
        assert_eq!(resolved.as_deref(), Some(thumb.to_string_lossy().as_ref()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn remote_cover_downloads_once_and_reuses_cache() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(AtomicU64::new(0));
        let hits_bg = hits.clone();
        let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00];
        let body = jpeg.clone();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut req = [0u8; 512];
                let _ = stream.read(&mut req);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        let dir = std::env::temp_dir().join(format!("unidtk-cover-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let db = Database::new(memory_module_db());
        let url = format!("http://127.0.0.1:{port}/cover.jpg");

        let first = resolve_track_cover_in(&db, &dir, "track-1", Some(&url), true).unwrap().expect("cached");
        assert!(Path::new(&first).is_file());
        assert_eq!(fs::read(&first).unwrap(), jpeg);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second call hits disk cache without touching the server.
        let second = resolve_track_cover_in(&db, &dir, "track-1", Some(&url), true).unwrap().expect("cached");
        assert_eq!(first, second);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let _ = server.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
