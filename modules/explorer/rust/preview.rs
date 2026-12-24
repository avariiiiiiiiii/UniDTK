use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FilePreview {
    pub path: String,
    pub name: String,
    pub extension: String,
    pub mime_type: String,
    pub category: FileCategory,
    pub size: Option<u64>,
    pub is_text: bool,
    pub is_image: bool,
    pub is_code: bool,
    pub is_media: bool,
    pub is_archive: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub enum FileCategory {
    Image,
    Video,
    Audio,
    Text,
    Code,
    Archive,
    Document,
    Font,
    Executable,
    Unknown,
}

pub fn get_preview_info(path: &Path) -> FilePreview {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    let category = categorize_file(&extension);
    let mime_type = get_mime_type(&extension);
    let size = std::fs::metadata(path).ok().map(|m| m.len());

    FilePreview {
        path: path.to_string_lossy().to_string(),
        name,
        extension,
        mime_type,
        category: category.clone(),
        size,
        is_text: category == FileCategory::Text || category == FileCategory::Code,
        is_image: category == FileCategory::Image,
        is_code: category == FileCategory::Code,
        is_media: category == FileCategory::Video || category == FileCategory::Audio,
        is_archive: category == FileCategory::Archive,
    }
}

pub fn get_text_preview(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; max_bytes.min(1024 * 1024)];
    let bytes_read = std::io::Read::read(&mut file, &mut buffer).ok()?;
    buffer.truncate(bytes_read);

    Some(String::from_utf8_lossy(&buffer).to_string())
}

pub fn get_file_icon(extension: &str) -> &'static str {
    match extension {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "svg" | "webp" | "ico" => "image",
        "mp4" | "avi" | "mkv" | "mov" | "wmv" | "flv" | "webm" => "video",
        "mp3" | "wav" | "flac" | "ogg" | "aac" | "wma" | "m4a" => "audio",
        "txt" | "md" | "log" | "csv" | "json" | "xml" | "yaml" | "yml" => "text",
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "java" | "c" | "cpp" | "h" | "go" | "rb" => "code",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" => "archive",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" => "document",
        "ttf" | "otf" | "woff" | "woff2" | "eot" => "font",
        "exe" | "msi" | "dll" | "app" | "deb" | "rpm" => "executable",
        _ => "file",
    }
}

fn categorize_file(extension: &str) -> FileCategory {
    match extension {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "svg" | "webp" | "ico" | "tiff" | "raw" => {
            FileCategory::Image
        }
        "mp4" | "avi" | "mkv" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "3gp" => {
            FileCategory::Video
        }
        "mp3" | "wav" | "flac" | "ogg" | "aac" | "wma" | "m4a" | "opus" | "aiff" => {
            FileCategory::Audio
        }
        "txt" | "md" | "log" | "csv" | "json" | "xml" | "yaml" | "yml" | "toml" | "ini"
        | "cfg" | "conf" | "env" | "rst" | "tex" | "rtf" | "odt" => FileCategory::Text,
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "java" | "c" | "cpp" | "h" | "hpp"
        | "go" | "rb" | "php" | "swift" | "kt" | "scala" | "clj" | "ex" | "exs"
        | "hs" | "ml" | "r" | "lua" | "pl" | "sh" | "bash" | "zsh" | "fish"
        | "ps1" | "bat" | "cmd" | "vbs" | "sql" | "graphql" | "proto" => FileCategory::Code,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "lz4" => {
            FileCategory::Archive
        }
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "epub" => {
            FileCategory::Document
        }
        "ttf" | "otf" | "woff" | "woff2" | "eot" => FileCategory::Font,
        "exe" | "msi" | "dll" | "app" | "deb" | "rpm" | "apk" | "appimage" => {
            FileCategory::Executable
        }
        _ => FileCategory::Unknown,
    }
}

fn get_mime_type(extension: &str) -> String {
    match extension {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "txt" | "md" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "application/javascript",
        "py" => "text/x-python",
        "rs" => "text/x-rust",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Maximum source image file size decoded for a thumbnail (50 MiB).
const MAX_THUMB_SOURCE_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum concurrent image decodes across parallel UI thumbnail requests.
const MAX_CONCURRENT_DECODES: usize = 4;
/// Soft upper bound on cached thumbnail files in `%LOCALAPPDATA%\UniDTK\cache\explorer-thumbs`.
const MAX_CACHED_THUMBS: usize = 512;

fn decode_gate() -> &'static (std::sync::Mutex<usize>, std::sync::Condvar) {
    static GATE: std::sync::OnceLock<(std::sync::Mutex<usize>, std::sync::Condvar)> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| (std::sync::Mutex::new(0), std::sync::Condvar::new()))
}

