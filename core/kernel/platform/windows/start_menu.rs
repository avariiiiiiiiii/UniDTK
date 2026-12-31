//! Shortcut sources for desktop folders: the Start menu, the icon Windows shows
//! for a target, and what a pasted/picked/dropped path or link points at.
//!
//! COM (`IShellLinkW`, `IShellItemImageFactory`) runs on a dedicated worker
//! thread with its own apartment, never on the Tauri UI thread (r[kernel.no-blocking-main-thread]).
//! A shortcut stores the real program, file, folder or URL — `.lnk` files are
//! only read, never copied.

use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ShortcutDraft {
    pub name: String,
    pub target: String,
    pub args: String,
    pub kind: String,
    /// Optional explicit icon source (`path` or `path,index`) extracted from `.url` / `.lnk`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
}

/// Pixels of an icon, BGRA top-down with straight alpha, base64.
#[derive(Serialize, Clone, Debug)]
pub struct IconPixels {
    pub width: u32,
    pub height: u32,
    pub bgra: String,
}

/// Run `job` on a fresh STA thread. COM objects never cross threads here.
fn with_com<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    std::thread::Builder::new()
        .name("shell-com".into())
        .spawn(move || {
            use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
            let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let out = job();
            if init.is_ok() {
                unsafe { CoUninitialize() };
            }
            out
        })
        .map_err(|e| format!("shell worker: {e}"))?
        .join()
        .map_err(|_| "shell worker panicked".to_string())
}

