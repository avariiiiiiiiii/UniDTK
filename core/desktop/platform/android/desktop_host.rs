//! Android platform host adapter for `unidtk-shell` (peer of `desktop_host.rs`).
//!
//! Exposes the same surface that `shell.rs`, `inspector.rs`, `widget.rs`, and `supervisor.rs`
//! call on Windows, backed by Android logcat, `/dev/urandom`, `/proc/self/statm`, live Rune
//! surface metrics, and `unidtk_api::android_bridge`.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use serde_json::{json, Value};
use crate::desk::Placement;

/// Android `singleTask` launcher enforces single instance; this guard is a no-op handle.
pub struct NamedMutexGuard;

pub fn acquire_single_instance() -> Result<NamedMutexGuard, String> {
    Ok(NamedMutexGuard)
}

pub fn acquire_named_mutex(_name: &str) -> Result<NamedMutexGuard, String> {
    Ok(NamedMutexGuard)
}

/// Cryptographically random 64-char hex token from `/dev/urandom`.
pub fn random_token() -> Result<String, String> {
    use std::io::Read;
    let mut buf = [0u8; 32];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("open /dev/urandom: {e}"))?;
    file.read_exact(&mut buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    let mut out = String::with_capacity(64);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

pub fn write_private_file_atomic(path: &std::path::Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all: {e}"))?;
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, contents).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {}: {e}", path.display())
    })
}

pub fn write_private_file_fast(path: &std::path::Path, contents: &[u8]) -> Result<(), String> {
    write_private_file_atomic(path, contents)
}

pub fn write_private_token(path: &std::path::Path, token: &str) -> Result<(), String> {
    write_private_file_atomic(path, token.as_bytes())
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Logs a diagnostic note to Android logcat (`UniDTK`) and the kernel log store.
pub fn note(line: &str) {
    #[cfg(target_os = "android")]
    {
        extern "C" {
            fn __android_log_write(
                prio: std::ffi::c_int,
                tag: *const std::ffi::c_char,
                text: *const std::ffi::c_char,
            ) -> std::ffi::c_int;
        }
        const ANDROID_LOG_INFO: std::ffi::c_int = 4;
        if let (Ok(tag), Ok(msg)) = (
            std::ffi::CString::new("UniDTK"),
            std::ffi::CString::new(line),
        ) {
            unsafe {
                __android_log_write(ANDROID_LOG_INFO, tag.as_ptr(), msg.as_ptr());
            }
        }
    }
    unidtk_api::log(format!("desktop: {line}"));
}

pub fn host_description() -> String {
    "Android RuneActivity (Vulkan)".into()
}

pub fn ensure_dpi_awareness() {}

// Live display metrics pushed from `host_android.rs` whenever Rune reports surface size/scale.
static PHYS_W: AtomicI32 = AtomicI32::new(3000);
static PHYS_H: AtomicI32 = AtomicI32::new(2120);
static SCALE_BITS: AtomicU64 = AtomicU64::new(0x4005_0000_0000_0000); // 2.625f64
static SURFACE_ATTACHED: AtomicBool = AtomicBool::new(false);

pub fn set_android_metrics(phys_w: i32, phys_h: i32, scale: f64) {
    if phys_w > 0 && phys_h > 0 {
        PHYS_W.store(phys_w, Ordering::Release);
        PHYS_H.store(phys_h, Ordering::Release);
    }
    if scale.is_finite() && scale > 0.0 {
        SCALE_BITS.store(scale.to_bits(), Ordering::Release);
    }
}

pub fn set_android_attached(attached: bool) {
    SURFACE_ATTACHED.store(attached, Ordering::Release);
}

pub fn primary_size() -> (i32, i32) {
    (
        PHYS_W.load(Ordering::Acquire).max(320),
        PHYS_H.load(Ordering::Acquire).max(200),
    )
}

pub fn choose_color(_initial: [u8; 3]) -> Option<[u8; 3]> {
    // Android uses inline theme color editing; no Win32 modal color dialog.
    None
}

static ONLINE: AtomicBool = AtomicBool::new(true);

pub fn refresh_online_async() {
    std::thread::spawn(|| {
        if let Some(bridge) = unidtk_api::android_bridge::platform() {
            let raw = bridge.get_network_json();
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(connected) = v.get("connected").and_then(Value::as_bool) {
                    ONLINE.store(connected, Ordering::Release);
                }
            }
        }
    });
}

pub fn is_online() -> bool {
    ONLINE.load(Ordering::Acquire)
}

pub fn system_scale() -> f64 {
    let s = f64::from_bits(SCALE_BITS.load(Ordering::Acquire));
    if s.is_finite() && s > 0.0 { s } else { 2.0 }
}

pub fn primary_scale() -> f64 {
    system_scale()
}

pub fn window_scale(_hwnd: isize) -> f64 {
    system_scale()
}

pub fn sync_window_bounds(_hwnd: isize) -> Result<((i32, i32), bool), String> {
    Ok((primary_size(), false))
}

pub fn window_is_attached(_hwnd: isize) -> bool {
    SURFACE_ATTACHED.load(Ordering::Acquire)
}

pub fn can_report_visibility(_hwnd: isize, _frame: Placement) -> bool {
    SURFACE_ATTACHED.load(Ordering::Acquire)
}

pub fn enable_widget_input(_hwnd: isize) -> Result<(), String> {
    Ok(())
}

pub fn window_png(_hwnd: isize) -> Result<(u32, u32, Vec<u8>), String> {
    Err("window_png is Windows-only; use Rune GPU readback or udtk shot -android".into())
}

pub fn click(_hwnd: isize, _x: i32, _y: i32) -> Result<(), String> {
    Err("Win32 click unavailable on Android; use adb input or Rune inspector".into())
}

pub fn drag(_hwnd: isize, _from: (i32, i32), _to: (i32, i32), _steps: u32) -> Result<(), String> {
    Err("Win32 drag unavailable on Android; use adb input or Rune inspector".into())
}

/// Encodes straight RGBA8 pixels (`width x height`) as PNG bytes without blocking UI.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "PNG dimensions overflow".to_string())?;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA buffer length {} does not match {}x{}x4",
            rgba.len(),
            width,
            height
        ));
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(bytes)
}

pub fn process_handles() -> (u32, u32, u32) {
    (0, 0, 0)
}

/// Returns `(cpu_ms, working_set_bytes, private_bytes)` from `/proc/self/statm`.
pub fn process_usage() -> (u64, u64, u64) {
    let page_size: u64 = 4096;
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return (0, 0, 0);
    };
    let mut parts = statm.split_whitespace();
    let _size = parts.next();
    let rss_pages = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let shared_pages = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let rss = rss_pages.saturating_mul(page_size);
    let private = rss_pages.saturating_sub(shared_pages).saturating_mul(page_size);
    (0, rss, private)
}

pub fn set_hit_region(_hwnd: isize, _rects: &[[i32; 4]]) -> Result<(), String> {
    // Full-screen Android launcher SurfaceView handles all touch events directly.
    Ok(())
}

pub fn takes_point(_hwnd: isize, _x: i32, _y: i32) -> Value {
    json!({ "inside": true })
}
