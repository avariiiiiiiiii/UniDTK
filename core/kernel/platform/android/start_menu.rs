//! Android app & shortcut provider for desktop folders (peer of `start_menu.rs`).
//!
//! Exposes the exact `start_menu` contract to `ipc.rs` and `desk_layout.rs` so UniDTK's
//! existing desktop folders and shortcut picker natively list, iconify, and launch installed
//! Android apps through `unidtk_api::android_bridge`.

use base64::Engine;
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ShortcutDraft {
    pub name: String,
    pub target: String,
    pub args: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon: String,
}

/// Pixels of an icon, BGRA top-down with straight alpha, base64 (matches Windows contract).
#[derive(Serialize, Clone, Debug)]
pub struct IconPixels {
    pub width: u32,
    pub height: u32,
    pub bgra: String,
}

pub fn is_url(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else {
        return false;
    };
    scheme.len() > 1
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

pub fn is_packaged_app(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with('/')
        && !is_url(target)
        && target.contains('/')
}

fn parse_apps_json(raw: &str) -> Vec<(String, String, String)> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_string();
            let component = item.get("component")?.as_str()?.to_string();
            let package = item
                .get("packageName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Some((name, component, package))
        })
        .collect()
}

pub fn start_menu() -> Result<Vec<ShortcutDraft>, String> {
    let Some(bridge) = unidtk_api::android_bridge::platform() else {
        return Ok(Vec::new());
    };
    let apps = parse_apps_json(&bridge.list_apps_json());
    Ok(apps
        .into_iter()
        .map(|(name, component, _pkg)| ShortcutDraft {
            name,
            target: component,
            args: String::new(),
            kind: "app".into(),
            icon: String::new(),
        })
        .collect())
}

pub fn describe(target: String) -> Result<ShortcutDraft, String> {
    let trimmed = target.trim().to_string();
    if trimmed.is_empty() {
        return Err("empty shortcut target".into());
    }
    if is_url(&trimmed) {
        let rest = trimmed.split_once("://").map(|(_, r)| r).unwrap_or(&trimmed);
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let name = host.strip_prefix("www.").unwrap_or(host).to_string();
        return Ok(ShortcutDraft {
            name: if name.is_empty() { trimmed.clone() } else { name },
            target: trimmed,
            args: String::new(),
            kind: "url".into(),
            icon: String::new(),
        });
    }
    if let Some(bridge) = unidtk_api::android_bridge::platform() {
        for (name, component, pkg) in parse_apps_json(&bridge.list_apps_json()) {
            if component == trimmed || pkg == trimmed {
                return Ok(ShortcutDraft {
                    name,
                    target: component,
                    args: String::new(),
                    kind: "app".into(),
                    icon: String::new(),
                });
            }
        }
    }
    let path = std::path::Path::new(&trimmed);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| trimmed.clone());
    let kind = if path.is_dir() { "folder" } else { "file" };
    Ok(ShortcutDraft {
        name,
        target: trimmed,
        args: String::new(),
        kind: kind.into(),
        icon: String::new(),
    })
}

pub fn missing(targets: &[String]) -> Vec<bool> {
    let installed: std::collections::HashSet<String> = unidtk_api::android_bridge::platform()
        .map(|bridge| {
            parse_apps_json(&bridge.list_apps_json())
                .into_iter()
                .flat_map(|(_, comp, pkg)| [comp, pkg])
                .collect()
        })
        .unwrap_or_default();

    targets
        .iter()
        .map(|t| {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return true;
            }
            if is_url(trimmed) {
                return false;
            }
            if trimmed.starts_with('/') {
                return !std::path::Path::new(trimmed).exists();
            }
            if installed.is_empty() {
                return false;
            }
            !installed.contains(trimmed)
        })
        .collect()
}

pub fn launch(target: &str, _args: &str) -> Result<(), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("empty target".into());
    }
    let Some(bridge) = unidtk_api::android_bridge::platform() else {
        return Err("Android platform bridge not initialized".into());
    };
    if trimmed.starts_with('/') {
        if bridge.open_file_external(trimmed) {
            return Ok(());
        }
        return Err(format!("could not open file: {trimmed}"));
    }
    if bridge.launch_app(trimmed) {
        return Ok(());
    }
    Err(format!("could not launch app: {trimmed}"))
}

pub fn icon(
    target: String,
    _icon_hint: Option<String>,
    size: u32,
) -> Result<Option<IconPixels>, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || is_url(trimmed) {
        return Ok(None);
    }
    let Some(bridge) = unidtk_api::android_bridge::platform() else {
        return Ok(None);
    };
    let size = size.clamp(16, 256);
    let Some(bytes) = bridge.app_icon_rgba(trimmed, size) else {
        return Ok(None);
    };
    if bytes.len() < 8 {
        return Ok(None);
    }
    let width = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let height = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width == 0 || height == 0 || bytes.len() != 8 + expected {
        return Ok(None);
    }
    // `UniDtkBridge.getAppIconRgba` returns RGBA; desktop folder icon protocol expects BGRA.
    let mut bgra = bytes[8..].to_vec();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bgra);
    Ok(Some(IconPixels {
        width,
        height,
        bgra: encoded,
    }))
}

pub fn migrate_copied_shortcuts(_db: &crate::unidtk_db::UniDtkDatabase) -> Result<usize, String> {
    Ok(0)
}

pub fn repair_msi_shortcuts(_db: &crate::unidtk_db::UniDtkDatabase) -> Result<usize, String> {
    Ok(0)
}
