//! Pure Win32 kernel application runtime (zero Tauri / zero WebView2).
//!
//! Owns:
//! - [`KernelHandle`]: shared kernel state (`db`, `logs`, `registry`, UI thread dispatch).
//! - Single-instance Win32 mutex (`Local\UniDTK.Kernel`) with `WM_COPYDATA` argument handoff.
//! - Hidden top-level Win32 message window + system tray icon (`Shell_NotifyIconW`) with
//!   `"Показать виджеты"` and `"Выход"` menu items.
//! - Native Windows `IFileOpenDialog` file/folder picker (`pick_file_or_folder`).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, BOOL, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, Shell_NotifyIconW, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SendMessageTimeoutW, SetForegroundWindow, TrackPopupMenuEx, TranslateMessage, HICON, HMENU,
    ICONINFO, MF_STRING, MSG, SMTO_ABORTIFHUNG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_COPYDATA, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

use crate::log_store::LogStore;
use crate::registry::Registry;
use crate::unidtk_db::UniDtkDatabase;

const KERNEL_WINDOW_CLASS: PCWSTR = w!("UniDTK_KernelWindow");
const KERNEL_WINDOW_TITLE: PCWSTR = w!("UniDTK Kernel");
const KERNEL_INSTANCE_MUTEX: PCWSTR = w!("Local\\UniDTK.Kernel");

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_APP_DISPATCH: u32 = WM_APP + 2;
const WM_APP_EXIT: u32 = WM_APP + 3;

const TRAY_UID: u32 = 1;
const MENU_SHOW: usize = 1001;
const MENU_QUIT: usize = 1002;

const COPYDATA_EXPLORER_OPEN: usize = 0x5544_0001;
const COPYDATA_SHOW_WIDGETS: usize = 0x5544_0002;

type UiTask = Box<dyn FnOnce() + Send + 'static>;

struct KernelInner {
    db: OnceLock<Arc<UniDtkDatabase>>,
    logs: OnceLock<Arc<LogStore>>,
    registry: OnceLock<Arc<Registry>>,
    hwnd: AtomicIsize,
    ui_queue: Mutex<VecDeque<UiTask>>,
}

#[derive(Clone)]
pub struct KernelHandle {
    inner: Arc<KernelInner>,
}

impl KernelHandle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(KernelInner {
                db: OnceLock::new(),
                logs: OnceLock::new(),
                registry: OnceLock::new(),
                hwnd: AtomicIsize::new(0),
                ui_queue: Mutex::new(VecDeque::new()),
            }),
        }
    }

    pub fn set_db(&self, db: Arc<UniDtkDatabase>) {
        let _ = self.inner.db.set(db);
    }

    pub fn db(&self) -> Option<Arc<UniDtkDatabase>> {
        self.inner.db.get().cloned()
    }

    pub fn set_logs(&self, logs: Arc<LogStore>) {
        let _ = self.inner.logs.set(logs);
    }

    pub fn logs(&self) -> Option<Arc<LogStore>> {
        self.inner.logs.get().cloned()
    }

    pub fn set_registry(&self, registry: Arc<Registry>) {
        let _ = self.inner.registry.set(registry);
    }

    pub fn registry(&self) -> Option<Arc<Registry>> {
        self.inner.registry.get().cloned()
    }

    pub fn set_hwnd(&self, hwnd: HWND) {
        self.inner.hwnd.store(hwnd.0 as isize, Ordering::Release);
    }

    pub fn hwnd(&self) -> Option<HWND> {
        let raw = self.inner.hwnd.load(Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut core::ffi::c_void))
        }
    }

    pub fn run_on_main_thread<F>(&self, f: F) -> Result<(), String>
    where
        F: FnOnce() + Send + 'static,
    {
        let Some(hwnd) = self.hwnd() else {
            return Err("kernel UI window not initialized".into());
        };
        {
            let mut q = self
                .inner
                .ui_queue
                .lock()
                .map_err(|_| "ui queue poisoned".to_string())?;
            q.push_back(Box::new(f));
        }
        unsafe { PostMessageW(hwnd, WM_APP_DISPATCH, WPARAM(0), LPARAM(0)) }
            .map_err(|e| format!("PostMessageW dispatch: {e}"))
    }

    pub fn exit(&self, code: i32) {
        if let Some(hwnd) = self.hwnd() {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_EXIT, WPARAM(code as usize), LPARAM(0));
            }
        } else {
            std::process::exit(code);
        }
    }

    fn drain_ui_tasks(&self) {
        loop {
            let task = {
                let Ok(mut q) = self.inner.ui_queue.lock() else {
                    return;
                };
                q.pop_front()
            };
            let Some(task) = task else {
                break;
            };
            task();
        }
    }
}

