use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub path: String,
    pub extension: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub created: Option<String>,
}

pub fn get_file_info(path: &str) -> Result<FileInfo, String> {
    let p = Path::new(path);
    let metadata = std::fs::metadata(p).map_err(|e| format!("Failed to read metadata: {}", e))?;

    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let extension = p.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();

    let modified = metadata.modified().ok().and_then(|t| {
        let duration = t.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{}", duration.as_secs()))
    });

    let created = metadata.created().ok().and_then(|t| {
        let duration = t.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{}", duration.as_secs()))
    });

    Ok(FileInfo {
        name,
        path: path.to_string(),
        extension,
        is_dir: metadata.is_dir(),
        size: if metadata.is_dir() { None } else { Some(metadata.len()) },
        modified,
        created,
    })
}

pub fn format_size(size: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;
    let output_size: String = match size {
        0..KB => format!("{} B", size as f64),
        KB..MB => format!("{:.1} KB", size as f64 / KB as f64),
        MB..GB => format!("{:.1} MB", size as f64 / MB as f64),
        GB..TB => format!("{:.1} GB", size as f64 / GB as f64),
        TB.. => format!("{:.1} TB", size as f64 / TB as f64),
    };
    output_size
}

pub fn get_file_type_name(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "svg" | "webp" | "ico" => "Image",
        "mp4" | "avi" | "mkv" | "mov" | "wmv" | "flv" | "webm" => "Video",
        "mp3" | "wav" | "flac" | "ogg" | "aac" | "wma" | "m4a" => "Audio",
        "txt" | "md" | "log" | "csv" => "Text",
        "json" | "xml" | "yaml" | "yml" | "toml" => "Config",
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "java" | "c" | "cpp" | "h" | "go" | "rb" | "php" => "Source Code",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" => "Archive",
        "pdf" => "PDF Document",
        "doc" | "docx" => "Word Document",
        "xls" | "xlsx" => "Spreadsheet",
        "ppt" | "pptx" => "Presentation",
        "exe" | "msi" | "dll" => "Executable",
        "ttf" | "otf" | "woff" | "woff2" => "Font",
        _ => "File",
    }
}

pub fn is_valid_filename(name: &str) -> Result<(), String> {
    let invalid_char: char = ' ';
    let forbidden_chars: [char; 9] = ['<', '>', ':', '/', '\"', '\\', '|', '?', '*'];
    let mut contain_forbidden_chars: bool = false;
    let mut contained_forbidden_char_was: char = ' ';
    for i in name.chars() {
        if forbidden_chars.contains(&i) {
            contain_forbidden_chars = true;
            contained_forbidden_char_was = i;
            break;
        }
    }
    let upper: String = name.to_uppercase().to_string();
    let reserved_names: [String; 22] = [
        "CON".to_string(),
        "PRN".to_string(),
        "AUX".to_string(),
        "NUL".to_string(),
        "COM1".to_string(),
        "COM2".to_string(),
        "COM3".to_string(),
        "COM4".to_string(),
        "COM5".to_string(),
        "COM6".to_string(),
        "COM7".to_string(),
        "COM8".to_string(),
        "COM9".to_string(),
        "LPT1".to_string(),
        "LPT2".to_string(),
        "LPT3".to_string(),
        "LPT4".to_string(),
        "LPT5".to_string(),
        "LPT6".to_string(),
        "LPT7".to_string(),
        "LPT8".to_string(),
        "LPT9".to_string(),
    ];
    let mut was_reserved_name: bool = false;
    let mut reserved_name_was: String = String::new();
    for i in reserved_names {
        if upper == i {
            was_reserved_name = true;
            reserved_name_was = i.to_string();
            break;
        }
    }
    let is_valid: Result<(), String> = match name {
        s if s.len() == 0 => Err("Filename cannot be empty".to_string()),
        s if s.len() > 255 => Err("Filename too long".to_string()),
        s if contain_forbidden_chars => Err(format!(
            "Invalid character: {}",
            contained_forbidden_char_was
        )),
        s if was_reserved_name => Err(format!("Reserved name: {}", reserved_name_was)),
        _ => Ok(()),
    };
    is_valid
}

