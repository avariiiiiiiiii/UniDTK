//! Inline Markdown → TDLib `formattedText` conversion, TDLib metadata extractors,
//! and local Windows file helpers scoped strictly to `modules/telegram`
//! (`r[modules.vertical-slice]`, `r[modules.no-module-to-module]`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Parses Telegram Desktop–style inline markers (`**bold**`, `__italic__`, `~~strike~~`,
/// `||spoiler||`, `` `code` ``, and fenced ```` ```code``` ````) into plain text plus TDLib
/// UTF-16 `textEntity` objects. Unclosed markers and regular punctuation stay untouched.
pub(crate) fn parse_inline_markdown(input: &str) -> (String, Vec<Value>) {
    let mut out = String::with_capacity(input.len());
    let mut entities = Vec::new();
    let mut utf16_len: u64 = 0;
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];
        if rest.starts_with("```") {
            if let Some(close_rel) = rest[3..].find("```") {
                let inner_raw = &rest[3..3 + close_rel];
                let (lang, body) = match inner_raw.find('\n') {
                    Some(nl) => {
                        let first = inner_raw[..nl].trim();
                        if !first.is_empty() && first.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '#' | '.')) {
                            (Some(first), &inner_raw[nl + 1..])
                        } else {
                            (None, inner_raw.trim_start_matches('\n'))
                        }
                    }
                    None => (None, inner_raw),
                };
                if !body.is_empty() {
                    let len16 = body.encode_utf16().count() as u64;
                    let kind = match lang {
                        Some(language) => json!({ "@type": "textEntityTypePreCode", "language": language }),
                        None => json!({ "@type": "textEntityTypePre" }),
                    };
                    entities.push(json!({ "offset": utf16_len, "length": len16, "type": kind }));
                    out.push_str(body);
                    utf16_len += len16;
                    i += 3 + close_rel + 3;
                    continue;
                }
            }
        }
        if bytes[i] == b'`' {
            if let Some(close_rel) = rest[1..].find('`') {
                let body = &rest[1..1 + close_rel];
                if !body.is_empty() && !body.contains('\n') {
                    let len16 = body.encode_utf16().count() as u64;
                    entities.push(json!({
                        "offset": utf16_len,
                        "length": len16,
                        "type": { "@type": "textEntityTypeCode" }
                    }));
                    out.push_str(body);
                    utf16_len += len16;
                    i += close_rel + 2;
                    continue;
                }
            }
        }
        let paired = [
            ("**", "textEntityTypeBold"),
            ("__", "textEntityTypeItalic"),
            ("~~", "textEntityTypeStrikethrough"),
            ("||", "textEntityTypeSpoiler"),
        ];
        let mut matched = false;
        for (delim, td_type) in paired {
            if rest.starts_with(delim) {
                if let Some(close_rel) = rest[delim.len()..].find(delim) {
                    let body = &rest[delim.len()..delim.len() + close_rel];
                    if !body.is_empty() {
                        let len16 = body.encode_utf16().count() as u64;
                        entities.push(json!({
                            "offset": utf16_len,
                            "length": len16,
                            "type": { "@type": td_type }
                        }));
                        out.push_str(body);
                        utf16_len += len16;
                        i += delim.len() * 2 + close_rel;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if matched {
            continue;
        }
        let Some(ch) = rest.chars().next() else { break };
        out.push(ch);
        utf16_len += ch.len_utf16() as u64;
        i += ch.len_utf8();
    }
    (out, entities)
}

/// Extracts TDLib's `sending_state` into `"pending"` or `"failed"`.
pub(crate) fn parse_sending_state(message: &Value) -> Option<String> {
    match message.pointer("/sending_state/@type").and_then(Value::as_str)? {
        "messageSendingStatePending" => Some("pending".into()),
        "messageSendingStateFailed" => Some("failed".into()),
        _ => None,
    }
}

/// Extracts a human-readable `forward_info.origin` label, enriching user/chat ids from caches.
pub(crate) fn parse_forward_origin(
    message: &Value,
    users: &HashMap<i64, String>,
    chats: &HashMap<String, super::TelegramChat>,
) -> Option<String> {
    let origin = message.pointer("/forward_info/origin")?;
    match origin.get("@type").and_then(Value::as_str)? {
        "messageOriginHiddenUser" => origin
            .get("sender_user_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "messageOriginUser" => {
            let uid = origin.get("sender_user_id").and_then(Value::as_i64)?;
            users
                .get(&uid)
                .cloned()
                .or_else(|| Some(format!("Пользователь {uid}")))
        }
        "messageOriginChat" => {
            let cid = origin.get("sender_chat_id").map(super::td_id_to_string)?;
            chats
                .get(&cid)
                .map(|c| c.title.clone())
                .or_else(|| origin.get("author_signature").and_then(Value::as_str).map(str::to_string))
        }
        "messageOriginChannel" => {
            let cid = origin.get("chat_id").map(super::td_id_to_string)?;
            let sig = origin
                .get("author_signature")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (chats.get(&cid).map(|c| c.title.as_str()), sig) {
                (Some(title), Some(s)) => Some(format!("{title} ({s})")),
                (Some(title), None) => Some(title.to_string()),
                (None, Some(s)) => Some(s.to_string()),
                (None, None) => None,
            }
        }
        _ => None,
    }
}

/// Maps a TDLib `updateChatAction.action` into a compact canonical token for the UI.
pub(crate) fn parse_chat_action(action: &Value) -> &'static str {
    match action.get("@type").and_then(Value::as_str).unwrap_or_default() {
        "chatActionTyping" => "typing",
        "chatActionRecordingVoiceNote" => "recording_voice",
        "chatActionUploadingVoiceNote" => "uploading_voice",
        "chatActionRecordingVideo" => "recording_video",
        "chatActionUploadingVideo" => "uploading_video",
        "chatActionRecordingVideoNote" => "recording_video_note",
        "chatActionUploadingVideoNote" => "uploading_video_note",
        "chatActionUploadingPhoto" => "uploading_photo",
        "chatActionUploadingDocument" => "uploading_document",
        "chatActionChoosingSticker" => "choosing_sticker",
        _ => "cancel",
    }
}

fn validate_tdlib_file(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path is empty".into());
    }
    let base = unidtk_api::paths::data_dir().join("tdlib");
    let canon_base = std::fs::canonicalize(&base)
        .map_err(|e| format!("tdlib directory unavailable: {e}"))?;
    let canon_path = std::fs::canonicalize(Path::new(trimmed))
        .map_err(|e| format!("file not found: {e}"))?;
    if !canon_path.starts_with(&canon_base) {
        return Err("refusing to open file outside the Telegram cache directory".into());
    }
    if !canon_path.is_file() {
        return Err("path is not a regular file".into());
    }
    Ok(strip_extended_prefix(canon_path))
}

