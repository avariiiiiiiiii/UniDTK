//! Clipboard: Windows uses the Win32 clipboard (CF_HDROP / CF_UNICODETEXT);
//! Android uses the platform bridge for text and keeps the file copy/cut
//! selection in memory (Android has no file-list clipboard format).

use std::path::PathBuf;

#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
#[cfg(windows)]
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
#[cfg(windows)]
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
#[cfg(windows)]
use windows::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};

#[cfg(windows)]
const CF_HDROP: u32 = 15;
#[cfg(windows)]
const CF_UNICODETEXT: u32 = 13;

/// What the next program that pastes these files does with them. Explorer and most file
/// managers read it from the "Preferred DropEffect" format: without it every paste is a copy.
#[cfg(windows)]
const DROPEFFECT_COPY: u32 = 1;
#[cfg(windows)]
const DROPEFFECT_MOVE: u32 = 2;

#[cfg(windows)]
fn drop_effect(cut: bool) -> u32 {
    if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY }
}

/// Attempts made on `OpenClipboard` while another process holds the clipboard.
#[cfg(windows)]
const OPEN_CLIPBOARD_ATTEMPTS: u32 = 10;
#[cfg(windows)]
const OPEN_CLIPBOARD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// Opens the clipboard, retrying briefly: contention with another process clears
/// within milliseconds. The attempt count bounds the wait to about 200 ms.
#[cfg(windows)]
fn open_clipboard() -> Result<(), String> {
    retry_open_clipboard(
        || unsafe { OpenClipboard(HWND(std::ptr::null_mut())) }.map_err(|e| format!("OpenClipboard failed: {e}")),
        OPEN_CLIPBOARD_ATTEMPTS,
        OPEN_CLIPBOARD_RETRY_DELAY,
    )
}

#[cfg(windows)]
fn retry_open_clipboard<F>(mut open: F, attempts: u32, delay: std::time::Duration) -> Result<(), String>
where
    F: FnMut() -> Result<(), String>,
{
    let mut last_error = String::new();
    for attempt in 0..attempts {
        match open() {
            Ok(()) => return Ok(()),
            Err(e) => last_error = e,
        }
        if attempt + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    Err(last_error)
}

/// Frees a global block that was never handed to the clipboard. Once
/// `SetClipboardData` succeeds the clipboard owns the block, and freeing it again
/// would be a double free, so the release runs only on failure.
#[cfg(windows)]
fn release_unless_owned<F: FnOnce()>(outcome: Result<(), String>, release: F) -> Result<(), String> {
    if outcome.is_err() {
        release();
    }
    outcome
}

// ── In-memory file copy/cut state (all platforms; authoritative on Android) ──

/// The file selection for the next paste, and whether it is a cut (move) or copy.
/// On Windows this mirrors what was placed on the OS clipboard; on Android it is
/// the only place the selection lives (the system clipboard carries text only).
static FILE_CLIPBOARD: std::sync::Mutex<Option<(Vec<PathBuf>, bool)>> = std::sync::Mutex::new(None);

fn set_file_clipboard(paths: &[PathBuf], cut: bool) {
    if let Ok(mut guard) = FILE_CLIPBOARD.lock() {
        *guard = Some((paths.to_vec(), cut));
    }
}

fn take_file_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    FILE_CLIPBOARD.lock().ok().and_then(|mut g| g.take())
}

fn peek_file_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    FILE_CLIPBOARD.lock().ok().and_then(|g| g.clone())
}

fn clear_file_clipboard() {
    if let Ok(mut guard) = FILE_CLIPBOARD.lock() {
        *guard = None;
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

#[cfg(windows)]
pub fn copy_files_to_clipboard(paths: &[PathBuf], cut: bool) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    set_file_clipboard(paths, cut);

    let mut buffer: Vec<u16> = Vec::new();
    for path in paths {
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        buffer.extend(wide);
        buffer.push(0);
    }
    buffer.push(0);

    let dropfiles_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = dropfiles_size + buffer.len() * 2;

    unsafe {
        let h_global = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let h_effect = match alloc_drop_effect(drop_effect(cut)) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = GlobalFree(h_global);
                return Err(error);
            }
        };
        let outcome = publish_hdrop(h_global, dropfiles_size, &buffer, h_effect);
        // The effect block is released by the function that failed to hand it over.
        release_unless_owned(outcome, || {
            let _ = GlobalFree(h_global);
        })
    }
}