#[cfg(windows)]
pub fn open_with_default(path: &str) -> Result<(), String> {
    // A folder never goes to ShellExecuteW: that launches Windows' own
    // explorer.exe. Folders stay inside the UniDTK Explorer overlay instead,
    // whatever the HKCU override state is.
    if Path::new(path).is_dir() {
        unidtk_api::emit("explorer-open", serde_json::json!(path));
        return Ok(());
    }
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let rc = ShellExecuteW(
            HWND::default(),
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if rc.0 as isize <= 32 {
            Err(format!("ShellExecute failed ({})", rc.0 as isize))
        } else {
            Ok(())
        }
    }
}

/// Android: hand the file to the system via an `ACTION_VIEW` intent through the
/// platform bridge (`content://` URI granted by the kernel's FileProvider).
#[cfg(not(windows))]
pub fn open_with_default(path: &str) -> Result<(), String> {
    match unidtk_api::android_bridge::platform() {
        Some(platform) => {
            if platform.open_file_external(path) {
                Ok(())
            } else {
                Err(format!("no Android activity can open: {path}"))
            }
        }
        None => Err("android platform bridge is not installed".to_string()),
    }
}

/// Whether the app holds MANAGE_EXTERNAL_STORAGE (Android 11+ all-files access).
#[cfg(not(windows))]
pub fn has_all_files_access() -> bool {
    unidtk_api::android_bridge::platform()
        .map(|p| p.has_all_files_access())
        .unwrap_or(false)
}

/// Ask the user to grant all-files access via the system settings page.
/// Returns true when the bridge could open the settings activity.
#[cfg(not(windows))]
pub fn request_all_files_access() -> bool {
    unidtk_api::android_bridge::platform()
        .map(|p| p.request_all_files_access())
        .unwrap_or(false)
}

pub fn create_directory(path: &str) -> Result<(), String> {
    // create_dir_all succeeds for a folder that exists, which made "New Folder"
    // reuse the same name forever; say so, as create_empty_file does.
    if Path::new(path).exists() {
        return Err("already exists".to_string());
    }
    std::fs::create_dir_all(path).map_err(|e| format!("create dir: {e}"))
}

pub fn create_empty_file(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if p.exists() {
        return Err("already exists".to_string());
    }
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create parent: {e}"))?;
        }
    }
    std::fs::File::create(p).map_err(|e| format!("create file: {e}"))?;
    Ok(())
}

/// `FILE_ATTRIBUTE_REPARSE_POINT`: symlinks, junctions and mount points.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// True for symlinks and junctions. `Metadata::is_symlink` reports false for
/// junctions, so the reparse attribute is the only reliable test on Windows.
#[cfg(windows)]
pub fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
pub fn is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn destination_exists(to: &Path) -> bool {
    // symlink_metadata also sees dangling links, which a plain exists() misses.
    std::fs::symlink_metadata(to).is_ok()
}

fn is_case_only_rename(from: &Path, to: &Path) -> bool {
    let (Some(from_name), Some(to_name)) = (from.file_name(), to.file_name()) else {
        return false;
    };
    if from.parent() != to.parent() || !from_name.to_string_lossy().eq_ignore_ascii_case(&to_name.to_string_lossy()) {
        return false;
    }
    same_file(from, to).unwrap_or(false)
}

/// Two paths name the same file when they report the same volume serial and file index.
#[cfg(windows)]
fn same_file(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (id_a, id_b) = (file_identity(a)?, file_identity(b)?);
    Ok(id_a == id_b)
}

/// Volume serial and 64-bit file index. Rust's own getters are still unstable.
#[cfg(windows)]
fn file_identity(path: &Path) -> std::io::Result<(u32, u32, u32)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
    };
    // Access 0 reads metadata only; the flag is what lets a directory open.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle() as _), &mut info) }
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}