/// URL-like: a scheme followed by `:` (`https://`, `steam://`, `mailto:`), but
/// not a drive letter (`C:\`).
pub fn is_url(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else { return false };
    scheme.len() > 1
        && scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// A link's name: its host without `www.` (the page title is out of reach —
/// the kernel has no HTTP client and the user renames when needed).
fn name_from_url(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() { url.to_string() } else { host.to_string() }
}

fn file_stem(path: &Path) -> String {
    path.file_stem()
        .or_else(|| path.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Expands Windows `%VAR%` environment placeholders in icon/shortcut paths.
fn expand_env_vars(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty() {
                if let Ok(val) = std::env::var(name) {
                    out.push_str(&val);
                } else {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push('%');
            rest = after;
            break;
        }
    }
    out.push_str(rest);
    out
}

fn format_icon_location(path: &str, index: i32) -> String {
    let clean = expand_env_vars(path.trim().trim_matches('"').trim());
    if clean.is_empty() {
        return String::new();
    }
    if index == 0 {
        clean
    } else {
        format!("{clean},{index}")
    }
}

/// Parses `URL=`, `IconFile=`, and `IconIndex=` from an Internet Shortcut (`.url`, INI file).
fn parse_url_text(text: &str) -> Option<(String, String)> {
    let mut url = None;
    let mut icon_file = None;
    let mut icon_index: i32 = 0;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("URL") && !val.is_empty() {
            url = Some(val.to_string());
        } else if key.eq_ignore_ascii_case("IconFile") && !val.is_empty() {
            icon_file = Some(val.to_string());
        } else if key.eq_ignore_ascii_case("IconIndex") {
            if let Ok(idx) = val.parse::<i32>() {
                icon_index = idx;
            }
        }
    }
    let url = url?;
    let icon = icon_file
        .map(|f| format_icon_location(&f, icon_index))
        .unwrap_or_default();
    Some((url, icon))
}

fn read_url_file(path: &Path) -> Option<(String, String)> {
    let bytes = std::fs::read(path).ok()?;
    parse_url_text(&String::from_utf8_lossy(&bytes))
}

/// Returns `true` when `path` points into Windows Installer's private icon-stub
/// cache (`C:\Windows\Installer\{PRODUCT-GUID}\*.exe`), which MSI advertised
/// shortcuts return from `IShellLinkW::GetPath` even though those files are
/// icon resource containers and fail `ShellExecuteW` with `SE_ERR_ACCESSDENIED` (5).
fn is_msi_installer_stub(path: &str) -> bool {
    let norm = path.trim().replace('/', "\\").to_ascii_lowercase();
    let Some(pos) = norm.find("\\windows\\installer\\{") else {
        return false;
    };
    norm[pos + "\\windows\\installer\\{".len()..].contains("}\\")
}

/// Extracts the `{GUID}` product code from a `C:\Windows\Installer\{GUID}\...` path.
fn msi_product_code_from_stub(path: &str) -> Option<String> {
    let norm = path.trim().replace('/', "\\");
    let lower = norm.to_ascii_lowercase();
    let pos = lower.find("\\windows\\installer\\{")?;
    let start = pos + "\\windows\\installer\\".len();
    let rest = &norm[start..];
    let end = rest.find('}')?;
    let guid = &rest[..=end];
    (guid.len() == 38).then(|| guid.to_string())
}

/// Resolves an MSI advertised `.lnk` shortcut via `msi.dll` (`MsiGetShortcutTargetW` +
/// `MsiGetComponentPathW`), loaded lazily so `msi.dll` is not in the PE import table.
fn resolve_msi_shortcut(path: &Path) -> Option<(String, String)> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type MsiGetShortcutTargetFn =
        unsafe extern "system" fn(*const u16, *mut u16, *mut u16, *mut u16) -> u32;
    type MsiGetComponentPathFn =
        unsafe extern "system" fn(*const u16, *const u16, *mut u16, *mut u32) -> i32;

    struct MsiApi {
        get_shortcut_target: MsiGetShortcutTargetFn,
        get_component_path: MsiGetComponentPathFn,
    }

    static MSI: OnceLock<Option<MsiApi>> = OnceLock::new();
    let api = MSI
        .get_or_init(|| unsafe {
            let module = LoadLibraryW(w!("msi.dll")).ok()?;
            let target_sym = GetProcAddress(module, s!("MsiGetShortcutTargetW"))?;
            let path_sym = GetProcAddress(module, s!("MsiGetComponentPathW"))?;
            Some(MsiApi {
                get_shortcut_target: std::mem::transmute::<_, MsiGetShortcutTargetFn>(target_sym),
                get_component_path: std::mem::transmute::<_, MsiGetComponentPathFn>(path_sym),
            })
        })
        .as_ref()?;

    let mut wide_lnk: Vec<u16> = OsStr::new(path.as_os_str()).encode_wide().collect();
    wide_lnk.push(0);
    let mut product = [0u16; 39];
    let mut feature = [0u16; 39];
    let mut component = [0u16; 39];
    // SAFETY: valid null-terminated UTF-16 input and MSI-sized 39-wchar output buffers.
    let rc = unsafe {
        (api.get_shortcut_target)(
            wide_lnk.as_ptr(),
            product.as_mut_ptr(),
            feature.as_mut_ptr(),
            component.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return None;
    }
    let prod_len = product.iter().position(|&c| c == 0).unwrap_or(product.len());
    let prod_str = String::from_utf16_lossy(&product[..prod_len]);
    let comp_len = component.iter().position(|&c| c == 0).unwrap_or(component.len());
    if prod_str.is_empty() || comp_len == 0 {
        return None;
    }

    let mut out = vec![0u16; 1024];
    let mut out_len = out.len() as u32;
    // SAFETY: `product` and `component` are null-terminated; `out_len` matches `out.len()`.
    let state = unsafe {
        (api.get_component_path)(
            product.as_ptr(),
            component.as_ptr(),
            out.as_mut_ptr(),
            &mut out_len,
        )
    };
    // INSTALLSTATE_LOCAL (3) or INSTALLSTATE_SOURCE (4).
    if state != 3 && state != 4 {
        return None;
    }
    let end = out.iter().position(|&c| c == 0).unwrap_or(out_len as usize).min(out.len());
    let resolved = String::from_utf16_lossy(&out[..end]);
    if resolved.is_empty() || !Path::new(&resolved).exists() {
        return None;
    }
    Some((prod_str, resolved))
}

/// Resolves a broken `C:\Windows\Installer\{GUID}\*.exe` stub back to its real executable
/// by inspecting Start Menu / Desktop `.lnk` files for the same MSI product code.
fn resolve_msi_stub_target(stub_path: &str) -> Option<String> {
    let wanted_prod = msi_product_code_from_stub(stub_path)?;
    let stub_lower = stub_path.trim().replace('/', "\\").to_ascii_lowercase();
    use windows::Win32::UI::Shell::{
        FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_PublicDesktop,
    };
    let mut files = Vec::new();
    for id in [
        &FOLDERID_CommonPrograms,
        &FOLDERID_Programs,
        &FOLDERID_Desktop,
        &FOLDERID_PublicDesktop,
    ] {
        if let Some(dir) = known_folder(id) {
            collect_shortcuts(&dir, &mut files);
        }
    }
    let mut fallback_same_product = None;
    for lnk in files {
        if !lnk.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
            continue;
        }
        let Some((prod, real_exe)) = resolve_msi_shortcut(&lnk) else {
            continue;
        };
        if !prod.eq_ignore_ascii_case(&wanted_prod) {
            continue;
        }
        if fallback_same_product.is_none() {
            fallback_same_product = Some(real_exe.clone());
        }
        // Prefer an exact icon-stub match if a single MSI product installs multiple apps.
        if let Ok((_, _, icon)) = resolve_lnk(&lnk) {
            let (icon_file, _) = split_icon_location(&icon);
            if icon_file.replace('/', "\\").eq_ignore_ascii_case(&stub_lower) {
                return Some(real_exe);
            }
        }
    }
    fallback_same_product
}

/// Target path, arguments, and optional explicit icon location of a `.lnk`. Must run inside [`with_com`].
/// Advertised MSI installer shortcuts (`MsiGetShortcutTargetW`) are resolved to their real
/// component executable (falling back to the `.lnk` itself rather than the non-runnable
/// `C:\Windows\Installer\{GUID}\*Icon.exe` stub).
fn resolve_lnk(path: &Path) -> Result<(String, String, String), String> {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let msi_target = resolve_msi_shortcut(path).map(|(_, exe)| exe);

    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("ShellLink: {e}"))?;
        let file: IPersistFile = link.cast().map_err(|e| format!("IPersistFile: {e}"))?;
        file.Load(&HSTRING::from(path.as_os_str()), STGM_READ)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        let mut target = vec![0u16; 1024];
        let _ = link.GetPath(&mut target, std::ptr::null_mut(), 0);
        let mut args = vec![0u16; 2048];
        let _ = link.GetArguments(&mut args);
        let mut icon_buf = vec![0u16; 1024];
        let mut icon_idx = 0i32;
        let _ = link.GetIconLocation(&mut icon_buf, &mut icon_idx);
        let utf16 = |buf: &[u16]| {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        };
        let mut icon = format_icon_location(&utf16(&icon_buf), icon_idx);
        let raw_target = utf16(&target);
        let args_str = utf16(&args);
        if let Some(real_exe) = msi_target {
            if icon.is_empty() && is_msi_installer_stub(&raw_target) {
                icon = raw_target;
            }
            return Ok((real_exe, args_str, icon));
        }
        if raw_target.is_empty() || is_msi_installer_stub(&raw_target) {
            if icon.is_empty() && is_msi_installer_stub(&raw_target) {
                icon = raw_target;
            }
            return Ok((path.display().to_string(), args_str, icon));
        }
        Ok((raw_target, args_str, icon))
    }
}

/// What a path or link points at, named and typed. Must run inside [`with_com`].
fn describe_in_com(raw: &str) -> Result<ShortcutDraft, String> {
    let text = raw.trim().trim_matches('"').trim();
    if text.is_empty() {
        return Err("пусто".into());
    }
    let url = if text.starts_with("www.") { format!("https://{text}") } else { text.to_string() };
    if is_url(&url) && !url.starts_with("file:") {
        return Ok(ShortcutDraft {
            name: name_from_url(&url),
            target: url,
            args: String::new(),
            kind: "url".into(),
            icon: String::new(),
        });
    }
    let path = PathBuf::from(text);
    if !path.exists() {
        return Err(format!("не найдено: {text}"));
    }
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext == "lnk" {
        let (target, args, icon) = resolve_lnk(&path)?;
        let kind = if Path::new(&target).is_dir() { "folder" } else { "file" };
        return Ok(ShortcutDraft { name: file_stem(&path), target, args, kind: kind.into(), icon });
    }
    if ext == "url" {
        if let Some((target, icon)) = read_url_file(&path) {
            return Ok(ShortcutDraft {
                name: file_stem(&path),
                target,
                args: String::new(),
                kind: "url".into(),
                icon,
            });
        }
    }
    let kind = if path.is_dir() { "folder" } else { "file" };
    // A drive root has no stem: keep "C:\" as its name.
    let name = if path.parent().is_none() { text.to_string() } else { file_stem(&path) };
    Ok(ShortcutDraft {
        name,
        target: path.display().to_string(),
        args: String::new(),
        kind: kind.into(),
        icon: String::new(),
    })
}

