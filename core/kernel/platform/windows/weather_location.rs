//! Native Win32 consent host for Windows location permission (zero WebView2 / zero Tauri).
//!
//! WinRT `Geolocator::RequestAccessAsync` requires a foreground window owned by our
//! process to anchor its OS consent dialog. We create a tiny native Win32 window on
//! a worker thread, take foreground briefly, initiate WinRT access, and destroy it
//! as soon as the prompt settles.

use std::sync::{
    atomic::{AtomicBool, AtomicIsize, Ordering},
    Arc,
};

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, ShowWindow, TranslateMessage, HMENU, MSG, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_SETFOCUS, WNDCLASSW,
    WS_CAPTION, WS_SYSMENU,
};

use crate::KernelHandle;

static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static CONSENT_HWND: AtomicIsize = AtomicIsize::new(0);

fn foreground_is_ours() -> bool {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
    }
    pid == std::process::id()
}

fn close_consent_window() {
    let raw = CONSENT_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(raw as *mut core::ffi::c_void),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn complete(status: &'static str) {
    if let Some(runtime) = unidtk_api::service::<crate::micrographics::WeatherRuntime>() {
        if let Err(error) = runtime.set_location_access(status) {
            crate::log_line(format!("weather: location permission update failed: {error}"));
        }
    }
    close_consent_window();
    IN_FLIGHT.store(false, Ordering::Release);
}

fn begin(started: Arc<AtomicBool>, cancel: Arc<AtomicBool>) {
    if !foreground_is_ours()
        || cancel.load(Ordering::Acquire)
        || started.swap(true, Ordering::AcqRel)
    {
        return;
    }
    if let Err(error) =
        crate::micrographics::request_location_access_on_ui(cancel, move |status| complete(status))
    {
        crate::log_line(format!("weather: location permission request failed: {error}"));
        complete("unavailable");
    }
}

unsafe extern "system" fn consent_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            CONSENT_HWND.compare_exchange(
                hwnd.0 as isize,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            ).ok();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_SETFOCUS => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn request(app: KernelHandle) -> Result<serde_json::Value, String> {
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("Запрос местоположения уже выполняется".into());
    }
    let runtime = unidtk_api::service::<crate::micrographics::WeatherRuntime>()
        .ok_or_else(|| {
            IN_FLIGHT.store(false, Ordering::Release);
            "micrographics is not ready".to_string()
        })?;
    if let Err(error) = runtime.set_location_access("requesting") {
        IN_FLIGHT.store(false, Ordering::Release);
        return Err(error);
    }

    if let Err(error) = std::thread::Builder::new()
        .name("weather-permission-host".into())
        .spawn(move || {
            let started = Arc::new(AtomicBool::new(false));
            let cancel = Arc::new(AtomicBool::new(false));

            let t_started = started.clone();
            let t_cancel = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(15));
                if !t_started.swap(true, Ordering::AcqRel) {
                    t_cancel.store(true, Ordering::Release);
                    complete("unavailable");
                }
            });

            if foreground_is_ours() {
                let s = started.clone();
                let c = cancel.clone();
                if app.run_on_main_thread(move || begin(s, c)).is_err() {
                    complete("unavailable");
                }
                return;
            }

            unsafe {
                let Ok(module) = GetModuleHandleW(None) else {
                    complete("unavailable");
                    return;
                };
                let class_name = w!("UniDTK_WeatherLocationHost");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(consent_wndproc),
                    hInstance: HINSTANCE(module.0),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
                let w = 360;
                let h = 120;
                let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
                let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
                let Ok(hwnd) = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    w!("UniDTK — местоположение для погоды"),
                    WS_CAPTION | WS_SYSMENU,
                    x,
                    y,
                    w,
                    h,
                    HWND::default(),
                    HMENU::default(),
                    HINSTANCE(module.0),
                    None,
                ) else {
                    complete("unavailable");
                    return;
                };
                CONSENT_HWND.store(hwnd.0 as isize, Ordering::Release);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                begin(started.clone(), cancel.clone());
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if !started.swap(true, Ordering::AcqRel) {
                    cancel.store(true, Ordering::Release);
                    complete("unavailable");
                }
            }
        })
    {
        complete("unavailable");
        return Err(error.to_string());
    }
    Ok(serde_json::json!({ "accepted": true }))
}