fn strip_extended_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg(windows)]
pub(crate) fn open_tdlib_file(raw: &str) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let path = validate_tdlib_file(raw)?;
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: both pointers reference null-terminated UTF-16 buffers alive across the call.
    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (rc.0 as isize) <= 32 {
        return Err(format!("ShellExecuteW failed ({})", rc.0 as isize));
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn open_tdlib_file(raw: &str) -> Result<(), String> {
    let _ = validate_tdlib_file(raw)?;
    Err("open_tdlib_file is only supported on Windows".into())
}

pub(crate) fn reveal_tdlib_file(raw: &str) -> Result<String, String> {
    let path = validate_tdlib_file(raw)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Runs the native Windows `IFileOpenDialog` fallback on a dedicated STA thread when
/// the in-shell Explorer picker is unavailable (e.g. `explorer` module disabled).
#[cfg(windows)]
pub(crate) fn pick_local_file() -> Result<Option<String>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("telegram-file-dialog".into())
        .spawn(move || {
            let result = unsafe { pick_local_file_sta() };
            let _ = tx.send(result);
        })
        .map_err(|e| format!("spawn file dialog thread: {e}"))?;
    rx.recv()
        .map_err(|_| "file dialog thread ended unexpectedly".to_string())?
}

#[cfg(windows)]
unsafe fn pick_local_file_sta() -> Result<Option<String>, String> {
    use windows::core::w;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
        FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
    };

    let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let com_owned = hr.is_ok();
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let _guard = ComGuard(com_owned);

    let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
        .map_err(|e| format!("CoCreateInstance(FileOpenDialog): {e}"))?;
    let mut opts = dialog.GetOptions().unwrap_or_default();
    opts |= FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR;
    let _ = dialog.SetOptions(opts);
    let _ = dialog.SetTitle(w!("Отправить файл в Telegram"));

    match dialog.Show(HWND::default()) {
        Ok(()) => {}
        Err(err) if err.code().0 as u32 == 0x8007_04C7 => return Ok(None),
        Err(err) => return Err(format!("IFileOpenDialog::Show: {err}")),
    }
    let item = dialog
        .GetResult()
        .map_err(|e| format!("IFileOpenDialog::GetResult: {e}"))?;
    let pwstr = item
        .GetDisplayName(SIGDN_FILESYSPATH)
        .map_err(|e| format!("GetDisplayName: {e}"))?;
    let chosen = pwstr.to_string().unwrap_or_default().trim().to_string();
    CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
    if chosen.is_empty() {
        Ok(None)
    } else {
        Ok(Some(chosen))
    }
}

#[cfg(not(windows))]
pub(crate) fn pick_local_file() -> Result<Option<String>, String> {
    Err("pick_local_file is only supported on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_markdown_handles_utf16_and_leaves_punctuation() {
        let (plain, entities) = parse_inline_markdown("Привет **мир**! См. `code` и ||секрет||, x - y.");
        assert_eq!(plain, "Привет мир! См. code и секрет, x - y.");
        assert_eq!(entities.len(), 3);
        assert_eq!(entities[0]["offset"], 7);
        assert_eq!(entities[0]["length"], 3);
        assert_eq!(entities[0]["type"]["@type"], "textEntityTypeBold");
        assert_eq!(entities[1]["offset"], 16);
        assert_eq!(entities[1]["length"], 4);
        assert_eq!(entities[1]["type"]["@type"], "textEntityTypeCode");
        assert_eq!(entities[2]["type"]["@type"], "textEntityTypeSpoiler");
    }

    #[test]
    fn inline_markdown_keeps_unclosed_delimiters_intact() {
        let (plain, entities) = parse_inline_markdown("цена 2**3 и _подчеркивание_");
        assert_eq!(plain, "цена 2**3 и _подчеркивание_");
        assert!(entities.is_empty());
    }

    #[test]
    fn validate_rejects_paths_outside_tdlib_cache() {
        let err = validate_tdlib_file(r"C:\Windows\System32\cmd.exe").unwrap_err();
        assert!(err.contains("outside") || err.contains("unavailable"));
    }
}
