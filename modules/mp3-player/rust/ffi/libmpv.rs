//! Minimal libmpv FFI bindings loaded lazily on first playback.
//!
//! Previously linked against `libmpv-2.dll` via `#[link(kind = "raw-dylib")]`,
//! which forced the Windows loader (and antivirus scanner) to map the 120 MB
//! DLL into `unidtk.exe` and `udtk.exe` before `main()` even ran. Loading the
//! 8 needed symbols on demand via `LoadLibraryExW` + `GetProcAddress` keeps
//! cold startup and idle memory free of libmpv until playback actually starts.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
use std::ptr;
use std::sync::OnceLock;

pub type mpv_handle = c_void;

pub const MPV_FORMAT_FLAG: c_int = 3;
/// Only used by the test-only `set_property_i64` helper.
#[cfg(test)]
pub const MPV_FORMAT_INT64: c_int = 4;
pub const MPV_FORMAT_DOUBLE: c_int = 5;

pub const MPV_ERROR_SUCCESS: c_int = 0;

#[derive(Clone, Copy)]
struct MpvApi {
    mpv_create: unsafe extern "C" fn() -> *mut mpv_handle,
    mpv_initialize: unsafe extern "C" fn(ctx: *mut mpv_handle) -> c_int,
    mpv_destroy: unsafe extern "C" fn(ctx: *mut mpv_handle),
    mpv_set_option_string:
        unsafe extern "C" fn(ctx: *mut mpv_handle, name: *const c_char, data: *const c_char) -> c_int,
    mpv_set_property: unsafe extern "C" fn(
        ctx: *mut mpv_handle,
        name: *const c_char,
        format: c_int,
        data: *mut c_void,
    ) -> c_int,
    mpv_set_property_string:
        unsafe extern "C" fn(ctx: *mut mpv_handle, name: *const c_char, data: *const c_char) -> c_int,
    mpv_get_property: unsafe extern "C" fn(
        ctx: *mut mpv_handle,
        name: *const c_char,
        format: c_int,
        data: *mut c_void,
    ) -> c_int,
    mpv_command: unsafe extern "C" fn(ctx: *mut mpv_handle, args: *const *const c_char) -> c_int,
}

static MPV_API: OnceLock<Result<MpvApi, String>> = OnceLock::new();

#[cfg(windows)]
fn resolve_symbol<T: Copy>(
    library: windows::Win32::Foundation::HMODULE,
    name: &[u8],
) -> Result<T, String> {
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::GetProcAddress;

    let proc = unsafe { GetProcAddress(library, PCSTR(name.as_ptr())) }.ok_or_else(|| {
        format!(
            "libmpv-2.dll symbol not found: {}",
            String::from_utf8_lossy(name).trim_end_matches('\0')
        )
    })?;
    Ok(unsafe { std::mem::transmute_copy(&proc) })
}

#[cfg(windows)]
fn load_mpv_api() -> Result<MpvApi, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::{
        LoadLibraryExW, LoadLibraryW, LOAD_WITH_ALTERED_SEARCH_PATH,
    };

    let library = if let Some(path) = unidtk_api::paths::resolve_binary("libmpv-2.dll") {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH) }
            .map_err(|e| format!("failed to load {}: {e}", path.display()))?
    } else {
        let wide: Vec<u16> = "libmpv-2.dll\0".encode_utf16().collect();
        unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }
            .map_err(|e| format!("libmpv-2.dll not found and LoadLibraryW failed: {e}"))?
    };

    Ok(MpvApi {
        mpv_create: resolve_symbol(library, b"mpv_create\0")?,
        mpv_initialize: resolve_symbol(library, b"mpv_initialize\0")?,
        mpv_destroy: resolve_symbol(library, b"mpv_destroy\0")?,
        mpv_set_option_string: resolve_symbol(library, b"mpv_set_option_string\0")?,
        mpv_set_property: resolve_symbol(library, b"mpv_set_property\0")?,
        mpv_set_property_string: resolve_symbol(library, b"mpv_set_property_string\0")?,
        mpv_get_property: resolve_symbol(library, b"mpv_get_property\0")?,
        mpv_command: resolve_symbol(library, b"mpv_command\0")?,
    })
}

#[cfg(not(windows))]
fn load_mpv_api() -> Result<MpvApi, String> {
    Err("libmpv dynamic loading is only implemented on Windows".to_string())
}

fn mpv_api() -> Result<&'static MpvApi, String> {
    MPV_API
        .get_or_init(load_mpv_api)
        .as_ref()
        .map_err(|e| e.clone())
}

/// Safe wrapper around a raw mpv_handle.
///
/// libmpv is thread-safe; the wrapper asserts Send so it can live in
/// `Arc<Mutex<_>>` across Tauri's blocking threads.
pub struct Libmpv {
    api: &'static MpvApi,
    handle: *mut mpv_handle,
}

unsafe impl Send for Libmpv {}