/// Holds the single-instance kernel mutex for the lifetime of the process.
pub struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Acquires the single-instance mutex. Returns `Ok(Some(guard))` for the primary
/// instance, or `Ok(None)` after forwarding CLI intent to the already-running instance.
pub fn acquire_single_instance(args: &[String]) -> Result<Option<SingleInstanceGuard>, String> {
    unsafe {
        let handle = CreateMutexW(None, false, KERNEL_INSTANCE_MUTEX)
            .map_err(|e| format!("CreateMutexW: {e}"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            forward_to_running_instance(args);
            return Ok(None);
        }
        Ok(Some(SingleInstanceGuard(handle)))
    }
}

fn forward_to_running_instance(args: &[String]) {
    unsafe {
        let Ok(target) = FindWindowW(KERNEL_WINDOW_CLASS, KERNEL_WINDOW_TITLE) else {
            return;
        };
        if target.0.is_null() {
            return;
        }
        if let Some(path) = crate::explorer::window::parse_open_arg(args) {
            let bytes = path.as_bytes();
            let cds = COPYDATASTRUCT {
                dwData: COPYDATA_EXPLORER_OPEN,
                cbData: bytes.len() as u32,
                lpData: bytes.as_ptr() as *mut core::ffi::c_void,
            };
            let _ = SendMessageTimeoutW(
                target,
                WM_COPYDATA,
                WPARAM(0),
                LPARAM(&cds as *const COPYDATASTRUCT as isize),
                SMTO_ABORTIFHUNG,
                1500,
                None,
            );
        } else {
            let cds = COPYDATASTRUCT {
                dwData: COPYDATA_SHOW_WIDGETS,
                cbData: 0,
                lpData: std::ptr::null_mut(),
            };
            let _ = SendMessageTimeoutW(
                target,
                WM_COPYDATA,
                WPARAM(0),
                LPARAM(&cds as *const COPYDATASTRUCT as isize),
                SMTO_ABORTIFHUNG,
                1500,
                None,
            );
        }
    }
}

struct WindowGlobals {
    handle: KernelHandle,
    tray_icon: isize,
    taskbar_created: u32,
}

static WINDOW_GLOBALS: OnceLock<Mutex<Option<WindowGlobals>>> = OnceLock::new();

fn build_tray_hicon() -> Option<HICON> {
    let size = 16usize;
    let mut bgra = vec![0u8; size * size * 4];

    for y in 0..size {
        for x in 0..size {
            let dx = x as f64 - 7.5;
            let dy = y as f64 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;
            let mut a = 0u8;
            if (4.8..=6.8).contains(&dist) {
                let alpha = (1.0 - (dist - 5.8).abs()).max(0.0);
                a = a.max((alpha * 255.0).round() as u8);
            }
            if dist <= 2.2 {
                let alpha = (1.0 - dist / 2.2).max(0.0);
                a = a.max((alpha * 255.0).round() as u8);
            }
            bgra[idx] = 255;
            bgra[idx + 1] = 255;
            bgra[idx + 2] = 255;
            bgra[idx + 3] = a;
        }
    }

    let mask_bytes = vec![0u8; (size * size) / 8];
    unsafe {
        let color_bmp: HBITMAP = CreateBitmap(
            size as i32,
            size as i32,
            1,
            32,
            Some(bgra.as_ptr() as *const core::ffi::c_void),
        );
        let mask_bmp: HBITMAP = CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            Some(mask_bytes.as_ptr() as *const core::ffi::c_void),
        );
        if color_bmp.0.is_null() || mask_bmp.0.is_null() {
            if !color_bmp.0.is_null() {
                let _ = DeleteObject(color_bmp);
            }
            if !mask_bmp.0.is_null() {
                let _ = DeleteObject(mask_bmp);
            }
            return None;
        }
        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        icon
    }
}