#[cfg(not(windows))]
fn same_file(a: &Path, b: &Path) -> std::io::Result<bool> {
    Ok(a == b)
}

/// Renaming onto an existing path would silently replace it, so the destination
/// must be free. The one exception is a case-only rename of a file onto itself
/// (`report.txt` -> `Report.txt`): both names resolve to the same volume and file
/// index, so the rename changes only the stored case.
///
/// Anything else goes through `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`, so a
/// file that appears between the check and the move is refused by the system, not
/// replaced; `MOVEFILE_COPY_ALLOWED` lets a file move to another drive.
pub fn rename_path(from: &str, to: &str) -> Result<(), String> {
    let (from, to) = (Path::new(from), Path::new(to));
    if to.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err("destination path must not contain '..'".to_string());
    }
    let Some(name) = to.file_name().and_then(|n| n.to_str()) else {
        return Err("destination must have a valid filename".to_string());
    };
    is_valid_filename(name)?;
    if destination_exists(to) {
        if is_case_only_rename(from, to) {
            return std::fs::rename(from, to).map_err(|e| format!("rename: {e}"));
        }
        return Err(format!("destination already exists: {}", to.display()));
    }
    match move_without_replacing(from, to) {
        // A folder cannot be moved to another drive in one call: copy it, then remove
        // the source once the copy is complete.
        Err(code) if code == ERROR_NOT_SAME_DEVICE && from.is_dir() => {
            copy_path(&from.to_string_lossy(), &to.to_string_lossy())?;
            std::fs::remove_dir_all(from).map_err(|e| {
                format!("moved a copy to {}, but cannot remove the source: {e}", to.display())
            })
        }
        Err(code) => Err(format!("rename: {}", std::io::Error::from_raw_os_error(code as i32))),
        Ok(()) => Ok(()),
    }
}

const ERROR_NOT_SAME_DEVICE: u32 = 17;

/// `Err` carries the Win32 error code.
#[cfg(windows)]
fn move_without_replacing(from: &Path, to: &Path) -> Result<(), u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_COPY_ALLOWED};
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(std::iter::once(0)).collect() };
    let (from_w, to_w) = (wide(from), wide(to));
    unsafe { MoveFileExW(PCWSTR(from_w.as_ptr()), PCWSTR(to_w.as_ptr()), MOVEFILE_COPY_ALLOWED) }
        .map_err(|e| (e.code().0 as u32) & 0xFFFF)
}

#[cfg(not(windows))]
fn move_without_replacing(from: &Path, to: &Path) -> Result<(), u32> {
    std::fs::rename(from, to).map_err(|e| e.raw_os_error().unwrap_or(0) as u32)
}

pub fn copy_path(from: &str, to: &str) -> Result<(), String> {
    let (from, to) = (Path::new(from), Path::new(to));
    // A junction or symlink at the top level is refused outright: silently
    // copying nothing would look like success.
    let source_meta = std::fs::symlink_metadata(from).map_err(|e| format!("copy source: {e}"))?;
    if is_reparse_point(&source_meta) {
        return Err(format!("cannot copy a link or junction: {}", from.display()));
    }
    if from.is_dir() {
        ensure_not_into_itself(from, to)?;
        // Pasting a folder onto one of the same name would merge the two and stop at
        // the first file that exists, leaving a mix: refuse, as a file is refused.
        if destination_exists(to) {
            return Err(format!("destination already exists: {}", to.display()));
        }
        // The tree is built in a place that did not exist: if any part fails, it is
        // removed again, so there is no partial copy to find later.
        return copy_recursive(from, to).map_err(|error| {
            let _ = std::fs::remove_dir_all(to);
            error
        });
    }
    copy_recursive(from, to)
}

/// A folder cannot be copied into its own subtree: the walk would keep finding the
/// copies it is writing. The destination may not exist yet, so the longest existing
/// ancestor is canonicalized and the missing tail is appended.
fn ensure_not_into_itself(from: &Path, to: &Path) -> Result<(), String> {
    let source = from.canonicalize().map_err(|e| format!("copy source: {e}"))?;
    let destination = canonicalize_for_create(to).map_err(|e| format!("copy destination: {e}"))?;
    if destination.starts_with(&source) {
        return Err(format!("cannot copy a folder into itself: {}", from.display()));
    }
    Ok(())
}