impl Libmpv {
    /// Load `libmpv-2.dll` on first call, then create + initialize a new libmpv instance.
    pub fn new() -> Result<Self, String> {
        let api = mpv_api()?;
        let handle = unsafe { (api.mpv_create)() };
        if handle.is_null() {
            return Err("mpv_create failed (out of memory?)".to_string());
        }
        let ret = unsafe { (api.mpv_initialize)(handle) };
        if ret != MPV_ERROR_SUCCESS {
            unsafe { (api.mpv_destroy)(handle) };
            return Err(format!("mpv_initialize failed: {ret}"));
        }
        Ok(Libmpv { api, handle })
    }

    pub fn set_option(&mut self, name: &str, value: &str) -> Result<(), String> {
        let n = c(name)?;
        let v = c(value)?;
        let ret = unsafe { (self.api.mpv_set_option_string)(self.handle, n.as_ptr(), v.as_ptr()) };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_set_option({name}={value}) failed: {ret}"));
        }
        Ok(())
    }

    pub fn set_property_str(&mut self, name: &str, value: &str) -> Result<(), String> {
        let n = c(name)?;
        let v = c(value)?;
        let ret =
            unsafe { (self.api.mpv_set_property_string)(self.handle, n.as_ptr(), v.as_ptr()) };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_set_property({name}={value}) failed: {ret}"));
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn set_property_i64(&mut self, name: &str, value: i64) -> Result<(), String> {
        let n = c(name)?;
        let mut v = value as i64;
        let ret = unsafe {
            (self.api.mpv_set_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_INT64,
                &mut v as *mut i64 as *mut c_void,
            )
        };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_set_property({name}={value}) failed: {ret}"));
        }
        Ok(())
    }

    pub fn set_property_double(&mut self, name: &str, value: f64) -> Result<(), String> {
        let n = c(name)?;
        let mut v = value as c_double;
        let ret = unsafe {
            (self.api.mpv_set_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut v as *mut c_double as *mut c_void,
            )
        };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_set_property({name}={value}) failed: {ret}"));
        }
        Ok(())
    }

    pub fn set_property_flag(&mut self, name: &str, value: bool) -> Result<(), String> {
        let n = c(name)?;
        let v = if value { "yes" } else { "no" };
        let v_c = c(v)?;
        let ret =
            unsafe { (self.api.mpv_set_property_string)(self.handle, n.as_ptr(), v_c.as_ptr()) };
        if ret == MPV_ERROR_SUCCESS {
            return Ok(());
        }
        let mut flag: c_int = if value { 1 } else { 0 };
        let ret2 = unsafe {
            (self.api.mpv_set_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut flag as *mut c_int as *mut c_void,
            )
        };
        if ret2 != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_set_property({name}={value}) failed: {ret}"));
        }
        Ok(())
    }

    pub fn get_property_double(&self, name: &str) -> Result<f64, String> {
        let n = c(name)?;
        let mut v: c_double = 0.0;
        let ret = unsafe {
            (self.api.mpv_get_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut v as *mut c_double as *mut c_void,
            )
        };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_get_property({name}) failed: {ret}"));
        }
        Ok(v as f64)
    }

    pub fn get_property_flag(&self, name: &str) -> Result<bool, String> {
        let n = c(name)?;
        let mut v: c_int = 0;
        let ret = unsafe {
            (self.api.mpv_get_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut v as *mut c_int as *mut c_void,
            )
        };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_get_property({name}) failed: {ret}"));
        }
        Ok(v != 0)
    }

    /// Run a command (e.g. `loadfile <path> replace`, `stop`, `seek <pos> absolute`).
    pub fn command(&mut self, args: &[&str]) -> Result<(), String> {
        let cstrs: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|_| format!("NUL in command arg: {a}")))
            .collect::<Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(ptr::null());
        let ret = unsafe { (self.api.mpv_command)(self.handle, ptrs.as_ptr()) };
        if ret != MPV_ERROR_SUCCESS {
            return Err(format!("mpv_command({args:?}) failed: {ret}"));
        }
        Ok(())
    }
}

impl Drop for Libmpv {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.mpv_destroy)(self.handle) };
            self.handle = ptr::null_mut();
        }
    }
}

fn c(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| format!("NUL byte in string: {s:?}"))
}

/// Decode a C string (helper, kept for completeness).
#[allow(dead_code)]
unsafe fn cstr_to_string(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    CStr::from_ptr(p).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_and_destroy() {
        // Resolves libmpv-2.dll lazily from install_dir or opt/libmpv/.
        let mpv = Libmpv::new();
        match mpv {
            Ok(mut m) => {
                // Setting a simple option should succeed.
                assert!(m.set_option("config", "no").is_ok());
            }
            Err(e) => {
                panic!("libmpv-2.dll missing? {e}");
            }
        }
    }

    #[test]
    fn test_set_get_properties() {
        if let Ok(mut mpv) = Libmpv::new() {
            let _ = mpv.set_property_i64("volume", 50);
            let _ = mpv.set_property_flag("pause", true);
            // These may fail on a fresh instance (no file loaded), but must not panic.
            let _ = mpv.get_property_double("time-pos");
            let _ = mpv.get_property_flag("eof-reached");
            let _ = mpv.command(&["stop"]);
        }
    }
}