fn make_notify_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    let tip: Vec<u16> = "UniDTK".encode_utf16().collect();
    let len = tip.len().min(nid.szTip.len().saturating_sub(1));
    nid.szTip[..len].copy_from_slice(&tip[..len]);
    nid
}

fn add_tray_icon(hwnd: HWND, icon: HICON) {
    let nid = make_notify_data(hwnd, icon);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe fn show_tray_menu(hwnd: HWND, handle: KernelHandle) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, w!("Показать виджеты"));
    let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Выход"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let selected = TrackPopupMenuEx(
        menu,
        (TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD).0,
        pt.x,
        pt.y,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);
    match selected.0 as usize {
        MENU_SHOW => {
            let _ = crate::host_supervisor::send_control(&crate::host_supervisor::ControlMessage::Show);
        }
        MENU_QUIT => {
            std::thread::spawn(move || {
                crate::quit_with(&handle);
            });
        }
        _ => {}
    }
}

unsafe extern "system" fn kernel_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_APP_DISPATCH {
        let handle = WINDOW_GLOBALS
            .get()
            .and_then(|g| g.lock().ok())
            .and_then(|g| g.as_ref().map(|x| x.handle.clone()));
        if let Some(handle) = handle {
            handle.drain_ui_tasks();
        }
        return LRESULT(0);
    }

    if msg == WM_CLOSE {
        let handle = WINDOW_GLOBALS
            .get()
            .and_then(|g| g.lock().ok())
            .and_then(|g| g.as_ref().map(|x| x.handle.clone()));
        if let Some(handle) = handle {
            std::thread::spawn(move || {
                crate::quit_with(&handle);
            });
        }
        return LRESULT(0);
    }

    if msg == WM_APP_EXIT {
        remove_tray_icon(hwnd);
        let _ = DestroyWindow(hwnd);
        PostQuitMessage(wparam.0 as i32);
        return LRESULT(0);
    }

    if msg == WM_TRAY_CALLBACK {
        let event = (lparam.0 as u32) & 0xFFFF;
        if event == WM_RBUTTONUP {
            let handle = WINDOW_GLOBALS
                .get()
                .and_then(|g| g.lock().ok())
                .and_then(|g| g.as_ref().map(|x| x.handle.clone()));
            if let Some(handle) = handle {
                show_tray_menu(hwnd, handle);
            }
            return LRESULT(0);
        }
        if event == WM_LBUTTONDBLCLK {
            let _ = crate::host_supervisor::send_control(
                &crate::host_supervisor::ControlMessage::Show,
            );
            return LRESULT(0);
        }
        return LRESULT(0);
    }

    if msg == WM_COPYDATA {
        let cds = &*(lparam.0 as *const COPYDATASTRUCT);
        if cds.dwData == COPYDATA_EXPLORER_OPEN && cds.cbData > 0 && !cds.lpData.is_null() {
            let slice = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
            if let Ok(path) = std::str::from_utf8(slice) {
                crate::log_line(format!("single-instance: explorer open {path:?}"));
                unidtk_api::emit("explorer-open", serde_json::json!(path));
            }
        } else if cds.dwData == COPYDATA_SHOW_WIDGETS {
            crate::log_line("single-instance: second launch requested desktop reveal");
            let _ = crate::host_supervisor::send_control(
                &crate::host_supervisor::ControlMessage::Show,
            );
        }
        return LRESULT(1);
    }

    if msg == WM_DESTROY {
        remove_tray_icon(hwnd);
        if let Some(slot) = WINDOW_GLOBALS.get() {
            if let Ok(mut guard) = slot.lock() {
                if let Some(old) = guard.take() {
                    if old.tray_icon != 0 {
                        let _ = DestroyIcon(HICON(old.tray_icon as *mut _));
                    }
                }
            }
        }
        PostQuitMessage(0);
        return LRESULT(0);
    }

    // Re-add tray icon if Explorer restarted.
    let taskbar_readd = WINDOW_GLOBALS.get().and_then(|g| g.lock().ok()).and_then(|g| {
        g.as_ref().and_then(|x| {
            if x.taskbar_created != 0 && msg == x.taskbar_created {
                Some(x.tray_icon)
            } else {
                None
            }
        })
    });
    if let Some(icon) = taskbar_readd {
        add_tray_icon(hwnd, HICON(icon as *mut _));
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Creates the kernel's hidden Win32 window and registers its tray icon on the calling thread.
pub fn init_window_and_tray(handle: &KernelHandle) -> Result<(), String> {
    unsafe {
        let instance = GetModuleHandleW(None)
            .map(|m| windows::Win32::Foundation::HINSTANCE(m.0))
            .map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(kernel_wndproc),
            hInstance: instance,
            lpszClassName: KERNEL_WINDOW_CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            KERNEL_WINDOW_CLASS,
            KERNEL_WINDOW_TITLE,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            instance,
            None,
        )
        .map_err(|e| format!("CreateWindowExW kernel window: {e}"))?;

        handle.set_hwnd(hwnd);
        let tray_icon = build_tray_hicon().unwrap_or_default();
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        let slot = WINDOW_GLOBALS.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(WindowGlobals {
                handle: handle.clone(),
                tray_icon: tray_icon.0 as isize,
                taskbar_created,
            });
        }
        add_tray_icon(hwnd, tray_icon);
        Ok(())
    }
}