/// Android: the system clipboard has no file-list format, so the selection is
/// kept in memory and the paste reads it back from here.
#[cfg(not(windows))]
pub fn copy_files_to_clipboard(paths: &[PathBuf], cut: bool) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    set_file_clipboard(paths, cut);
    Ok(())
}

#[cfg(windows)]
unsafe fn alloc_drop_effect(effect: u32) -> Result<HGLOBAL, String> {
    let handle = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 4).map_err(|e| format!("GlobalAlloc failed: {e}"))?;
    let ptr = GlobalLock(handle);
    if ptr.is_null() {
        let _ = GlobalFree(handle);
        return Err("GlobalLock failed".into());
    }
    *(ptr as *mut u32) = effect;
    let _ = GlobalUnlock(handle);
    Ok(handle)
}

/// Fills a DROPFILES block and hands it to the clipboard, with the drop effect
/// (copy or move) beside it. Every failure returns before the clipboard takes ownership
/// of `h_global`, so the caller frees that block; the effect block is freed here when
/// the clipboard did not take it.
#[cfg(windows)]
unsafe fn publish_hdrop(
    h_global: HGLOBAL,
    dropfiles_size: usize,
    buffer: &[u16],
    h_effect: HGLOBAL,
) -> Result<(), String> {
    let ptr = GlobalLock(h_global);
    if ptr.is_null() {
        return Err("GlobalLock failed".into());
    }

    let dropfiles = ptr as *mut DROPFILES;
    (*dropfiles).pFiles = dropfiles_size as u32;
    (*dropfiles).fWide = true.into();

    let dest = (ptr as *mut u8).add(dropfiles_size) as *mut u16;
    std::ptr::copy_nonoverlapping(buffer.as_ptr(), dest, buffer.len());

    let _ = GlobalUnlock(h_global);

    if let Err(error) = open_clipboard() {
        let _ = GlobalFree(h_effect);
        return Err(error);
    }
    let effect_format = RegisterClipboardFormatW(windows::core::w!("Preferred DropEffect"));
    let result = (|| -> Result<(), String> {
        if let Err(e) = EmptyClipboard() {
            let _ = GlobalFree(h_effect);
            return Err(format!("EmptyClipboard failed: {e}"));
        }
        // The effect first: if the file list then fails, emptying the clipboard again
        // drops it, and the caller still owns the file-list block.
        if effect_format == 0 {
            let _ = GlobalFree(h_effect);
            return Err("RegisterClipboardFormat failed".to_string());
        }
        if let Err(e) = SetClipboardData(effect_format, HANDLE(h_effect.0)) {
            let _ = GlobalFree(h_effect);
            return Err(format!("SetClipboardData (drop effect) failed: {e}"));
        }
        SetClipboardData(CF_HDROP, HANDLE(h_global.0))
            .map(|_| ())
            .map_err(|e| {
                let _ = EmptyClipboard();
                format!("SetClipboardData failed: {e}")
            })
    })();
    let _ = CloseClipboard();
    result
}

/// The bytes `CF_UNICODETEXT` expects: the text in UTF-16 with the closing NUL
/// every string on the Windows clipboard must carry. The length is counted in
/// UTF-16 code units, not in `char`s: a non-BMP character takes two, and a block
/// sized by characters would truncate it.
#[cfg(windows)]
fn text_payload(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Puts plain Unicode text on the clipboard. Used by the kernel's widget copy
/// action, which runs in a window that never gets OS focus.
#[cfg(windows)]
pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    let payload = text_payload(text);
    // Two bytes per code unit, the NUL included; an empty text is that NUL alone.
    let bytes = payload.len() * std::mem::size_of::<u16>();
    unsafe {
        let h_global = GlobalAlloc(GMEM_MOVEABLE, bytes)
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let outcome = publish_text(h_global, &payload);
        release_unless_owned(outcome, || {
            let _ = GlobalFree(h_global);
        })
    }
}

/// Android: text goes through the platform bridge (ClipboardManager).
#[cfg(not(windows))]
pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    match unidtk_api::android_bridge::platform() {
        Some(platform) => {
            if platform.set_clipboard_text(text) {
                Ok(())
            } else {
                Err("Android set_clipboard_text failed".to_string())
            }
        }
        None => Err("android platform bridge is not installed".to_string()),
    }
}