fn canonicalize_for_create(path: &Path) -> std::io::Result<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => break,
        }
    }
    let mut resolved = existing.canonicalize()?;
    for name in missing.iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

fn copy_recursive(from: &Path, to: &Path) -> Result<(), String> {
    if from.is_dir() {
        std::fs::create_dir_all(to).map_err(|e| format!("copy mkdir: {e}"))?;
        for entry in std::fs::read_dir(from).map_err(|e| format!("copy read_dir: {e}"))? {
            let entry = entry.map_err(|e| format!("copy entry: {e}"))?;
            let child = entry.path();
            // Links are skipped: following a junction can loop back into the tree
            // being copied, or pull in data from outside the selection.
            let child_meta = std::fs::symlink_metadata(&child).map_err(|e| format!("copy entry: {e}"))?;
            if is_reparse_point(&child_meta) {
                continue;
            }
            copy_recursive(&child, &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        if destination_exists(to) {
            return Err(format!("destination already exists: {}", to.display()));
        }
        if let Some(parent) = to.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("copy parent: {e}"))?;
            }
        }
        std::fs::copy(from, to)
            .map(|_| ())
            .map_err(|e| format!("copy: {e}"))
    }
}

/// A drive root (`C:\`, `C:`) or an empty path: never a target for delete.
#[cfg(windows)]
fn is_filesystem_root(path: &str) -> bool {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    trimmed.is_empty() || (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// Android: the shared storage root and `/` itself are never delete targets.
#[cfg(not(windows))]
fn is_filesystem_root(path: &str) -> bool {
    let trimmed = path.trim().trim_end_matches('/');
    trimmed.is_empty() || trimmed == "/" || trimmed == "/storage/emulated/0" || trimmed == "/sdcard"
}

/// Why `path` cannot go to the Recycle Bin, if it cannot. The shell deletes an item
/// for good, without a word, when its drive has no bin (network shares, removable
/// drives), and this command's name promises the opposite.
#[cfg(windows)]
fn recycle_bin_missing(path: &str) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    // GetDriveType's answer for a local disk with a Recycle Bin (the constant sits in a
    // windows-crate feature this crate does not otherwise need).
    const DRIVE_FIXED: u32 = 3;
    let text = path.trim();
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    if text.starts_with(r"UNC\") || text.starts_with(r"\\") {
        return Some(format!("{path}: network locations have no Recycle Bin, so nothing was deleted"));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let root: Vec<u16> = format!("{}:\\", bytes[0] as char).encode_utf16().chain(std::iter::once(0)).collect();
        if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
            return Some(format!("{path}: this drive has no Recycle Bin, so nothing was deleted"));
        }
    }
    None
}

#[cfg(windows)]
pub fn delete_to_recycle_bin(path: &str) -> Result<(), String> {
    if is_filesystem_root(path) {
        return Err(format!("refusing to delete a drive root: {path:?}"));
    }
    if let Some(reason) = recycle_bin_missing(path) {
        return Err(reason);
    }
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_SILENT, SHFILEOPSTRUCTW,
    };

    let mut from: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .chain(std::iter::once(0))
        .collect();

    let mut op = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_mut_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_SILENT.0) as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };

    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        Err(format!("SHFileOperation failed ({code})"))
    } else {
        Ok(())
    }
}

/// Android has no Recycle Bin: delete permanently via `remove_file`/`remove_dir_all`.
#[cfg(not(windows))]
pub fn delete_to_recycle_bin(path: &str) -> Result<(), String> {
    if is_filesystem_root(path) {
        return Err(format!("refusing to delete a storage root: {path:?}"));
    }
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("path does not exist: {path}"));
    }
    if p.is_dir() {
        std::fs::remove_dir_all(p).map_err(|e| format!("delete dir: {e}"))
    } else {
        std::fs::remove_file(p).map_err(|e| format!("delete file: {e}"))
    }
}