pub fn describe(target: String) -> Result<ShortcutDraft, String> {
    with_com(move || describe_in_com(&target))?
}

/// Which targets are gone from disk. URLs are never "missing".
pub fn missing(targets: &[String]) -> Vec<bool> {
    targets
        .iter()
        .map(|t| !t.is_empty() && !is_url(t) && !Path::new(t).exists())
        .collect()
}

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = raw.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(raw.0 as *const _));
        path
    }
}

fn collect_shortcuts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_shortcuts(&path, out);
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk") || e.eq_ignore_ascii_case("url"))
        {
            out.push(path);
        }
    }
}

/// Uninstallers, help and readme links are Start menu clutter, not programs.
fn is_clutter(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["uninstall", "удал", "readme", "help", "справка", "documentation", "license", "лиценз"]
        .iter()
        .any(|w| lower.contains(w))
}

/// Store (packaged) apps have no `.lnk`: they live only in the shell's
/// `AppsFolder`, addressed by their AUMID (`Microsoft.WindowsCalculator_…!App`).
/// Desktop programs in that folder are skipped — the `.lnk` walk has them.
/// Must run inside [`with_com`].
fn packaged_apps() -> Vec<ShortcutDraft> {
    use windows::core::w;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        IEnumShellItems, IShellItem, SHCreateItemFromParsingName, BHID_EnumItems, SIGDN_NORMALDISPLAY,
        SIGDN_PARENTRELATIVEPARSING,
    };

    let mut apps = Vec::new();
    unsafe {
        let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(w!("shell:AppsFolder"), None) else {
            return apps;
        };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else {
            return apps;
        };
        let text = |item: &IShellItem, sigdn| -> Option<String> {
            let raw = item.GetDisplayName(sigdn).ok()?;
            let value = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as *const _));
            value
        };
        loop {
            let mut slot = [None];
            let mut fetched = 0u32;
            if items.Next(&mut slot, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = slot[0].take() else { break };
            let (Some(name), Some(aumid)) = (text(&item, SIGDN_NORMALDISPLAY), text(&item, SIGDN_PARENTRELATIVEPARSING)) else {
                continue;
            };
            if is_packaged_aumid(&aumid) {
                apps.push(ShortcutDraft {
                    name,
                    target: format!("{APPS_FOLDER}{aumid}"),
                    args: String::new(),
                    kind: "app".into(),
                    icon: String::new(),
                });
            }
        }
    }
    apps
}

const APPS_FOLDER: &str = "shell:AppsFolder\\";

/// `Family_publisherid!AppId` — not a path, not a URL.
fn is_packaged_aumid(parsing_name: &str) -> bool {
    parsing_name.contains('!') && !parsing_name.contains('\\') && !parsing_name.contains("://")
}

/// A packaged app shortcut (`shell:AppsFolder\<AUMID>`): launched and drawn
/// by the shell itself, never "missing" on disk.
pub fn is_packaged_app(target: &str) -> bool {
    // `get` answers None when the cut falls inside a multi-byte character
    // (a Cyrillic path), where slicing with [..n] would panic.
    target
        .get(..APPS_FOLDER.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(APPS_FOLDER))
        && target.len() > APPS_FOLDER.len()
}

/// Programs of the Start menu (all users and the current one) and Store apps, by name.
pub fn start_menu() -> Result<Vec<ShortcutDraft>, String> {
    with_com(|| {
        use windows::Win32::UI::Shell::{FOLDERID_CommonPrograms, FOLDERID_Programs};
        let mut files = Vec::new();
        for id in [&FOLDERID_CommonPrograms, &FOLDERID_Programs] {
            if let Some(dir) = known_folder(id) {
                collect_shortcuts(&dir, &mut files);
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut apps: Vec<ShortcutDraft> = files
            .iter()
            .filter(|p| !is_clutter(&file_stem(p)))
            .filter_map(|p| describe_in_com(&p.display().to_string()).ok())
            .chain(packaged_apps())
            .filter(|d| seen.insert(d.name.to_lowercase()))
            .collect();
        apps.sort_by_key(|d| d.name.to_lowercase());
        apps
    })
}

/// Launch a shortcut the way Explorer does: files, programs with arguments,
/// `.lnk`, and any registered URL scheme (`steam://`, `https://`).
pub fn launch(target: &str, args: &str) -> Result<(), String> {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let effective_target = if is_msi_installer_stub(target) {
        let stub = target.to_string();
        with_com(move || resolve_msi_stub_target(&stub))
            .ok()
            .flatten()
            .unwrap_or_else(|| target.to_string())
    } else {
        target.to_string()
    };

    let file = HSTRING::from(effective_target.as_str());
    let params = HSTRING::from(args);
    let dir = Path::new(effective_target.as_str())
        .parent()
        .filter(|_| !is_url(effective_target.as_str()))
        .map(|p| HSTRING::from(p.as_os_str()));
    let rc = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &file,
            if args.is_empty() { PCWSTR::null() } else { PCWSTR(params.as_ptr()) },
            dir.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()),
            SW_SHOWNORMAL,
        )
    };
    if rc.0 as isize <= 32 {
        return Err(format!("не удалось открыть {effective_target} (код {})", rc.0 as isize));
    }
    Ok(())
}