#[cfg(windows)]
unsafe fn publish_text(h_global: HGLOBAL, wide: &[u16]) -> Result<(), String> {
    let ptr = GlobalLock(h_global);
    if ptr.is_null() {
        return Err("GlobalLock failed".into());
    }
    std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr as *mut u16, wide.len());
    let _ = GlobalUnlock(h_global);

    open_clipboard()?;
    let result = EmptyClipboard()
        .map_err(|e| format!("EmptyClipboard failed: {e}"))
        .and_then(|_| {
            SetClipboardData(CF_UNICODETEXT, HANDLE(h_global.0))
                .map(|_| ())
                .map_err(|e| format!("SetClipboardData failed: {e}"))
        });
    let _ = CloseClipboard();
    result
}

#[cfg(windows)]
pub fn paste_files_from_clipboard() -> Result<Vec<PathBuf>, String> {
    // Prefer the OS clipboard (another app may have put files there); fall back
    // to our own in-memory selection when the OS clipboard has no CF_HDROP.
    let mut files = Vec::new();
    unsafe {
        OpenClipboard(HWND(std::ptr::null_mut()))
            .map_err(|e| format!("OpenClipboard failed: {e}"))?;
        let handle = match GetClipboardData(CF_HDROP) {
            Ok(h) => h,
            Err(_) => {
                let _ = CloseClipboard();
                return Ok(peek_file_clipboard().map(|(paths, _)| paths).unwrap_or_default());
            }
        };
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, 0xFFFFFFFF, None);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, i, Some(&mut buf));
            buf.pop(); // remove trailing null
            files.push(PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        let _ = CloseClipboard();
    }
    if files.is_empty() {
        if let Some((paths, _)) = peek_file_clipboard() {
            files = paths;
        }
    }
    Ok(files)
}

/// Android: file lists live only in memory.
#[cfg(not(windows))]
pub fn paste_files_from_clipboard() -> Result<Vec<PathBuf>, String> {
    Ok(peek_file_clipboard().map(|(paths, _)| paths).unwrap_or_default())
}

/// Whether the current file selection is a cut (move) rather than a copy.
/// Used by the paste command to decide between copy and move semantics.
pub fn paste_is_cut() -> bool {
    peek_file_clipboard().map(|(_, cut)| cut).unwrap_or(false)
}

/// Consume the in-memory file selection (used after a cut-paste moves the files).
pub fn consume_file_clipboard() -> Option<(Vec<PathBuf>, bool)> {
    take_file_clipboard()
}

/// Text on the clipboard: a browser's link (`UniformResourceLocatorW`) first,
/// otherwise plain Unicode text. `None` when there is neither.
#[cfg(windows)]
pub fn paste_text_from_clipboard() -> Result<Option<String>, String> {
    use windows::core::w;
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;

    unsafe {
        let url_format = RegisterClipboardFormatW(w!("UniformResourceLocatorW"));
        OpenClipboard(HWND(std::ptr::null_mut()))
            .map_err(|e| format!("OpenClipboard failed: {e}"))?;
        let mut text = None;
        for format in [url_format, CF_UNICODETEXT] {
            if format == 0 {
                continue;
            }
            let Ok(handle) = GetClipboardData(format) else { continue };
            let global = windows::Win32::Foundation::HGLOBAL(handle.0);
            let ptr = GlobalLock(global) as *const u16;
            if ptr.is_null() {
                continue;
            }
            // Another process owns this block: trust its size, not a terminator.
            let capacity = windows::Win32::System::Memory::GlobalSize(global) / 2;
            let mut len = 0usize;
            while len < capacity && *ptr.add(len) != 0 {
                len += 1;
            }
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(global);
            if !value.trim().is_empty() {
                text = Some(value.trim().to_string());
                break;
            }
        }
        let _ = CloseClipboard();
        Ok(text)
    }
}