#[allow(dead_code)]
pub fn unique_path(dir: &str, name: &str) -> PathBuf {
    let mut candidate = Path::new(dir).join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string());
    let ext = Path::new(name)
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for i in 2..200 {
        candidate = Path::new(dir).join(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creating_a_folder_that_exists_is_an_error() {
        let root = Scratch::new("mkdir-twice");
        let dir = root.0.join("New Folder");
        assert!(create_directory(path_str(&dir)).is_ok());
        assert_eq!(create_directory(path_str(&dir)), Err("already exists".to_string()));
    }

    #[test]
    fn rename_moves_to_a_free_name_and_never_replaces() {
        let root = Scratch::new("rename-free");
        let (from, to) = (root.0.join("a.txt"), root.0.join("b.txt"));
        std::fs::write(&from, "payload").unwrap();
        rename_path(path_str(&from), path_str(&to)).expect("a free name is fine");
        assert!(!from.exists());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "payload");

        // A folder moves as well.
        let (dir, moved) = (root.0.join("d"), root.0.join("e"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        rename_path(path_str(&dir), path_str(&moved)).unwrap();
        assert!(moved.join("f.txt").exists());

        // The system call itself refuses a destination that exists: no REPLACE_EXISTING.
        std::fs::write(&from, "again").unwrap();
        assert!(move_without_replacing(&from, &to).is_err());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "payload");
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_is_not_merged_into_an_existing_one_and_a_failed_copy_leaves_nothing() {
        let root = Scratch::new("copy-merge");
        let (src, dst) = (root.0.join("src"), root.0.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("new.txt"), "n").unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("old.txt"), "o").unwrap();
        assert!(copy_path(path_str(&src), path_str(&dst)).is_err());
        assert!(!dst.join("new.txt").exists(), "nothing was merged in");
        assert!(dst.join("old.txt").exists());

        // A copy that fails midway is removed again: one file is held open exclusively,
        // so copying it fails after the rest may already have been written.
        use std::os::windows::fs::OpenOptionsExt;
        let (src2, dst2) = (root.0.join("src2"), root.0.join("dst2"));
        std::fs::create_dir_all(&src2).unwrap();
        std::fs::write(src2.join("a.txt"), "a").unwrap();
        std::fs::write(src2.join("z.txt"), "z").unwrap();
        let _held = std::fs::OpenOptions::new().read(true).share_mode(0).open(src2.join("z.txt")).unwrap();
        assert!(copy_path(path_str(&src2), path_str(&dst2)).is_err());
        assert!(!dst2.exists(), "a failed copy must leave no partial tree");
    }

    #[cfg(windows)]
    #[test]
    fn the_recycle_bin_command_refuses_places_that_have_none() {
        let unc = r"\\no-such-host\share\file.txt";
        assert!(recycle_bin_missing(unc).is_some());
        assert!(recycle_bin_missing(r"\\?\UNC\no-such-host\share\file.txt").is_some());
        assert!(recycle_bin_missing(r"C:\Users\x\file.txt").is_none());
        let error = delete_to_recycle_bin(unc).unwrap_err();
        assert!(error.contains("Recycle Bin"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn drive_roots_are_never_deleted() {
        for root in ["C:\\", "C:", "d:/", "", "  "] {
            assert!(is_filesystem_root(root), "{root:?} is a root");
            assert!(delete_to_recycle_bin(root).is_err(), "{root:?} must be refused");
        }
        for ordinary in ["C:\\Users", "D:\\a\\b.txt", "C:\\Windows\\"] {
            assert!(!is_filesystem_root(ordinary), "{ordinary:?} is not a root");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn storage_roots_are_never_deleted() {
        for root in ["/", "/storage/emulated/0", "/sdcard", "", "  "] {
            assert!(is_filesystem_root(root), "{root:?} is a root");
            assert!(delete_to_recycle_bin(root).is_err(), "{root:?} must be refused");
        }
        for ordinary in ["/storage/emulated/0/Download", "/sdcard/Music/a.mp3"] {
            assert!(!is_filesystem_root(ordinary), "{ordinary:?} is not a root");
        }
    }

    /// Scratch directory under the system temp dir, removed on drop (also on panic).
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("unidtk-files-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn path_str(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn rename_refuses_to_overwrite_an_existing_file() {
        let root = Scratch::new("rename-clash");
        let from = root.0.join("a.txt");
        let to = root.0.join("b.txt");
        std::fs::write(&from, "source").unwrap();
        std::fs::write(&to, "keep me").unwrap();

        let result = rename_path(path_str(&from), path_str(&to));

        assert!(result.is_err(), "rename over an existing file must fail");
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "keep me");
        assert!(from.exists());
    }

    #[cfg(windows)]
    #[test]
    fn rename_allows_a_case_only_change_on_the_same_file() {
        let root = Scratch::new("rename-case");
        let from = root.0.join("report.txt");
        let to = root.0.join("Report.txt");
        std::fs::write(&from, "data").unwrap();

        rename_path(path_str(&from), path_str(&to)).expect("case-only rename must work");

        let names: Vec<String> = std::fs::read_dir(&root.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Report.txt".to_string()]);
    }

    #[test]
    fn copy_refuses_to_overwrite_an_existing_file() {
        let root = Scratch::new("copy-clash");
        let from = root.0.join("a.txt");
        let to = root.0.join("b.txt");
        std::fs::write(&from, "source").unwrap();
        std::fs::write(&to, "keep me").unwrap();

        let result = copy_path(path_str(&from), path_str(&to));

        assert!(result.is_err(), "copy over an existing file must fail");
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "keep me");
    }

    #[test]
    fn copy_refuses_a_folder_into_its_own_subtree() {
        let root = Scratch::new("copy-subtree");
        let src = root.0.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub").join("f.txt"), "x").unwrap();

        let result = copy_path(path_str(&src), path_str(&src.join("sub").join("copy")));

        assert!(result.is_err(), "copying a folder into itself must fail");
        assert!(!src.join("sub").join("copy").exists());
    }

    #[test]
    fn copy_creates_missing_parent_folders_for_the_destination() {
        let root = Scratch::new("copy-nested");
        let src = root.0.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f.txt"), "x").unwrap();
        let dest = root.0.join("new").join("deeper").join("dst");

        copy_path(path_str(&src), path_str(&dest)).expect("copy into a new nested folder must work");

        assert_eq!(std::fs::read_to_string(dest.join("f.txt")).unwrap(), "x");
    }

    #[cfg(windows)]
    #[test]
    fn copy_skips_junctions_instead_of_following_them() {
        let root = Scratch::new("copy-junction");
        let src = root.0.join("src");
        let outside = root.0.join("outside");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(src.join("real.txt"), "real").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside").unwrap();
        let junction = src.join("link");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", path_str(&junction), path_str(&outside)])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J must create the junction");

        let dest = root.0.join("dst");
        copy_path(path_str(&src), path_str(&dest)).unwrap();

        assert!(dest.join("real.txt").exists());
        assert!(!dest.join("link").exists(), "junction must not be copied");
        std::fs::remove_dir(&junction).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn rename_rejects_parent_traversal_and_invalid_names() {
        let root = Scratch::new("rename-guard");
        let from = root.0.join("ok.txt");
        std::fs::write(&from, "x").unwrap();

        let traversal = root.0.join("..").join("escape.txt");
        assert!(rename_path(path_str(&from), path_str(&traversal)).is_err());

        let reserved = root.0.join("CON");
        assert!(rename_path(path_str(&from), path_str(&reserved)).is_err());

        let bad_char = format!("{}\\bad*name.txt", root.0.display());
        assert!(rename_path(path_str(&from), &bad_char).is_err());
        assert!(from.exists(), "source must remain untouched after rejected renames");
    }
}