// ─── Icons ──────────────────────────────────────────────────────────────────

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(BASE64[(n >> 18) as usize & 63] as char);
        out.push(BASE64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { BASE64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { BASE64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Cache file of one icon: the key covers the resolved source, its last change and the
/// size, so an updated program gets a fresh icon.
fn icon_cache_path(source: &str, size: u32) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.to_lowercase().hash(&mut hasher);
    size.hash(&mut hasher);
    let (file_part, _) = split_icon_location(source);
    if let Ok(modified) = std::fs::metadata(file_part).and_then(|m| m.modified()) {
        modified.hash(&mut hasher);
    }
    unidtk_api::paths::cache_dir().join("icons").join(format!("{:016x}.bgra", hasher.finish()))
}

fn favicon_cache_paths(host: &str, size: u32) -> (PathBuf, PathBuf) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "favicon-v1".hash(&mut hasher);
    host.to_ascii_lowercase().hash(&mut hasher);
    size.hash(&mut hasher);
    let dir = unidtk_api::paths::cache_dir().join("icons");
    let id = format!("fav_{:016x}", hasher.finish());
    (dir.join(format!("{id}.bgra")), dir.join(format!("{id}.miss")))
}

/// Splits `"C:\foo\bar.dll,-101"` into `("C:\foo\bar.dll", -101)`. Leaves paths containing commas
/// intact unless the suffix after the last comma parses as an `i32`.
fn split_icon_location(raw: &str) -> (&str, i32) {
    let trimmed = raw.trim().trim_matches('"').trim();
    if let Some((path, idx_str)) = trimmed.rsplit_once(',') {
        if let Ok(idx) = idx_str.trim().parse::<i32>() {
            let p = path.trim().trim_matches('"').trim();
            if !p.is_empty() {
                return (p, idx);
            }
        }
    }
    (trimmed, 0)
}

/// Maps normalized `.url` target (lowercase) -> `IconFile[,IconIndex]` from Start Menu & Desktop,
/// built once per process so existing `steam://` / `com.epicgames.launcher://` shortcuts resolve
/// their real icons automatically without re-adding.
fn url_shortcut_icon_index() -> &'static std::collections::HashMap<String, String> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static INDEX: OnceLock<HashMap<String, String>> = OnceLock::new();
    INDEX.get_or_init(|| {
        use windows::Win32::UI::Shell::{
            FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_PublicDesktop,
        };
        let mut files = Vec::new();
        for id in [
            &FOLDERID_CommonPrograms,
            &FOLDERID_Programs,
            &FOLDERID_Desktop,
            &FOLDERID_PublicDesktop,
        ] {
            if let Some(dir) = known_folder(id) {
                collect_shortcuts(&dir, &mut files);
            }
        }
        let mut map = HashMap::new();
        for path in files {
            if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("url")) {
                continue;
            }
            if let Some((url, icon)) = read_url_file(&path) {
                if !icon.is_empty() {
                    map.entry(url.to_ascii_lowercase()).or_insert(icon);
                }
            }
        }
        map
    })
}

fn steam_appid_from_url(url: &str) -> Option<&str> {
    let lower = url.trim();
    let rest = lower
        .strip_prefix("steam://rungameid/")
        .or_else(|| lower.strip_prefix("steam://run/"))?;
    let id = rest.split(['/', '?', '#']).next()?.trim();
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then_some(id)
}

fn read_reg_string(root: windows::Win32::System::Registry::HKEY, subkey: &str, value: &str) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, KEY_READ, REG_EXPAND_SZ, REG_SZ,
        REG_VALUE_TYPE,
    };
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(root, &HSTRING::from(subkey), 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut bytes = 0u32;
        let query_ok = RegQueryValueExW(
            hkey,
            &HSTRING::from(value),
            None,
            Some(&mut kind),
            None,
            Some(&mut bytes),
        )
        .is_ok();
        let mut out = None;
        if query_ok && bytes >= 2 && (kind == REG_SZ || kind == REG_EXPAND_SZ) {
            let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
            if RegQueryValueExW(
                hkey,
                &HSTRING::from(value),
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut bytes),
            )
            .is_ok()
            {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
                if !s.is_empty() {
                    out = Some(expand_env_vars(&s));
                }
            }
        }
        let _ = RegCloseKey(hkey);
        out
    }
}

fn resolve_steam_icon(appid: &str) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    for (root, path) in [
        (HKEY_LOCAL_MACHINE, format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Steam App {appid}")),
        (HKEY_LOCAL_MACHINE, format!(r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Steam App {appid}")),
        (HKEY_CURRENT_USER, format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Steam App {appid}")),
    ] {
        if let Some(icon) = read_reg_string(root, &path, "DisplayIcon") {
            let (file, _) = split_icon_location(&icon);
            if Path::new(file).exists() {
                return Some(icon);
            }
        }
    }
    None
}

fn epic_app_token_from_url(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let idx = lower.find("com.epicgames.launcher://apps/")?;
    let tail = &url[idx + "com.epicgames.launcher://apps/".len()..];
    let seg = tail.split(['?', '#', '&']).next()?.trim();
    if seg.is_empty() {
        return None;
    }
    // Decode `%3A` / `%3a` namespace separators (`ns:item:AppName` -> `AppName`).
    let decoded = seg.replace("%3A", ":").replace("%3a", ":");
    let last = decoded.rsplit(':').next().unwrap_or(&decoded).trim();
    (!last.is_empty()).then(|| last.to_string())
}

fn resolve_epic_icon(url: &str) -> Option<String> {
    let token = epic_app_token_from_url(url)?;
    let manifests = PathBuf::from(std::env::var_os("ProgramData")?)
        .join("Epic")
        .join("EpicGamesLauncher")
        .join("Data")
        .join("Manifests");
    let entries = std::fs::read_dir(manifests).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("item")) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else { continue };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        let matches_app = [
            doc["AppName"].as_str(),
            doc["MainGameAppName"].as_str(),
            doc["CatalogItemId"].as_str(),
            doc["DisplayName"].as_str(),
        ]
        .into_iter()
        .flatten()
        .any(|field| field.eq_ignore_ascii_case(&token));
        if !matches_app {
            continue;
        }
        let Some(install) = doc["InstallLocation"].as_str() else { continue };
        let Some(exe) = doc["LaunchExecutable"].as_str() else { continue };
        let full = Path::new(install).join(exe);
        if full.exists() {
            return Some(full.display().to_string());
        }
    }
    None
}

/// Resolves an on-disk icon location for custom-protocol URLs (`steam://`, `com.epicgames.launcher://`,
/// etc.) using Start Menu / Desktop `.url` files, Steam Uninstall registry, and Epic manifests.
fn resolve_protocol_icon(target: &str) -> Option<String> {
    let key = target.trim().to_ascii_lowercase();
    if let Some(found) = url_shortcut_icon_index().get(&key) {
        let (file, _) = split_icon_location(found);
        if Path::new(file).exists() {
            return Some(found.clone());
        }
    }
    if let Some(appid) = steam_appid_from_url(&key) {
        if let Some(found) = resolve_steam_icon(appid) {
            return Some(found);
        }
    }
    if key.starts_with("com.epicgames.launcher://") {
        if let Some(found) = resolve_epic_icon(target) {
            return Some(found);
        }
    }
    None
}

/// Extracts a public hostname suitable for HTTPS favicon lookup; rejects localhost, raw IPs,
/// and single-label intranet names so private hosts are never queried over the internet.
fn public_favicon_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.starts_with('[') {
        return None;
    }
    let host = host_port.split(':').next()?.trim().to_ascii_lowercase();
    if host.is_empty()
        || !host.contains('.')
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.parse::<std::net::IpAddr>().is_ok()
        || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return None;
    }
    Some(host)
}