/// Android: text comes from the platform bridge (ClipboardManager).
#[cfg(not(windows))]
pub fn paste_text_from_clipboard() -> Result<Option<String>, String> {
    match unidtk_api::android_bridge::platform() {
        Some(platform) => {
            let text = platform.get_clipboard_text();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        None => Ok(None),
    }
}

#[cfg(windows)]
pub fn clear_clipboard() {
    clear_file_clipboard();
    unsafe {
        if OpenClipboard(HWND(std::ptr::null_mut())).is_ok() {
            let _ = EmptyClipboard();
            let _ = CloseClipboard();
        }
    }
}

#[cfg(not(windows))]
pub fn clear_clipboard() {
    clear_file_clipboard();
    if let Some(platform) = unidtk_api::android_bridge::platform() {
        let _ = platform.set_clipboard_text("");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn failed_publish_releases_the_memory_block() {
        let mut freed = 0;

        let outcome = release_unless_owned(Err("SetClipboardData failed".to_string()), || freed += 1);

        assert!(outcome.is_err());
        assert_eq!(freed, 1);
    }

    #[test]
    fn successful_publish_never_frees_the_block_the_clipboard_owns() {
        let mut freed = 0;

        let outcome = release_unless_owned(Ok(()), || freed += 1);

        assert!(outcome.is_ok());
        assert_eq!(freed, 0, "freeing after SetClipboardData succeeds is a double free");
    }

    #[test]
    fn open_retries_while_another_process_holds_the_clipboard() {
        let mut calls = 0;

        let outcome = retry_open_clipboard(
            || {
                calls += 1;
                if calls < 3 {
                    Err("busy".to_string())
                } else {
                    Ok(())
                }
            },
            5,
            std::time::Duration::ZERO,
        );

        assert!(outcome.is_ok());
        assert_eq!(calls, 3);
    }

    #[test]
    fn open_gives_up_after_a_bounded_number_of_attempts() {
        let mut calls = 0;

        let outcome: Result<(), String> = retry_open_clipboard(
            || {
                calls += 1;
                Err("busy".to_string())
            },
            4,
            std::time::Duration::ZERO,
        );

        assert!(outcome.is_err());
        assert_eq!(calls, 4);
    }

    #[test]
    fn the_text_payload_is_utf16_with_a_nul_and_two_bytes_per_code_unit() {
        let text = "C:\\😀\\Ä";

        let payload = text_payload(text);

        assert_eq!(payload.last(), Some(&0), "CF_UNICODETEXT must end with a NUL");
        assert_eq!(
            payload.len(),
            text.encode_utf16().count() + 1,
            "the terminator, on top of one code unit per UTF-16 unit"
        );
        assert!(
            payload.len() > text.chars().count() + 1,
            "a non-BMP character takes two code units, so counting chars would under-allocate"
        );
        assert_eq!(
            payload.len() * std::mem::size_of::<u16>(),
            payload.len() * 2,
            "the global block is two bytes per code unit"
        );
        assert_eq!(String::from_utf16_lossy(&payload[..payload.len() - 1]), text);
    }

    #[test]
    fn an_empty_text_is_a_block_holding_the_nul_alone() {
        let payload = text_payload("");

        assert_eq!(payload, vec![0], "an empty string must still be a one-unit block");
        assert_eq!(payload.len() * std::mem::size_of::<u16>(), 2);
    }

    #[test]
    fn a_path_list_keeps_its_carriage_returns() {
        let text = "C:\\a.txt\r\nD:\\b.txt";

        let payload = text_payload(text);

        assert_eq!(String::from_utf16_lossy(&payload[..payload.len() - 1]), text);
        assert!(
            payload.contains(&u16::from(b'\r')),
            "the interface joins selected paths with CRLF and the clipboard must keep them"
        );
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn file_clipboard_round_trips_copy_and_cut() {
        let paths = vec![PathBuf::from("/storage/emulated/0/Download/a.txt")];
        copy_files_to_clipboard(&paths, false).unwrap();
        assert_eq!(paste_files_from_clipboard().unwrap(), paths);
        assert!(!paste_is_cut());

        copy_files_to_clipboard(&paths, true).unwrap();
        assert!(paste_is_cut());
        let (taken, cut) = consume_file_clipboard().expect("selection present");
        assert!(cut);
        assert_eq!(taken, paths);
        assert!(paste_files_from_clipboard().unwrap().is_empty(), "consumed");
    }

    #[test]
    fn clear_empties_the_file_selection() {
        let paths = vec![PathBuf::from("/sdcard/x.txt")];
        copy_files_to_clipboard(&paths, false).unwrap();
        clear_clipboard();
        assert!(paste_files_from_clipboard().unwrap().is_empty());
    }
}