struct DecodePermit;

impl DecodePermit {
    fn acquire() -> Self {
        let (lock, cv) = decode_gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_CONCURRENT_DECODES {
            active = cv.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        DecodePermit
    }
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        let (lock, cv) = decode_gate();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cv.notify_one();
    }
}

/// Generates (or reuses from disk cache) a downscaled PNG thumbnail for `path`, fitting inside
/// `max_px x max_px` (clamped to `32..=512`). Keeps full-resolution images out of the UI host
/// (`#137`, `r[install.data-in-localappdata]`).
pub fn get_image_thumbnail(path: &str, max_px: u32) -> Result<String, String> {
    let cache_dir = unidtk_api::paths::cache_dir().join("explorer-thumbs");
    get_image_thumbnail_in(Path::new(path), max_px, &cache_dir)
}

fn get_image_thumbnail_in(
    src: &Path,
    max_px: u32,
    cache_dir: &Path,
) -> Result<String, String> {
    let side = max_px.clamp(32, 512);
    let meta = std::fs::metadata(src).map_err(|e| format!("thumbnail metadata: {e}"))?;
    if !meta.is_file() {
        return Err("thumbnail target is not a file".into());
    }
    let len = meta.len();
    if len == 0 || len > MAX_THUMB_SOURCE_BYTES {
        return Err(format!("image size {len} bytes outside thumbnail limit"));
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());

    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(src.to_string_lossy().as_bytes());
    hasher.update(b"|");
    hasher.update(len.to_le_bytes());
    hasher.update(mtime.to_le_bytes());
    hasher.update(side.to_le_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();

    let dest = cache_dir.join(format!("{hex}.png"));
    if dest.is_file() {
        return Ok(dest.to_string_lossy().into_owned());
    }

    std::fs::create_dir_all(cache_dir).map_err(|e| format!("thumbnail cache dir: {e}"))?;

    let _permit = DecodePermit::acquire();
    // Re-check after waiting on the gate in case another worker just wrote it.
    if dest.is_file() {
        return Ok(dest.to_string_lossy().into_owned());
    }

    let img = image::ImageReader::open(src)
        .map_err(|e| format!("thumbnail open: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("thumbnail format: {e}"))?
        .decode()
        .map_err(|e| format!("thumbnail decode: {e}"))?;
    let thumb = if img.width() > side || img.height() > side {
        img.resize(side, side, image::imageops::FilterType::Triangle)
    } else {
        img
    };

    let tmp = cache_dir.join(format!(
        "{hex}.{}.{:?}.tmp",
        std::process::id(),
        std::thread::current().id()
    ));
    thumb
        .save_with_format(&tmp, image::ImageFormat::Png)
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("thumbnail save: {e}")
        })?;
    if let Err(err) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_file(&tmp);
        if !dest.is_file() {
            return Err(format!("thumbnail commit: {err}"));
        }
    }
    prune_thumb_cache(cache_dir);
    Ok(dest.to_string_lossy().into_owned())
}

fn prune_thumb_cache(cache_dir: &Path) {
    let Ok(rd) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("png"))
        .filter_map(|e| {
            let m = e.metadata().ok()?.modified().ok()?;
            Some((m, e.path()))
        })
        .collect();
    if files.len() <= MAX_CACHED_THUMBS {
        return;
    }
    files.sort_by_key(|(m, _)| *m);
    let drop_count = files.len().saturating_sub(MAX_CACHED_THUMBS * 3 / 4);
    for (_, path) in files.into_iter().take(drop_count) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_thumbnail_downscales_and_hits_cache() {
        let root = std::env::temp_dir().join(format!("unidtk-thumb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("large.png");
        let cache = root.join("cache");
        let img = image::RgbaImage::from_pixel(400, 200, image::Rgba([40, 120, 220, 255]));
        img.save(&src).unwrap();

        let first = get_image_thumbnail_in(&src, 96, &cache).unwrap();
        let out = image::open(&first).unwrap();
        assert_eq!((out.width(), out.height()), (96, 48));

        let second = get_image_thumbnail_in(&src, 96, &cache).unwrap();
        assert_eq!(first, second);
        let _ = std::fs::remove_dir_all(&root);
    }
}