fn fetch_http_bytes(url: &str, max_bytes: usize) -> Option<Vec<u8>> {
    use windows::core::{w, HSTRING};
    use windows::Win32::Networking::WinInet::{
        HttpQueryInfoW, InternetCloseHandle, InternetOpenUrlW, InternetOpenW, InternetReadFile,
        InternetSetOptionW, HTTP_QUERY_FLAG_NUMBER, HTTP_QUERY_STATUS_CODE,
        INTERNET_FLAG_NO_CACHE_WRITE, INTERNET_FLAG_NO_COOKIES, INTERNET_FLAG_RELOAD,
        INTERNET_OPEN_TYPE_PRECONFIG, INTERNET_OPTION_CONNECT_TIMEOUT,
        INTERNET_OPTION_RECEIVE_TIMEOUT,
    };
    unsafe {
        let session = InternetOpenW(w!("UniDTK/1.0"), INTERNET_OPEN_TYPE_PRECONFIG.0, None, None, 0);
        if session.is_null() {
            return None;
        }
        let timeout_ms: u32 = 3000;
        let _ = InternetSetOptionW(
            Some(session),
            INTERNET_OPTION_CONNECT_TIMEOUT,
            Some(&timeout_ms as *const u32 as *const _),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = InternetSetOptionW(
            Some(session),
            INTERNET_OPTION_RECEIVE_TIMEOUT,
            Some(&timeout_ms as *const u32 as *const _),
            std::mem::size_of::<u32>() as u32,
        );
        let handle = InternetOpenUrlW(
            session,
            &HSTRING::from(url),
            None,
            INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE | INTERNET_FLAG_NO_COOKIES,
            0,
        );
        if handle.is_null() {
            let _ = InternetCloseHandle(session);
            return None;
        }
        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let status_ok = HttpQueryInfoW(
            handle,
            HTTP_QUERY_STATUS_CODE | HTTP_QUERY_FLAG_NUMBER,
            Some(&mut status as *mut u32 as *mut _),
            &mut status_len,
            None,
        )
        .is_ok()
            && (200..300).contains(&status);
        let mut out = Vec::new();
        if status_ok {
            let mut chunk = [0u8; 8192];
            loop {
                let mut read = 0u32;
                if InternetReadFile(handle, chunk.as_mut_ptr() as *mut _, chunk.len() as u32, &mut read).is_err()
                    || read == 0
                {
                    break;
                }
                if out.len() + read as usize > max_bytes {
                    out.clear();
                    break;
                }
                out.extend_from_slice(&chunk[..read as usize]);
            }
        }
        let _ = InternetCloseHandle(handle);
        let _ = InternetCloseHandle(session);
        (!out.is_empty()).then_some(out)
    }
}

/// Decodes a PNG buffer into straight-alpha BGRA pixels.
fn decode_png_to_bgra(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.width > 512 || info.height > 512 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..frame.buffer_size()];
    let (w, h) = (frame.width, frame.height);
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    match frame.color_type {
        png::ColorType::Rgba => {
            for px in raw.chunks_exact(4) {
                bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        png::ColorType::Rgb => {
            for px in raw.chunks_exact(3) {
                bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in raw.chunks_exact(2) {
                bgra.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in raw {
                bgra.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }
    (bgra.len() == (w * h * 4) as usize).then_some((w, h, bgra))
}

/// Extracts the largest PNG frame embedded inside a `.ico` buffer, if any.
fn extract_png_from_ico(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 6 || bytes[0..4] != [0, 0, 1, 0] {
        return None;
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count.min(32) {
        let off = 6 + i * 16;
        let entry = bytes.get(off..off + 16)?;
        let w = if entry[0] == 0 { 256 } else { entry[0] as u32 };
        let size = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        let img_off = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let slice = bytes.get(img_off..img_off.checked_add(size)?)?;
        if slice.starts_with(b"\x89PNG\r\n\x1a\n") {
            if best.is_none_or(|(bw, _)| w > bw) {
                best = Some((w, slice));
            }
        }
    }
    best.map(|(_, s)| s)
}

fn decode_favicon_bytes(bytes: &[u8], size: u32) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return decode_png_to_bgra(bytes);
    }
    if let Some(png_slice) = extract_png_from_ico(bytes) {
        if let Some(decoded) = decode_png_to_bgra(png_slice) {
            return Some(decoded);
        }
    }
    if bytes.len() >= 6 && bytes[0..4] == [0, 0, 1, 0] {
        let tmp = unidtk_api::paths::cache_dir()
            .join("icons")
            .join(format!("tmp_fav_{}_{:?}.ico", std::process::id(), std::thread::current().id()));
        if let Some(dir) = tmp.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::write(&tmp, bytes).is_ok() {
            let tmp_str = tmp.display().to_string();
            let extracted = with_com(move || extract_icon(&tmp_str, size)).ok().and_then(Result::ok);
            let _ = std::fs::remove_file(&tmp);
            return extracted;
        }
    }
    None
}

fn fetch_web_favicon(url: &str, size: u32) -> Option<(u32, u32, Vec<u8>)> {
    let host = public_favicon_host(url)?;
    let (cache_path, miss_path) = favicon_cache_paths(&host, size);
    if let Some(hit) = read_cached(&cache_path) {
        return Some(hit);
    }
    // Negative-cache misses for 24 h so offline or unreachable domains never stall.
    if let Ok(meta) = std::fs::metadata(&miss_path) {
        if let Ok(age) = meta.modified().and_then(|t| t.elapsed().map_err(|_| std::io::Error::other("clock"))) {
            if age < std::time::Duration::from_secs(24 * 60 * 60) {
                return None;
            }
        }
    }
    let candidates = [
        format!("https://www.google.com/s2/favicons?domain={host}&sz=64"),
        format!("https://{host}/favicon.ico"),
    ];
    for candidate in candidates {
        if let Some(bytes) = fetch_http_bytes(&candidate, 256 * 1024) {
            if let Some(decoded) = decode_favicon_bytes(&bytes, size) {
                let _ = std::fs::remove_file(&miss_path);
                write_cached(&cache_path, decoded.0, decoded.1, &decoded.2);
                return Some(decoded);
            }
        }
    }
    if let Some(dir) = miss_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&miss_path, b"0");
    None
}

/// Cache layout: width and height as u32 LE, then the BGRA pixels.
fn read_cached(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    let w = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?);
    let h = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let pixels = bytes.get(8..)?.to_vec();
    (pixels.len() == (w * h * 4) as usize).then_some((w, h, pixels))
}

fn write_cached(path: &Path, w: u32, h: u32, pixels: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut bytes = Vec::with_capacity(8 + pixels.len());
    bytes.extend_from_slice(&w.to_le_bytes());
    bytes.extend_from_slice(&h.to_le_bytes());
    bytes.extend_from_slice(pixels);
    let _ = std::fs::write(path, bytes);
}

/// Extracts an icon at a non-zero resource `index` (e.g. `shell32.dll,4` or `app.exe,-101`)
/// using `PrivateExtractIconsW` + GDI DIBits.
fn extract_indexed_icon(path: &str, index: i32, size: u32) -> Result<(u32, u32, Vec<u8>), String> {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, GetIconInfo, PrivateExtractIconsW, HICON, ICONINFO,
    };
    let mut wide = [0u16; 260];
    let units: Vec<u16> = path.encode_utf16().collect();
    if units.is_empty() || units.len() >= wide.len() {
        return Err(format!("indexed icon {path},{index}: path exceeds MAX_PATH"));
    }
    wide[..units.len()].copy_from_slice(&units);
    unsafe {
        let mut hicon = [HICON::default()];
        let mut icon_id = [0u32];
        let count = PrivateExtractIconsW(
            &wide,
            index,
            size as i32,
            size as i32,
            Some(&mut hicon),
            Some(icon_id.as_mut_ptr()),
            0,
        );
        if count == 0 || hicon[0].is_invalid() {
            return Err(format!("indexed icon {path},{index}: not found"));
        }
        let mut info = ICONINFO::default();
        let ok = GetIconInfo(hicon[0], &mut info).is_ok();
        let _ = DestroyIcon(hicon[0]);
        if !ok || info.hbmColor.is_invalid() {
            if !info.hbmColor.is_invalid() { let _ = DeleteObject(info.hbmColor); }
            if !info.hbmMask.is_invalid() { let _ = DeleteObject(info.hbmMask); }
            return Err(format!("indexed icon {path},{index}: no color bitmap"));
        }
        let mut bm = BITMAP::default();
        GetObjectW(info.hbmColor, std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        let (w, h) = (bm.bmWidth.max(0) as u32, bm.bmHeight.unsigned_abs());
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let dc = CreateCompatibleDC(None);
        let lines = GetDIBits(dc, info.hbmColor, 0, h, Some(pixels.as_mut_ptr() as *mut _), &mut header, DIB_RGB_COLORS);
        let has_alpha = pixels.chunks_exact(4).any(|px| px[3] != 0);
        if lines > 0 && !has_alpha && !info.hbmMask.is_invalid() {
            let mut mask = vec![0u8; (w * h * 4) as usize];
            if GetDIBits(dc, info.hbmMask, 0, h, Some(mask.as_mut_ptr() as *mut _), &mut header, DIB_RGB_COLORS) > 0 {
                for (px, m) in pixels.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    px[3] = if m[0] == 0 { 255 } else { 0 };
                }
            }
        }
        let _ = DeleteDC(dc);
        let _ = DeleteObject(info.hbmColor);
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask);
        }
        if lines == 0 || w == 0 {
            return Err(format!("indexed icon {path},{index}: no pixels"));
        }
        Ok((w, h, pixels))
    }
}