/// Runs the native Win32 message loop on the main thread until `KernelHandle::exit()`.
pub fn run_message_loop() {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Native Windows file/folder picker using COM `IFileOpenDialog` (zero Tauri dialog plugin).
pub fn pick_file_or_folder(folder: bool) -> Result<Option<PathBuf>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("unidtk-file-dialog".into())
        .spawn(move || {
            let result = unsafe { pick_dialog_sta(folder) };
            let _ = tx.send(result);
        })
        .map_err(|e| format!("spawn file dialog thread: {e}"))?;
    rx.recv().map_err(|_| "file dialog thread ended unexpectedly".to_string())?
}

unsafe fn pick_dialog_sta(folder: bool) -> Result<Option<PathBuf>, String> {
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
    opts |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
    if folder {
        opts |= FOS_PICKFOLDERS;
    } else {
        opts |= FOS_FILEMUSTEXIST;
    }
    let _ = dialog.SetOptions(opts);
    let title = if folder {
        w!("Выберите папку")
    } else {
        w!("Выберите файл или программу")
    };
    let _ = dialog.SetTitle(title);

    match dialog.Show(HWND::default()) {
        Ok(()) => {}
        Err(err) if err.code().0 as u32 == 0x8007_04C7 => {
            // ERROR_CANCELLED
            return Ok(None);
        }
        Err(err) => return Err(format!("IFileOpenDialog::Show: {err}")),
    }

    let item = dialog
        .GetResult()
        .map_err(|e| format!("IFileOpenDialog::GetResult: {e}"))?;
    let pwstr = item
        .GetDisplayName(SIGDN_FILESYSPATH)
        .map_err(|e| format!("GetDisplayName: {e}"))?;
    let path_str = pwstr.to_string().unwrap_or_default();
    CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
    if path_str.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(path_str)))
    }
}