/// The icon Explorer draws for `target`. Must run inside [`with_com`].
fn extract_icon(target: &str, size: u32) -> Result<(u32, u32, Vec<u8>), String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };

    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(target), None)
            .map_err(|e| format!("shell item {target}: {e}"))?;
        let side = size as i32;
        let bitmap = factory
            .GetImage(SIZE { cx: side, cy: side }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
            .map_err(|e| format!("icon {target}: {e}"))?;
        let mut info = BITMAP::default();
        GetObjectW(bitmap, std::mem::size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as *mut _));
        let (w, h) = (info.bmWidth.max(0) as u32, info.bmHeight.unsigned_abs());
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                // Negative height: rows top-down, as canvas expects.
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let dc = CreateCompatibleDC(None);
        let lines = GetDIBits(dc, bitmap, 0, h, Some(pixels.as_mut_ptr() as *mut _), &mut header, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(bitmap);
        if lines == 0 || w == 0 {
            return Err(format!("icon {target}: no pixels"));
        }
        // The shell hands out premultiplied alpha; ImageData wants straight.
        for px in pixels.chunks_exact_mut(4) {
            let a = px[3] as u32;
            if a > 0 && a < 255 {
                for c in &mut px[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        Ok((w, h, pixels))
    }
}

fn extract_from_source(source: &str, size: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let (file, index) = split_icon_location(source);
    if index != 0 {
        if let Ok(hit) = extract_indexed_icon(file, index, size) {
            return Ok(hit);
        }
    }
    let owned = file.to_string();
    with_com(move || extract_icon(&owned, size))?
}

pub fn icon(target: String, icon_hint: Option<String>, size: u32) -> Result<Option<IconPixels>, String> {
    let size = size.clamp(16, 256);
    // 1. Explicit icon hint from `.url` (`IconFile=`) or `.lnk` (`GetIconLocation`).
    if let Some(hint) = icon_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_env_vars(hint);
        let (file, _) = split_icon_location(&expanded);
        if !file.is_empty() && Path::new(file).exists() {
            let cache = icon_cache_path(&expanded, size);
            let pixels = match read_cached(&cache) {
                Some(hit) => Some(hit),
                None => match extract_from_source(&expanded, size) {
                    Ok(fresh) => {
                        write_cached(&cache, fresh.0, fresh.1, &fresh.2);
                        Some(fresh)
                    }
                    Err(_) => None,
                },
            };
            if let Some((w, h, bgra)) = pixels {
                return Ok(Some(IconPixels { width: w, height: h, bgra: base64(&bgra) }));
            }
        }
    }

    if target.is_empty() {
        return Ok(None);
    }

    // 2. Packaged Store apps (`shell:AppsFolder\...`) and local paths (`.exe`, `.ico`, files, folders).
    let on_disk = !is_url(&target) && Path::new(&target).exists();
    if on_disk || is_packaged_app(&target) {
        let cache = icon_cache_path(&target, size);
        let (w, h, pixels) = match read_cached(&cache) {
            Some(hit) => hit,
            None => {
                let fresh = extract_from_source(&target, size)?;
                write_cached(&cache, fresh.0, fresh.1, &fresh.2);
                fresh
            }
        };
        return Ok(Some(IconPixels { width: w, height: h, bgra: base64(&pixels) }));
    }

    // 3. Custom-protocol URLs (`steam://`, `com.epicgames.launcher://`, etc.) via `.url` / registry / manifests.
    if is_url(&target) {
        if let Some(resolved) = resolve_protocol_icon(&target) {
            let cache = icon_cache_path(&resolved, size);
            let pixels = match read_cached(&cache) {
                Some(hit) => Some(hit),
                None => match extract_from_source(&resolved, size) {
                    Ok(fresh) => {
                        write_cached(&cache, fresh.0, fresh.1, &fresh.2);
                        Some(fresh)
                    }
                    Err(_) => None,
                },
            };
            if let Some((w, h, bgra)) = pixels {
                return Ok(Some(IconPixels { width: w, height: h, bgra: base64(&bgra) }));
            }
        }
        // 4. Public HTTP(S) website favicons, cached locally on disk.
        if let Some((w, h, bgra)) = fetch_web_favicon(&target, size) {
            return Ok(Some(IconPixels { width: w, height: h, bgra: base64(&bgra) }));
        }
    }

    Ok(None)
}

// ─── One-time move off copied `.lnk` files ──────────────────────────────────

/// Folders once stored copies of `.lnk`/`.url` files under
/// `%LOCALAPPDATA%\UniDTK\folders\<id>\shortcuts`. Point each such item at
/// what the copy points at; a copy whose target is gone stays as it is. The
/// copies are deleted only after the records holding the new targets are
/// saved. Returns how many items moved.
pub fn migrate_copied_shortcuts(db: &crate::unidtk_db::UniDtkDatabase) -> Result<usize, String> {
    let root = unidtk_api::paths::data_dir().join("folders");
    let prefix = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR).to_lowercase();
    let folders = db.list_folders()?;
    let copies: Vec<String> = folders
        .iter()
        .flat_map(|f| f.items.iter())
        .map(|it| it.target.clone())
        .filter(|t| t.to_lowercase().starts_with(&prefix))
        .filter(|t| {
            let lower = t.to_lowercase();
            lower.ends_with(".lnk") || lower.ends_with(".url")
        })
        .collect();
    if copies.is_empty() {
        return Ok(0);
    }
    let resolved: Vec<(String, ShortcutDraft)> = with_com(move || {
        copies
            .into_iter()
            .filter_map(|copy| {
                let draft = describe_in_com(&copy).ok()?;
                // A copy that resolves to itself (advertised or broken) has no
                // better target; one whose target is gone is left alone.
                let usable = draft.target != copy && (draft.kind == "url" || Path::new(&draft.target).exists());
                usable.then_some((copy, draft))
            })
            .collect()
    })?;
    let mut moved = Vec::new();
    for mut folder in folders {
        let mut changed = false;
        for item in &mut folder.items {
            if let Some((copy, draft)) = resolved.iter().find(|(copy, _)| copy == &item.target) {
                item.target = draft.target.clone();
                item.args = draft.args.clone();
                item.kind = draft.kind.clone();
                item.icon = draft.icon.clone();
                moved.push(copy.clone());
                changed = true;
            }
        }
        if changed {
            db.save_folder(&folder)?;
        }
    }
    for copy in &moved {
        let _ = std::fs::remove_file(copy);
    }
    Ok(moved.len())
}

/// Repairs previously saved folder shortcuts whose target accidentally landed on
/// a non-runnable `C:\Windows\Installer\{GUID}\*Icon.exe` MSI stub, replacing it
/// with the real installed component executable while preserving the icon hint.
pub fn repair_msi_shortcuts(db: &crate::unidtk_db::UniDtkDatabase) -> Result<usize, String> {
    let folders = db.list_folders()?;
    let stubs: Vec<String> = folders
        .iter()
        .flat_map(|f| f.items.iter())
        .map(|it| it.target.clone())
        .filter(|t| is_msi_installer_stub(t))
        .collect();
    if stubs.is_empty() {
        return Ok(0);
    }
    let resolved: Vec<(String, String)> = with_com(move || {
        stubs
            .into_iter()
            .filter_map(|stub| resolve_msi_stub_target(&stub).map(|real| (stub, real)))
            .collect()
    })?;
    if resolved.is_empty() {
        return Ok(0);
    }
    let mut fixed = 0usize;
    for mut folder in folders {
        let mut changed = false;
        for item in &mut folder.items {
            if let Some((stub, real)) = resolved.iter().find(|(s, _)| s == &item.target) {
                if item.icon.is_empty() {
                    item.icon = stub.clone();
                }
                item.target = real.clone();
                changed = true;
                fixed += 1;
            }
        }
        if changed {
            db.save_folder(&folder)?;
        }
    }
    Ok(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_app_check_survives_a_path_with_multibyte_characters() {
        // The cut at APPS_FOLDER.len() falls inside the Cyrillic letter.
        let target = format!("{}{}z", "x".repeat(APPS_FOLDER.len() - 1), "я");
        assert!(!is_packaged_app(&target));
        assert!(!is_packaged_app(""));
        assert!(is_packaged_app(&format!("{APPS_FOLDER}Some.App_123")));
    }

    #[test]
    fn url_detection_skips_drive_letters() {
        assert!(is_url("https://example.com"));
        assert!(is_url("steam://rungameid/1"));
        assert!(is_url("mailto:a@b.c"));
        assert!(!is_url(r"C:\Windows\notepad.exe"));
        assert!(!is_url("notes.txt"));
    }

    #[test]
    fn packaged_apps_are_recognised_by_aumid() {
        assert!(is_packaged_aumid("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(!is_packaged_aumid(r"C:\Program Files\App\app.exe"));
        assert!(!is_packaged_aumid("{6D809377-6AF0-444B-8957-A3773F02200E}\\app.exe"));
        assert!(is_packaged_app(r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(!is_packaged_app("shell:AppsFolder\\"));
        assert_eq!(missing(&[r"shell:AppsFolder\X_1!App".to_string()]), [false]);
    }

    #[test]
    fn link_names_come_from_the_host() {
        assert_eq!(name_from_url("https://www.youtube.com/watch?v=1"), "youtube.com");
        assert_eq!(name_from_url("https://user@git.example.org:8443/x"), "git.example.org");
        assert_eq!(name_from_url("steam://rungameid/1"), "rungameid");
    }

    #[test]
    fn www_text_becomes_an_https_link() {
        let draft = describe_in_com("www.example.com/page").unwrap();
        assert_eq!(draft.kind, "url");
        assert_eq!(draft.target, "https://www.example.com/page");
        assert_eq!(draft.name, "example.com");
    }

    #[test]
    fn plain_paths_are_typed_by_what_is_on_disk() {
        let dir = std::env::temp_dir().join(format!("unidtk_describe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, "x").unwrap();
        let url_file = dir.join("Fall Guys.url");
        std::fs::write(&url_file, "[InternetShortcut]\r\nURL=com.epicgames.launcher://apps/x\r\n").unwrap();

        let as_file = describe_in_com(&format!("\"{}\"", file.display())).unwrap();
        assert_eq!((as_file.name.as_str(), as_file.kind.as_str()), ("notes", "file"));
        let as_dir = describe_in_com(&dir.display().to_string()).unwrap();
        assert_eq!(as_dir.kind, "folder");
        let as_url = describe_in_com(&url_file.display().to_string()).unwrap();
        assert_eq!((as_url.name.as_str(), as_url.kind.as_str()), ("Fall Guys", "url"));
        assert_eq!(as_url.target, "com.epicgames.launcher://apps/x");
        assert!(describe_in_com(&dir.join("gone.exe").display().to_string()).is_err());

        assert_eq!(missing(&[file.display().to_string(), dir.join("gone").display().to_string(), "https://x".into()]), [false, true, false]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd, 0x00]), "//79AA==");
    }

    #[test]
    fn url_shortcut_parser_keeps_icon_file_and_index() {
        let ini = "[InternetShortcut]\r\nURL=steam://rungameid/3241660\r\nIconIndex=0\r\nIconFile=C:\\Program Files (x86)\\Steam\\steam\\games\\abc.ico\r\n";
        let (url, icon) = parse_url_text(ini).unwrap();
        assert_eq!(url, "steam://rungameid/3241660");
        assert_eq!(icon, r"C:\Program Files (x86)\Steam\steam\games\abc.ico");

        let ini_idx = "[InternetShortcut]\nurl=https://example.com\niconfile=\"C:\\Icons\\pack.dll\"\niconindex=3\n";
        let (url2, icon2) = parse_url_text(ini_idx).unwrap();
        assert_eq!(url2, "https://example.com");
        assert_eq!(icon2, r"C:\Icons\pack.dll,3");
        assert_eq!(split_icon_location(&icon2), (r"C:\Icons\pack.dll", 3));
        assert_eq!(split_icon_location(r"C:\Icons\a,b.ico"), (r"C:\Icons\a,b.ico", 0));
    }

    #[test]
    fn protocol_and_favicon_host_extractors_validate_inputs() {
        assert_eq!(steam_appid_from_url("steam://rungameid/3241660"), Some("3241660"));
        assert_eq!(steam_appid_from_url("steam://run/730"), Some("730"));
        assert_eq!(steam_appid_from_url("steam://open/main"), None);
        assert_eq!(
            epic_app_token_from_url("com.epicgames.launcher://apps/fn%3A4fe75b%3AFortnite?action=launch"),
            Some("Fortnite".into())
        );
        assert_eq!(public_favicon_host("https://chatgpt.com/c/123"), Some("chatgpt.com".into()));
        assert_eq!(public_favicon_host("http://127.0.0.1:8080/a"), None);
        assert_eq!(public_favicon_host("http://localhost:3000"), None);
        assert_eq!(public_favicon_host("https://intranet/home"), None);
        assert_eq!(public_favicon_host("steam://rungameid/1"), None);
    }

    #[test]
    fn msi_installer_stub_detection_and_guid_extraction() {
        let stub = r"C:\WINDOWS\Installer\{64F88056-AA7A-488E-B0F9-A31733228203}\LightcraftIcon.exe";
        assert!(is_msi_installer_stub(stub));
        assert_eq!(
            msi_product_code_from_stub(stub).as_deref(),
            Some("{64F88056-AA7A-488E-B0F9-A31733228203}")
        );
        assert!(!is_msi_installer_stub(r"C:\Program Files\LightCraft\lightcraft.exe"));
        assert!(!is_msi_installer_stub(r"C:\Windows\notepad.exe"));
        assert_eq!(msi_product_code_from_stub(r"C:\Windows\Installer\short.exe"), None);
    }
}
