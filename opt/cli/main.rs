//! `udtk` — agent/debug bridge to the running UniDTK app (r[ipc.socket-read-only]).
//!
//! Talks to the app's localhost IPC server (127.0.0.1:26540) and the native
//! desktop host inspector (`udtk host`, `udtk gui`, `udtk shot`).

use serde_json::json;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::Duration;
use unidtk_api::ModuleDb;

mod android;
mod book;
mod host;
mod splash;
mod splash_art;

/// CREATE_NO_WINDOW: spawned console helpers (taskkill/sch tasks/reg/powershell)
/// must never flash a black window, in line with the project's rule that
/// background work is invisible (r[install.native-tasks]).
const NO_WINDOW: u32 = 0x0800_0000;

#[path = "../../core/kernel/command_inventory.rs"]
mod command_inventory;

#[path = "../../core/kernel/ota_manifest.rs"]
mod ota_manifest;

#[derive(serde::Deserialize, Clone, Debug)]
struct KernelCliManifest {
    #[serde(default)]
    commands: Vec<serde_json::Value>,
    #[serde(default)]
    dependencies: Vec<KernelDepEntry>,
}

#[derive(serde::Deserialize, Clone, Debug)]
struct KernelDepEntry {
    module: String,
    id: String,
    description: String,
    severity: String,
    kind: String,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    companions: Vec<String>,
    #[serde(default)]
    relative_path: Option<String>,
    #[serde(default)]
    companion_files: Vec<(String, u64)>,
    #[serde(default)]
    task_name: Option<String>,
}

fn find_sibling_unidtk() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let direct = dir.join("unidtk.exe");
            if direct.is_file() {
                return Some(direct);
            }
            // In `cargo test`, the test binary lives in `target/<profile>/deps/`.
            if let Some(parent) = dir.parent() {
                let up = parent.join("unidtk.exe");
                if up.is_file() {
                    return Some(up);
                }
            }
        }
    }
    if let Some(root) = find_repo_root() {
        for sub in ["target/windows/release/unidtk.exe", "target/windows/debug/unidtk.exe"] {
            let p = root.join(sub);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let installed = program_files_install_dir().join("unidtk.exe");
    installed.is_file().then_some(installed)
}

/// Loads the application's single-source-of-truth command and dependency manifest
/// from the sibling `unidtk.exe --cli-manifest`, so `udtk.exe` never duplicates
/// the compiled module crates (~10 MiB).
fn kernel_cli_manifest() -> &'static KernelCliManifest {
    static MANIFEST: std::sync::OnceLock<KernelCliManifest> = std::sync::OnceLock::new();
    MANIFEST.get_or_init(|| {
        if let Some(unidtk) = find_sibling_unidtk() {
            if let Ok(out) = std::process::Command::new(&unidtk)
                .arg("--cli-manifest")
                .creation_flags(NO_WINDOW)
                .output()
            {
                if out.status.success() {
                    if let Ok(parsed) = serde_json::from_slice::<KernelCliManifest>(&out.stdout) {
                        return parsed;
                    }
                }
            }
        }
        KernelCliManifest {
            commands: command_inventory::kernel_manifest_json(),
            dependencies: Vec::new(),
        }
    })
}

const IPC: &str = "127.0.0.1:26540";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        splash::print();
        return;
    }
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");
    let res: Result<String, (i32, String)> = match cmd {
        "invoke" => invoke_cmd(&args).map_err(|e| (1, e)),
        "logs" => logs_cmd(&args).map_err(|e| (1, e)),
        "gui" => gui_cmd(&args).map_err(|e| (1, e)),
        "shot" => shot_cmd(&args).map_err(|e| (1, e)),
        "cdp-list" => cdp_list_cmd().map_err(|e| (1, e)),
        "host" => host::host_cmd(&args).map_err(|e| (1, e)),
        "doctor" => doctor_cmd(&args),
        "build" => build_cmd(&args).map_err(|e| (1, e)),
        "stop" => stop_cmd().map_err(|e| (1, e)),
        "run" => run_cmd(&args).map_err(|e| (1, e)),
        "autostart" => autostart_cmd(&args).map_err(|e| (1, e)),
        "tasks" => tasks_cmd(&args).map_err(|e| (1, e)),
        "prewarm" => prewarm_cmd(&args).map_err(|e| (1, e)),
        "path" => path_cmd(&args).map_err(|e| (1, e)),
        "ota" => ota_cmd(&args).map_err(|e| (1, e)),
        "doc" => doc_cmd(&args).map_err(|e| (1, e)),
        "help" => help_cmd(&args).map_err(|e| (1, e)),
        _ => {
            let h = help();
            Err((2, format!("unknown command: {cmd}\n{h}")))
        }
    };
    match res {
        Ok(out) => println!("{out}"),
        Err((code, e)) => {
            if code == 2 {
                eprintln!("error: {e}");
            } else {
                eprintln!("{e}");
            }
            std::process::exit(code);
        }
    }
}

// ---- IPC ----

/// Wire version this bridge speaks; `ping` reports what the app speaks and a mismatch
/// is an error rather than a guess (app and CLI are replaced independently).
const PROTOCOL: u64 = 1;

fn ipc_needs_cli_token(cmd: &str) -> bool {
    matches!(cmd, "logs" | "log_max_id" | "log_delta")
}

fn ipc_raw(envelope: serde_json::Value) -> Result<String, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);

    let socket_addr: std::net::SocketAddr = IPC
        .parse()
        .map_err(|e| format!("invalid IPC address {IPC}: {e}"))?;
    let mut stream = TcpStream::connect_timeout(&socket_addr, Duration::from_millis(500))
        .map_err(|e| format!("IPC server not reachable at {IPC}: {e} (is the app running?)"))?;
    stream
        .set_read_timeout(Some(Duration::from_millis(2500)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_millis(2500)))
        .map_err(|e| e.to_string())?;
    let mut envelope = envelope;
    envelope["v"] = json!(PROTOCOL);
    envelope["id"] = json!(id);
    let mut buf = envelope.to_string();
    buf.push('\n');
    stream.write_all(buf.as_bytes()).map_err(|e| e.to_string())?;
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).map_err(|e| e.to_string())?;
    let v: serde_json::Value =
        serde_json::from_str(resp.trim()).map_err(|e| format!("bad ipc response: {e}"))?;
    // An older kernel answers without an envelope; only what is present is checked.
    if let Some(answered) = v.get("id").and_then(|x| x.as_u64()) {
        if answered != id {
            return Err(format!(
                "protocol: response id {answered} does not match request id {id}"
            ));
        }
    }
    if let Some(proto) = v.get("v").and_then(|x| x.as_u64()) {
        if proto != PROTOCOL {
            return Err(format!(
                "protocol mismatch: the app speaks v{proto}, this bridge speaks v{PROTOCOL} — \
                 update them together so both sides match"
            ));
        }
    }
    if v["ok"].as_bool().unwrap_or(false) {
        Ok(serde_json::to_string_pretty(&v["result"]).unwrap_or_else(|_| resp))
    } else {
        Err(v["error"].as_str().unwrap_or("unknown error").to_string())
    }
}

/// Reads the per-run CLI token for journal commands (`logs`, `log_max_id`,
/// `log_delta`) from `%LOCALAPPDATA%\UniDTK\ipc-cli.<pid>.json`, resolving
/// `<pid>` from `ping` once per CLI invocation (cached; refreshed once on retry).
fn load_ipc_cli_token(force_refresh: bool) -> Option<String> {
    use std::sync::Mutex;
    static CACHED: Mutex<Option<String>> = Mutex::new(None);
    if !force_refresh {
        if let Some(tok) = CACHED.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return Some(tok);
        }
    }
    let ping_raw = ipc_raw(json!({ "cmd": command_inventory::SIMULATE_PING })).ok()?;
    let ping: serde_json::Value = serde_json::from_str(&ping_raw).ok()?;
    let pid = ping.get("pid").and_then(|v| v.as_u64())? as u32;
    let path = unidtk_api::paths::data_dir().join(format!("ipc-cli.{pid}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let meta: serde_json::Value = serde_json::from_str(&text).ok()?;
    if meta.get("pid").and_then(|v| v.as_u64()) != Some(pid as u64) {
        return None;
    }
    let token = meta.get("token").and_then(|v| v.as_str())?.to_string();
    *CACHED.lock().unwrap_or_else(|p| p.into_inner()) = Some(token.clone());
    Some(token)
}

fn ipc(req: serde_json::Value) -> Result<String, String> {
    let cmd = req.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
    if !ipc_needs_cli_token(cmd) {
        return ipc_raw(req);
    }
    let mut with_token = req.clone();
    if let Some(token) = load_ipc_cli_token(false) {
        with_token["token"] = json!(token);
    }
    match ipc_raw(with_token) {
        Ok(ok) => Ok(ok),
        Err(err) if err.contains("requires the local CLI token") => {
            if let Some(token) = load_ipc_cli_token(true) {
                let mut retry = req;
                retry["token"] = json!(token);
                return ipc_raw(retry);
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

fn invoke_cmd(args: &[String]) -> Result<String, String> {
    if args.len() < 2 {
        return Err("usage: udtk invoke <cmd> [json-args]".into());
    }
    let cmd = args[1].as_str();
    let req_args = if args.len() >= 3 {
        serde_json::from_str(&args[2]).map_err(|e| format!("bad json args: {e}"))?
    } else {
        json!({})
    };
    ipc(json!({"cmd": cmd, "args": req_args}))
}

fn logs_cmd(args: &[String]) -> Result<String, String> {
    // `-android` reads the device log instead of the local redb journal.
    if args.iter().any(|a| a == "-android" || a == "--android") {
        return android::logs_android(80);
    }
    let mut limit = 50u64;
    let mut since: Option<u64> = None;
    let mut level: Option<String> = None;
    let mut source: Option<String> = None;
    if let Some(i) = args.iter().position(|a| a == "--limit") {
        if let Some(v) = args.get(i + 1) {
            limit = v.parse().unwrap_or(50);
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--since") {
        if let Some(v) = args.get(i + 1) {
            since = v.parse().ok();
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--level") {
        if let Some(v) = args.get(i + 1) {
            level = Some(v.clone());
        }
    }
    if let Some(i) = args.iter().position(|a| a == "--source") {
        if let Some(v) = args.get(i + 1) {
            source = Some(v.clone());
        }
    }
    let mut req_args = json!({"limit": limit});
    if let Some(s) = since {
        req_args["since"] = json!(s);
    }
    if let Some(l) = level {
        req_args["level"] = json!(l);
    }
    if let Some(s) = source {
        req_args["source"] = json!(s);
    }
    // The journal reader's name comes from the inventory, so a rename of the
    // command cannot leave `logs` talking to a dead name.
    ipc(json!({"cmd": command_inventory::SIMULATE_LOGS, "args": req_args}))
}

// ---- Native host UI bridge ----

/// Retired WebView2 CDP entry point kept as an explicit redirect to the native inspector.
fn cdp_list_cmd() -> Result<String, String> {
    Err("WebView2 CDP was retired in the native Rune host; use `udtk host ping` or `udtk host tree`".into())
}

fn gui_cmd(args: &[String]) -> Result<String, String> {
    host::gui(args)
}

#[repr(C)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// {B7BEDE81-DF94-477C-9F67-F44D1A14F21E} - FOLDERID_Screenshots
const FOLDERID_SCREENSHOTS: GUID = GUID {
    data1: 0xb7bede81,
    data2: 0xdf94,
    data3: 0x477c,
    data4: [0x9f, 0x67, 0xf4, 0x4d, 0x1a, 0x14, 0xf2, 0x1e],
};

// {33E28130-4E1E-4676-835A-98395C3BC3BB} - FOLDERID_Pictures
const FOLDERID_PICTURES: GUID = GUID {
    data1: 0x33e28130,
    data2: 0x4e1e,
    data3: 0x4676,
    data4: [0x83, 0x5a, 0x98, 0x39, 0x5c, 0x3b, 0xc3, 0xbb],
};

const KF_FLAG_CREATE: u32 = 0x00008000;
const KF_FLAG_DONT_VERIFY: u32 = 0x00004000;

#[repr(C)]
struct SYSTEMTIME {
    w_year: u16,
    w_month: u16,
    w_day_of_week: u16,
    w_day: u16,
    w_hour: u16,
    w_minute: u16,
    w_second: u16,
    w_milliseconds: u16,
}

#[link(name = "shell32")]
extern "system" {
    fn SHGetKnownFolderPath(
        rfid: *const GUID,
        dw_flags: u32,
        h_token: *mut c_void,
        ppsz_path: *mut *mut u16,
    ) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoTaskMemFree(pv: *mut c_void);
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lp_system_time: *mut SYSTEMTIME);
    fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
    fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
}

const STD_HANDLES: [u32; 3] = [-10i32 as u32, -11i32 as u32, -12i32 as u32];
const HANDLE_FLAG_INHERIT: u32 = 1;

/// Starts the app with nothing of this process's standard handles.
/// `Command` creates every child with handle inheritance on, so the child gets
/// every inheritable handle of udtk, not only the three it is given: nulling
/// stdio alone leaves udtk's own stdout and stderr, the caller's pipe, open in
/// the app and in each helper the app starts (observed: `udtk build` read
/// through a pipe returned only after the pipe was closed in a grandchild
/// helper). Clearing their inherit flag keeps them out. A later child that
/// inherits stdio on purpose is unaffected, because `Command` passes it a
/// duplicate.
fn spawn_detached(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    for id in STD_HANDLES {
        keep_from_children(unsafe { GetStdHandle(id) });
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

fn keep_from_children(handle: *mut c_void) {
    // A null or invalid handle (no console, no redirect) fails harmlessly.
    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
}

fn get_known_folder(guid: &GUID) -> Option<PathBuf> {
    unsafe {
        let mut path_ptr: *mut u16 = std::ptr::null_mut();
        let mut hr = SHGetKnownFolderPath(guid, KF_FLAG_CREATE, std::ptr::null_mut(), &mut path_ptr);
        if hr != 0 {
            hr = SHGetKnownFolderPath(guid, KF_FLAG_DONT_VERIFY, std::ptr::null_mut(), &mut path_ptr);
        }
        if hr == 0 && !path_ptr.is_null() {
            let mut len = 0;
            while *path_ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(path_ptr, len);
            let os_str = std::ffi::OsString::from_wide(slice);
            CoTaskMemFree(path_ptr as *mut c_void);
            Some(PathBuf::from(os_str))
        } else {
            None
        }
    }
}

fn resolve_screenshot_dir() -> PathBuf {
    if let Some(dir) = get_known_folder(&FOLDERID_SCREENSHOTS) {
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    if let Some(dir) = get_known_folder(&FOLDERID_PICTURES) {
        let sub = dir.join("Screenshots");
        if std::fs::create_dir_all(&sub).is_ok() {
            return sub;
        }
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    std::env::temp_dir()
}

fn local_timestamp_string() -> String {
    let mut st = SYSTEMTIME {
        w_year: 0,
        w_month: 0,
        w_day_of_week: 0,
        w_day: 0,
        w_hour: 0,
        w_minute: 0,
        w_second: 0,
        w_milliseconds: 0,
    };
    unsafe { GetLocalTime(&mut st) };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        st.w_year, st.w_month, st.w_day, st.w_hour, st.w_minute, st.w_second
    )
}

fn is_native_host_ping(ping_result: &serde_json::Value) -> bool {
    ping_result
        .get("host")
        .and_then(|h| h.get("mode"))
        .and_then(|m| m.as_str())
        == Some("native")
}

fn native_host_ping_verdict(ping_result: &serde_json::Value) -> Result<String, String> {
    let host = ping_result
        .get("host")
        .ok_or_else(|| "missing host status in kernel ping".to_string())?;
    if host.get("mode").and_then(|m| m.as_str()) != Some("native") {
        return Err("kernel ping is not in native host mode".into());
    }
    let pid = host
        .get("pid")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "native host has no active pid".to_string())?;
    let port = host
        .get("inspectorPort")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "native host has not registered an inspector port".to_string())?;
    if host.get("attached").and_then(|v| v.as_bool()) != Some(true) {
        return Err(format!(
            "native host pid={pid} port={port} is not attached to the desktop"
        ));
    }
    if host.get("ready").and_then(|v| v.as_bool()) != Some(true) {
        return Err(format!(
            "native host pid={pid} port={port} has not committed its initial element tree or hit region"
        ));
    }
    let gen_id = host.get("generation").and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(format!(
        "native host: pid={pid}, gen={gen_id}, inspector=:{port} (attached + ready)"
    ))
}

fn shot_cmd(args: &[String]) -> Result<String, String> {
    // `-android` captures the device screen over adb; `-windows` is a no-op
    // selector for symmetry. Both select the native Windows host.
    let android = args.iter().any(|a| a == "-android" || a == "--android");
    let filtered: Vec<String> = args
        .iter()
        .filter(|a| !matches!(a.as_str(), "-windows" | "--windows" | "-android" | "--android"))
        .cloned()
        .collect();
    if android {
        android::shot_android(&filtered)
    } else {
        host::shot(&filtered)
    }
}

/// The application's own command surface, queried from `unidtk.exe --cli-manifest`
/// (with offline kernel fallback) — single source of truth without linking modules into `udtk.exe`.
fn app_command_manifest() -> Vec<serde_json::Value> {
    kernel_cli_manifest().commands.clone()
}

fn cli_commands() -> serde_json::Value {
    serde_json::json!([
                { "name": "doctor", "args": "[-kernel] [-modules] [-ping] [-env] [-check [-forge|-cargo]] [-test [-forge|-cargo] [-j N] [-p <pkg>]] [-quick] [-simulate] [-all]", "desc": "Run non-destructive subsystem, module, environment, and IPC diagnostics; -test runs the release test suite on the forge or cargo engine" },
                { "name": "invoke", "args": "<cmd> [json-args]", "desc": "Invoke module or kernel IPC command directly" },
                { "name": "logs", "args": "[-windows|--windows] [-android|--android] [--limit N] [--since ID] [--level LEVEL] [--source SOURCE]", "desc": "Read log records from redb (Windows) or the device logcat (Android)" },
                { "name": "gui", "args": "[--json] [--force] [--host] <step>...", "desc": "Drive the native desktop host: tree | click:<key-or-path> | drag:<key-or-path>:<dx>:<dy>" },
                { "name": "shot", "args": "[path] [--output path] [--json] [-q]", "desc": "Capture a native host screenshot (PNG via the host inspector), saves to Pictures/Screenshots by default" },
                { "name": "cdp-list", "desc": "Retired WebView2 CDP command; points to `udtk host`" },
                { "name": "host", "args": "[run|ping|tree|frames|bench [seconds] [--force]|shot [path]|hit <x> <y>|click <x> <y> [--force]|drag <x> <y> <dx> <dy>|desk <id> <field>=<value>...|quit]", "desc": "Inspect and drive the native desktop host (unidtk-ui) through its inspector door" },
                { "name": "autostart", "args": "[status|enable|disable]", "desc": "Manage the logon autostart task (UniDTK)" },
                { "name": "tasks", "args": "[status|register [name]|unregister <name>|cleanup-old]", "desc": "Manage Windows Task Scheduler tasks" },
                { "name": "prewarm", "args": "[--data <dir>]", "desc": "Sequentially warm UniDTK binaries, DX12/Intel driver DLLs, and redb files into the OS page cache" },
                { "name": "path", "args": "[status|ensure|remove]", "desc": "Check, register or remove the CLI directory in the User PATH" },
                { "name": "ota", "args": "[status|sign <installer> [--version X.Y.Z] [--notes TEXT] [--out PATH] [--key PATH]|verify <manifest>]", "desc": "Inspect OTA status, sign a GitHub Release ota-manifest.json with Ed25519, or verify a manifest" },
                { "name": "doc", "args": "[--check]", "desc": "Render the project book and open it in the browser; --check finds what rotted in it" },
                { "name": "build", "args": "[-windows|--windows] [-android|--android] [-forge|--forge] [-pack|--pack] [-j N]", "desc": "Build the release, make the installer, install and verify (no flag = both platforms; -forge uses the Zero-LLVM Forge backend; -pack stops after packaging without installing or restarting)" },
                { "name": "stop", "desc": "Stop the running app (graceful quit, then force) so its files can be replaced" },
                { "name": "run", "args": "[-windows|--windows] [-android|--android] [args...]", "desc": "Launch the app that sits next to this CLI (-android installs and starts the APK on a USB device)" },
                { "name": "help", "args": "[--json]", "desc": "Print the command reference (--json emits a machine-readable manifest)" },
    ])
}

fn cli_command_names() -> Vec<String> {
    cli_commands()
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["name"].as_str().map(str::to_string))
        .collect()
}

fn help_cmd(args: &[String]) -> Result<String, String> {
    let json_flag = args.iter().any(|a| a == "--json");
    if json_flag {
        let manifest = serde_json::json!({
            "protocol": 1,
            "cli_commands": cli_commands(),
            "app_commands": app_command_manifest(),
            "note": "app_commands is the application surface (its own inventory); write commands are declared but never served over the socket door.",
        });
        return Ok(serde_json::to_string_pretty(&manifest).unwrap_or_default());
    }

    Ok(help())
}


/// Locate the repository `.env`, which lives at the repository root next to the
/// project sources.
fn find_env_file() -> Option<std::path::PathBuf> {
    let mut dir = find_repo_root().unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    for _ in 0..3 {
        let candidate = dir.join(".env");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Load KEY=VALUE pairs from the repo `.env` (Telegram creds etc).
fn load_env() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(env_path) = find_env_file() else {
        return out;
    };
    if let Ok(text) = std::fs::read_to_string(&env_path) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"').to_string();
                if !k.is_empty() {
                    out.push((k.to_string(), v));
                }
            }
        }
    }
    out
}

/// Prune staged frontend resources that no longer exist in the source tree.
/// Tauri's resource copy only adds/overwrites files, so a renamed or deleted
/// module folder would otherwise linger in `target/<profile>/modules` and the
/// app would discover BOTH the old and the new widget (observed with
/// `yt-music` → `mp3-player`: the dead folder produced a second card).
///
/// Sources are the vertical-slice roots `modules/` and `folders/` (the old
/// `frontend/` prefix disappeared in the session 44 refactor; pointing at it
/// made every staged entry look stale and wiped the whole release tree).
fn prune_stale_resources(root: &std::path::Path, build_dir: &std::path::Path) {
    for name in ["modules", "folders"] {
        let staged = build_dir.join(name);
        let source = root.join(name);
        let Ok(entries) = std::fs::read_dir(&staged) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = match path.file_name() {
                Some(n) => n.to_owned(),
                None => continue,
            };
            if !source.join(&file_name).exists() {
                if std::fs::remove_dir_all(&path).is_ok() || std::fs::remove_file(&path).is_ok() {
                    eprintln!("pruned stale resource: {name}/{}", file_name.to_string_lossy());
                }
            }
        }
    }
}

/// udtk build — single canonical release build. With no platform flag both
/// platforms are built; `-windows` alone runs the NSIS install flow, `-android`
/// alone builds the APK without touching the running Windows app. Pass `-forge`
/// to compile through the Zero-LLVM Forge backend instead of LLVM `cargo`.
fn build_cmd(args: &[String]) -> Result<String, String> {
    let (jobs, platforms, _rest, parse) = parse_build_args(args);
    parse?;
    let root = find_repo_root().unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let mut out = String::new();
    if platforms.windows {
        out.push_str(&build_windows(&root, jobs, platforms.forge, platforms.pack)?);
        out.push('\n');
    }
    if platforms.android {
        out.push_str(&android::build_android(&root, jobs, platforms.forge)?);
    }
    Ok(out)
}

/// The Windows half of `udtk build`: `cargo build --release --bins` (or
/// `forge build --release --bins` when `-forge` is set), standalone NSIS
/// installer (`makensis`), and unless `-pack` is set: silent per-machine
/// install into `C:\Program Files\UniDTK`, SHA-256 verification, and live IPC
/// restart gate.
fn build_windows(root: &std::path::Path, jobs: Option<usize>, use_forge: bool, pack_only: bool) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("no current exe: {e}"))?;
    if exe.to_string_lossy().to_ascii_lowercase().contains("program files") {
        return Err(
            "udtk build cannot self-build from Program Files (ACL). Run it from the checkout's target\\windows\\release\\udtk.exe"
                .into(),
        );
    }
    // Verify Forge binary availability before stopping the running app so a
    // missing tool never leaves the desktop stopped without starting a build.
    if use_forge {
        find_forge_exe(root)?;
    }
    // 0. stop the running app so its DLLs unlock; a build that cannot stop it
    // would fail later with an opaque "os error 32" (skipped in -pack CI mode).
    if !pack_only {
        stop_cmd().map_err(|e| format!("cannot start the build: {e}"))?;
    }
    // relocate our own exe so cargo can relink it (os error 32 otherwise); the
    // guard puts it back on every way out that is not a successful build
    let mut held_exe = HeldExe::hold(&exe)?;
    // 1. build all native release binaries in one pass (zero Tauri)
    run_cargo_build_release(root, jobs, use_forge)?;
    eprintln!("build OK");
    // cargo placed a fresh udtk.exe at the canonical path; drop the renamed
    // placeholder so the installer packs the new CLI, not our running copy.
    held_exe.release_for_new_build();
    let release_dir = root.join("target/windows/release");
    let _ = std::fs::create_dir_all(&release_dir);
    let _ = std::fs::remove_file(release_dir.join("libmpv-2.dll"));
    let _ = std::fs::remove_file(release_dir.join("unidtk-xray-core.exe"));
    let _ = std::fs::remove_file(release_dir.join("onnxruntime.dll"));
    let _ = std::fs::remove_dir_all(release_dir.join("models"));
    let wintun_src = root.join("opt/singbox/wintun.dll");
    if wintun_src.exists() {
        let wintun_dst = release_dir.join("wintun.dll");
        let unchanged = matches!((sha256_of(&wintun_dst), sha256_of(&wintun_src)), (Ok(a), Ok(b)) if a == b);
        if !unchanged {
            std::fs::copy(&wintun_src, &wintun_dst)
                .map_err(|e| format!("cannot copy {}: {e}", wintun_src.display()))?;
        }
    } else if !release_dir.join("wintun.dll").exists() {
        return Err(format!("{} is missing and target/windows/release has no copy", wintun_src.display()));
    }
    let vpn_core_src = root.join("opt/singbox/sing-box.exe");
    if vpn_core_src.exists() {
        let vpn_core_dst = release_dir.join(unidtk_api::paths::VPN_CORE_EXE_NAME);
        let unchanged = matches!((sha256_of(&vpn_core_dst), sha256_of(&vpn_core_src)), (Ok(a), Ok(b)) if a == b);
        if !unchanged {
            std::fs::copy(&vpn_core_src, &vpn_core_dst)
                .map_err(|e| format!("cannot copy {}: {e}", vpn_core_src.display()))?;
        }
    }
    prune_stale_resources(&root, &release_dir);
    // 2. package standalone NSIS installer
    run_makensis(&root)?;
    let installer = find_installer(&root)
        .ok_or_else(|| "installer not found under target/windows/release/bundle/nsis".to_string())?;
    if pack_only {
        let sha256 = sha256_of(&installer).unwrap_or_default();
        return Ok(format!("package OK: {} (sha256 {sha256})\n", installer.display()));
    }
    // 3. install silently and prove by hashes
    let programs_dir = program_files_install_dir();
    run_installer_and_verify(&installer, &release_dir, &programs_dir)?;

    // 3. restart the freshly installed app and verify live IPC.
    // The scheduled task is the canonical restart path (same context as the
    // logon autostart), but Task Scheduler denies starting the group-principal
    // task from a medium-integrity shell (UAC-filtered token): `schtasks /run`
    // fails with "Access is denied". When that happens, spawn the installed
    // binary directly — same exe, same working directory, no console window.
    let task_start = std::process::Command::new("schtasks")
        .args(["/run", "/tn", "UniDTK"])
        .creation_flags(NO_WINDOW)
        .output();
    let task_ok = matches!(&task_start, Ok(out) if out.status.success());
    let mut restart_note = String::new();
    if !task_ok {
        let exe = programs_dir.join("unidtk.exe");
        if exe.is_file() {
            let _ = spawn_detached(
                std::process::Command::new(&exe)
                    .current_dir(&programs_dir)
                    .creation_flags(NO_WINDOW),
            );
            restart_note = "restart: task start denied (medium-integrity shell) — spawned the app directly\n".into();
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut ping = false;
    while std::time::Instant::now() < deadline {
        if ipc(json!({"cmd": command_inventory::SIMULATE_PING})).is_ok() {
            ping = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    if !ping {
        return Err("app did not answer on IPC within 30s after install (task restart and direct spawn both failed)".into());
    }

    let mut out = String::from("build to install to start to verify OK\n");
    out.push_str(&restart_note);
    match logs_cmd(&["logs".into(), "--level".into(), "ERROR".into()]) {
        Ok(logs) => out.push_str(&logs),
        Err(e) => out.push_str(&format!("(could not read ERROR log: {e})\n")),
    }
    Ok(out)
}

/// Locate the newly built NSIS installer under `target/windows/release/bundle/nsis/`.
fn find_installer(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let nsis_dir = root.join("target/windows/release/bundle/nsis");
    let Ok(entries) = std::fs::read_dir(&nsis_dir) else {
        return None;
    };
    // Old installers of earlier versions stay in this folder: take the newest.
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.ends_with("-setup.exe") && p.is_file()
        })
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// SHA-256 (lowercase hex) of a file via `certutil`.
fn sha256_of(path: &std::path::Path) -> Result<String, String> {
    let out = std::process::Command::new("certutil")
        .args(["-hashfile", &path.to_string_lossy(), "SHA256"])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("certutil failed: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .map(|l| l.trim())
        .find(|l| l.len() == 64 && l.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|h| h.to_ascii_lowercase())
        .ok_or_else(|| format!("could not parse certutil sha256 for {}", path.display()))
}

/// Run the installer `-S` and prove the install by comparing installed vs staged
/// hashes (NSIS silently skips locked files yet still returns exit 0).
fn run_installer_and_verify(
    installer: &std::path::Path,
    release_dir: &std::path::Path,
    install: &std::path::Path,
) -> Result<String, String> {
    // perMachine installers refuse an unelevated token with 740 (ERROR_ELEVATION_REQUIRED).
    // On this machine UAC is off, so a `RunAs` relaunch succeeds without a dialog.
    let is_740 = |e: &std::io::Error| e.raw_os_error() == Some(740);
    // A freshly written ~400 MB installer is routinely held for a few seconds by
    // antivirus / indexer scans right after makensis finishes; spawning it then
    // fails with a sharing violation (os error 32). Retry instead of failing.
    let mut status = std::process::Command::new(installer)
        .arg("/S")
        .creation_flags(NO_WINDOW)
        .status();
    for attempt in 1..=5 {
        match &status {
            Err(e) if e.raw_os_error() == Some(32) => {
                println!("installer busy (os error 32, fresh exe scan); retry {attempt}/5 in 3s");
                std::thread::sleep(Duration::from_secs(3));
                status = std::process::Command::new(installer)
                    .arg("/S")
                    .creation_flags(NO_WINDOW)
                    .status();
            }
            _ => break,
        }
    }
    // 740 can arrive either as a spawn error or as the process exit code.
    let mut elevated = false;
    match status {
        Ok(s) if s.success() => {}
        Ok(s) if !s.success() && s.code() == Some(740) => elevated = true,
        Ok(s) => return Err(format!("installer exited with {:?}", s.code())),
        Err(e) if is_740(&e) => elevated = true,
        Err(e) => return Err(format!("failed to run installer: {e}")),
    }
    if elevated {
        // `Start-Process -Wait` alone exits 0 whatever the installer returned; pass its code on,
        // so an install that could not write a file (another copy of the app started meanwhile)
        // fails here with the installer's code.
        let ps = format!(
            "$p = Start-Process -FilePath '{}' -ArgumentList '/S' -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
            installer.display()
        );
        let el = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .creation_flags(NO_WINDOW)
            .status()
            .map_err(|e| format!("failed to elevate installer: {e}"))?;
        if !el.success() {
            return Err(format!("elevated installer exited with {:?}", el.code()));
        }
    }
    // The installer packs `target/unidtk.exe` as of the makensis run; tauri may
    // relink the app once more around bundling, so the exact bytes in Program
    // Files are not bit-identical to the post-build target. What must hold: the
    // installed binary exists and is a fresh build (same size as the app we made,
    // and newer than anything installed before). If this dev checkout is also the
    // source of `target/unidtk.exe`, treat the loop as satisfied when the sizes
    // match; otherwise require the installed binary to be present and non-empty.
    let want_size = std::fs::metadata(release_dir.join("unidtk.exe"))
        .map(|m| m.len())
        .unwrap_or(0);
    if want_size == 0 {
        return Err("the staged unidtk.exe is missing or empty, so the install cannot be verified".into());
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let pf_m = install.join("unidtk.exe");
        match std::fs::metadata(&pf_m) {
            Ok(m) if m.len() == want_size => {
                break;
            }
            _ => {
                if std::time::Instant::now() > deadline {
                    return Err("installer ran but installed unidtk.exe is missing or wrong size".into());
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    for name in [
        "unidtk.exe",
        "udtk.exe",
        "vpn-helper.exe",
        "unidtk-ui.exe",
        unidtk_api::paths::TG_WORKER_EXE_NAME,
        "wintun.dll",
        unidtk_api::paths::VPN_CORE_EXE_NAME,
    ] {
        let (a, b) = (
            sha256_of(&install.join(name)).unwrap_or_default(),
            sha256_of(&release_dir.join(name)).unwrap_or_default(),
        );
        if a.is_empty() || a != b {
            return Err(format!("{name} did not update after install"));
        }
    }
    Ok("installed".into())
}

/// The running `udtk.exe` moved aside so cargo can relink it. Dropping the guard
/// moves it back unless a successful build replaced it (`release_for_new_build`),
/// so a failed step after the build, a `?` or a panic cannot leave
/// `target\windows\release` without a runnable CLI.
struct HeldExe {
    exe: std::path::PathBuf,
    held: std::path::PathBuf,
    keep_new: bool,
}

impl HeldExe {
    fn hold(exe: &std::path::Path) -> Result<Self, String> {
        let held = exe.with_file_name("udtk.exe.held");
        let _ = std::fs::remove_file(&held);
        std::fs::rename(exe, &held)
            .map_err(|e| format!("cannot move {} aside for the build: {e}", exe.display()))?;
        Ok(Self { exe: exe.to_path_buf(), held, keep_new: false })
    }

    /// The build produced the new CLI: the old copy is not needed any more.
    fn release_for_new_build(&mut self) {
        self.keep_new = true;
        let _ = std::fs::remove_file(&self.held);
    }
}

impl Drop for HeldExe {
    fn drop(&mut self) {
        if !self.keep_new && self.held.exists() {
            let _ = std::fs::remove_file(&self.exe);
            let _ = std::fs::rename(&self.held, &self.exe);
        }
    }
}

/// What `udtk stop` says about the processes left under the install directory
/// after it quit and killed them: nothing left is "stopped", anything left is an error.
fn stop_verdict(left: &[u32], killed: usize) -> Result<String, String> {
    if left.is_empty() {
        Ok(if killed == 0 { "stopped".into() } else { format!("stopped ({killed} process(es) had to be killed)") })
    } else {
        Err(format!("still running after quit and kill: pid {}", left.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")))
    }
}

/// Sends a session-local `WM_CLOSE` to the running native kernel window so it
/// flushes `unidtk.redb`/`unidtk_logs.redb`, removes the tray icon, and tears
/// down its supervised `unidtk-ui.exe` cleanly before exit.
fn request_kernel_graceful_close() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
    unsafe {
        let Ok(hwnd) = FindWindowW(w!("UniDTK_KernelWindow"), w!("UniDTK Kernel")) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok()
    }
}

/// `udtk stop` — graceful quit of the running app (its own quit path), then
/// force-kill anything from the install dir still holding DLLs open, then look
/// again: success is reported only when nothing of the install is left running.
fn stop_cmd() -> Result<String, String> {
    let install = install_dir();
    let is_native = host::probe_kernel_ping()
        .as_ref()
        .is_some_and(is_native_host_ping);
    let mut graceful = request_kernel_graceful_close();
    if !is_native && !graceful {
        graceful = host::quit().is_ok();
    }
    let grace_ms = if graceful { 5000 } else if is_native { 0 } else { 2500 };
    let deadline = std::time::Instant::now() + Duration::from_millis(grace_ms);
    let mut killed = 0usize;
    loop {
        let pids = list_processes_from(&install);
        if pids.is_empty() {
            break;
        }
        if std::time::Instant::now() > deadline {
            for pid in pids {
                let done = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .creation_flags(NO_WINDOW)
                    .output();
                if done.map(|o| o.status.success()).unwrap_or(false) {
                    killed += 1;
                }
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for def in SCHEDULER_TASKS {
        if def.elevated {
            let _ = std::process::Command::new("schtasks")
                .args(["/end", "/tn", def.name])
                .creation_flags(NO_WINDOW)
                .output();
        }
    }
    // A killed process takes a moment to leave the list; look again before judging.
    let mut left = list_processes_from(&install);
    for _ in 0..8 {
        if left.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
        left = list_processes_from(&install);
    }
    stop_verdict(&left, killed)
}

/// Desk-host image names a previous install may still be running under: the host was
/// `unidtk-desktop.exe` before the `unidtk-ui` rename. `udtk stop` clears them too, so the
/// first upgrade over an old install releases every file that install still holds open.
const LEGACY_HOST_EXE_NAMES: &[&str] = &["unidtk-desktop.exe"];

/// PIDs of processes whose executable lives under `dir`, plus a desk host still running
/// under one of `LEGACY_HOST_EXE_NAMES` (not including us).
fn list_processes_from(dir: &std::path::Path) -> Vec<u32> {
    let self_pid = std::process::id();
    let dir_str = format!("{}\\", dir.to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase());
    let legacy = LEGACY_HOST_EXE_NAMES
        .iter()
        .map(|name| format!("$_.Name -ieq '{}'", name.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(" -or ");
    let script = format!(
        "$p=Get-CimInstance Win32_Process | Where-Object {{ ($_.ExecutablePath -and $_.ExecutablePath.ToLower().StartsWith('{}')) -or ({legacy}) }} | Select-Object -ExpandProperty ProcessId; $p | Where-Object {{ $_ -ne {spid} }}",
        dir_str.replace('\'', "''"),
        spid = self_pid
    );
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(NO_WINDOW)
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

/// The platform and backend selection for `udtk build`: which native binaries
/// to produce in one pass and whether to drive the Zero-LLVM Forge backend
/// (`-forge`) instead of default LLVM `cargo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BuildPlatforms {
    windows: bool,
    android: bool,
    forge: bool,
    pack: bool,
}

/// Parse `-j N` (or `--jobs=N`), `-forge`/`--forge`, `-pack`/`--pack`, plus the
/// platform selectors out of `udtk build ...`. With no platform selector the
/// build covers both platforms.
fn parse_build_args(args: &[String]) -> (Option<usize>, BuildPlatforms, Vec<String>, Result<(), String>) {
    let mut jobs: Option<usize> = None;
    let mut windows = false;
    let mut android = false;
    let mut forge = false;
    let mut pack = false;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-j" | "--jobs" => match it.next() {
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n >= 1 => jobs = Some(n),
                    _ => {
                        return (
                            jobs,
                            BuildPlatforms { windows, android, forge, pack },
                            rest,
                            Err(format!("bad job count: {v}")),
                        )
                    }
                },
                None => {
                    return (
                        jobs,
                        BuildPlatforms { windows, android, forge, pack },
                        rest,
                        Err("`-j` requires a number".into()),
                    )
                }
            },
            "-windows" | "--windows" => windows = true,
            "-android" | "--android" => android = true,
            "-forge" | "--forge" => forge = true,
            "-pack" | "--pack" => pack = true,
            _ => rest.push(a.clone()),
        }
    }
    // No selector at all means "build both"; any selector narrows the build.
    if !windows && !android {
        windows = true;
        android = true;
    }
    (
        jobs,
        BuildPlatforms { windows, android, forge, pack },
        rest,
        Ok(()),
    )
}

/// The test engine for `udtk doctor -test` / `udtk doctor -check`.
///
/// `Auto` resolves to `Forge` when `find_forge_exe` succeeds and to `Cargo`
/// otherwise; `Cargo` and `Forge` force one backend explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestEngine {
    Auto,
    Cargo,
    Forge,
}

/// The parsed `-test` options: which engine to use, an optional job-count
/// override, and the package list (empty means the whole workspace).
#[derive(Clone, Debug, PartialEq, Eq)]
struct DoctorTestOpts {
    engine: TestEngine,
    jobs: Option<usize>,
    packages: Vec<String>,
}

/// Parses a job count, rejecting zero and non-integers.
fn parse_jobs(v: &str) -> Result<usize, String> {
    match v.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!("bad job count: '{v}' (expected an integer >= 1)")),
    }
}

/// Extracts the `-cargo` / `-forge` / `-j` / `-p` options from the doctor
/// argument list. Pure function: every decision the test runner needs is made
/// here so the behavior is unit-testable without spawning a process.
///
/// Accepts `-j N`, `--jobs N`, `-jN`, `--jobs=N`, `-p pkg`, `--package pkg`,
/// and `--package=pkg`. All other flags are section selectors handled by
/// `doctor_cmd` and are skipped here.
fn parse_doctor_test_args(args: &[String]) -> Result<DoctorTestOpts, String> {
    let mut cargo = false;
    let mut forge = false;
    let mut jobs: Option<usize> = None;
    let mut packages: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-cargo" | "--cargo" => cargo = true,
            "-forge" | "--forge" => forge = true,
            "-j" | "--jobs" => {
                i += 1;
                match args.get(i) {
                    Some(v) => jobs = Some(parse_jobs(v)?),
                    None => return Err(format!("`{a}` requires a number")),
                }
            }
            "-p" | "--package" => {
                i += 1;
                match args.get(i) {
                    Some(v) if !v.is_empty() => packages.push(v.clone()),
                    _ => return Err(format!("`{a}` requires a package name")),
                }
            }
            _ => {
                if let Some(v) = a.strip_prefix("--jobs=") {
                    jobs = Some(parse_jobs(v)?);
                } else if let Some(v) = a.strip_prefix("--package=") {
                    if v.is_empty() {
                        return Err("`--package=` requires a package name".into());
                    }
                    packages.push(v.to_string());
                } else if let Some(v) = a.strip_prefix("-j") {
                    // Combined `-jN` form; `--jobs` and bare `-j` are handled above.
                    if !v.is_empty() && !v.starts_with('-') && v.chars().all(|c| c.is_ascii_digit()) {
                        jobs = Some(parse_jobs(v)?);
                    }
                }
            }
        }
        i += 1;
    }
    if cargo && forge {
        return Err("cannot combine -cargo and -forge".into());
    }
    let engine = if forge {
        TestEngine::Forge
    } else if cargo {
        TestEngine::Cargo
    } else {
        TestEngine::Auto
    };
    Ok(DoctorTestOpts { engine, jobs, packages })
}

/// Resolves `Auto` to a concrete engine based on whether `forge.exe` was found.
fn resolve_test_engine(engine: TestEngine, forge_available: bool) -> TestEngine {
    match engine {
        TestEngine::Auto => {
            if forge_available {
                TestEngine::Forge
            } else {
                TestEngine::Cargo
            }
        }
        e => e,
    }
}

/// Builds the test command's argument vector for the resolved engine.
///
/// Pure function: `forge_available` stands in for `find_forge_exe` succeeding
/// so the `Auto` fallback is unit-testable. Forge defaults to `-j 2` (its
/// Turbo scheduler), cargo to `-j 1` (the thin-LTO OOM guard in
/// `.cargo/config.toml`). Packages replace `--workspace` with repeated `-p`.
fn doctor_test_args(opts: &DoctorTestOpts, forge_available: bool) -> (TestEngine, Vec<String>) {
    let engine = resolve_test_engine(opts.engine, forge_available);
    let default_jobs = match engine {
        TestEngine::Forge => 2,
        _ => 1,
    };
    let jobs = opts.jobs.unwrap_or(default_jobs);
    let mut args = vec!["test".to_string(), "--release".to_string()];
    if opts.packages.is_empty() {
        args.push("--workspace".to_string());
    } else {
        for pkg in &opts.packages {
            args.push("-p".to_string());
            args.push(pkg.clone());
        }
    }
    args.push("-j".to_string());
    args.push(jobs.to_string());
    (engine, args)
}

/// udtk run — launch the application that sits **next to this CLI**.
///
/// No searching the repository and no legacy name: the application and the CLI
/// always sit in one directory, the installed one (`C:\Program Files\UniDTK`) or
/// the built one (`target\windows\release` in a dev run). Launching "some" binary found
/// nearby is not allowed: that is exactly how an old `shell.exe` once started
/// from an already deleted `target`.
fn run_cmd(args: &[String]) -> Result<String, String> {
    // `-android` runs the APK on a USB device instead of the Windows app.
    if args.iter().any(|a| a == "-android" || a == "--android") {
        return android::run_android();
    }
    let install = install_dir();
    let exe = install.join("unidtk.exe");
    if !exe.is_file() {
        return Err(format!(
            "unidtk.exe not found next to udtk.exe ({}). Run 'udtk build' or install the app first.",
            install.display()
        ));
    }
    let envs = load_env();
    // `--debug` is gone: the native desktop host is always on.
    // Reject it loudly instead of forwarding an unknown flag to the app.
    if args.iter().skip(1).any(|a| a == "--debug" || a == "-d") {
        return Err(
            "`--debug` was removed: the native desktop host is always on — use `udtk doctor --host` / `udtk shot` directly"
                .to_string(),
        );
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.current_dir(&install);
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    for arg in args.iter().skip(1) {
        cmd.arg(arg);
    }
    cmd.creation_flags(NO_WINDOW);
    // The app logs to its own file; see `spawn_detached` for the caller's pipe.
    spawn_detached(&mut cmd).map_err(|e| format!("spawn failed: {e}"))?;
    Ok(format!("launched {}", exe.display()))
}

/// Location of the single Cargo project (`toolchain`), which also owns
/// the shared target directory.
fn find_toolchain() -> Option<std::path::PathBuf> {
    let mut dir = std::env::current_dir().unwrap_or_default();
    for _ in 0..4 {
        let candidate = dir.join("toolchain");
        if candidate.join("Cargo.toml").exists() {
            return Some(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

/// Resolves the Zero-LLVM `forge.exe` binary without hardcoded machine paths
/// (`r[install.no-absolute-paths]`): checks `%FORGE_HOME%\bin\forge.exe`,
/// repo-local `opt\forge\{bin\,}forge.exe`, `%USERPROFILE%\.forge\bin\forge.exe`,
/// and `PATH`.
pub(crate) fn find_forge_exe(root: &std::path::Path) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(home) = std::env::var("FORGE_HOME") {
        let h = PathBuf::from(home);
        candidates.push(h.join("bin").join("forge.exe"));
        candidates.push(h.join("forge.exe"));
    }
    let opt_forge = root.join("opt").join("forge");
    candidates.push(opt_forge.join("bin").join("forge.exe"));
    candidates.push(opt_forge.join("forge.exe"));
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".forge").join("bin").join("forge.exe"));
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Ok(found);
    }
    if let Ok(out) = std::process::Command::new("where.exe")
        .arg("forge.exe")
        .creation_flags(NO_WINDOW)
        .output()
    {
        if out.status.success() {
            if let Some(line) = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
            {
                let p = PathBuf::from(line);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Err(
        "forge.exe not found (checked %FORGE_HOME%\\bin, opt\\forge, %USERPROFILE%\\.forge\\bin, PATH); install Forge binaries or omit -forge"
            .into(),
    )
}

/// Resolves `FORGE_HOME` when not already set in the environment: prefers
/// repo-local `opt\forge` if it contains `backend\`, else `%USERPROFILE%\.forge`.
pub(crate) fn forge_home_for(root: &std::path::Path) -> Option<PathBuf> {
    if std::env::var_os("FORGE_HOME").is_some() {
        return None;
    }
    let opt_forge = root.join("opt").join("forge");
    if opt_forge.join("backend").is_dir() {
        return Some(opt_forge);
    }
    dirs::home_dir()
        .map(|h| h.join(".forge"))
        .filter(|d| d.join("backend").is_dir())
}

/// Builds all native release binaries (`unidtk`, `unidtk-ui`, `udtk`,
/// `unidtk-tg-worker`, `vpn-helper`) in one pass (zero Tauri). When `use_forge`
/// is true, invokes the Zero-LLVM `forge` driver with `FORGE_EXPERIMENTAL_WINDOWS=1`
/// and `FORGE_TURBO=true` instead of LLVM `cargo`.
///
/// `jobs` maps to `CARGO_BUILD_JOBS` and overrides `.cargo/config.toml`
/// (`[build] jobs`), which is what `udtk build -j N` uses.
fn run_cargo_build_release(root: &std::path::Path, jobs: Option<usize>, use_forge: bool) -> Result<String, String> {
    let toolchain = find_toolchain().ok_or("toolchain not found (run from repo root)")?;
    let envs = load_env();
    let (driver_label, mut cmd) = if use_forge {
        let forge = find_forge_exe(root)?;
        let mut c = std::process::Command::new(&forge);
        c.env("FORGE_EXPERIMENTAL_WINDOWS", "1");
        if std::env::var_os("FORGE_TURBO").is_none() {
            c.env("FORGE_TURBO", "true");
        }
        if let Some(home) = forge_home_for(root) {
            c.env("FORGE_HOME", home);
        }
        ("forge", c)
    } else {
        ("cargo", std::process::Command::new("cargo"))
    };
    cmd.current_dir(&toolchain)
        .args(["build", "--release", "--bins"]);
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    if std::env::var_os("RUST_MIN_STACK").is_none() {
        cmd.env("RUST_MIN_STACK", "134217728");
    }
    if let Some(n) = jobs {
        cmd.env("CARGO_BUILD_JOBS", n.to_string());
    }
    // Windows cargo always writes into `target/windows/release/`, symmetric
    // with `target/android/release/` for the Android build.
    cmd.env("CARGO_TARGET_DIR", toolchain.parent().unwrap_or(&toolchain).join("target").join("windows"));
    cmd.creation_flags(NO_WINDOW);
    let status = cmd.status().map_err(|e| format!("{driver_label} failed: {e}"))?;
    if status.success() {
        Ok(format!("{driver_label} build --release --bins OK"))
    } else {
        Err(format!(
            "{driver_label} build --release --bins failed (exit {:?})",
            status.code()
        ))
    }
}

fn find_makensis() -> Option<PathBuf> {
    if let Ok(out) = std::process::Command::new("where.exe")
        .arg("makensis.exe")
        .creation_flags(NO_WINDOW)
        .output()
    {
        if out.status.success() {
            if let Some(line) = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
            {
                let p = PathBuf::from(line);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let mut candidates = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(&local).join("tauri").join("NSIS").join("makensis.exe"));
        candidates.push(PathBuf::from(&local).join("NSIS").join("makensis.exe"));
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        candidates.push(PathBuf::from(pf86).join("NSIS").join("makensis.exe"));
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        candidates.push(PathBuf::from(pf).join("NSIS").join("makensis.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn run_makensis(root: &std::path::Path) -> Result<String, String> {
    let makensis = find_makensis().ok_or_else(|| {
        "makensis.exe not found (checked PATH, %LOCALAPPDATA%\\tauri\\NSIS, Program Files\\NSIS)"
            .to_string()
    })?;
    let windows_dir = root.join("toolchain").join("windows");
    let script = windows_dir.join("installer.nsi");
    if !script.is_file() {
        return Err(format!("NSIS script not found at {}", script.display()));
    }
    let bundle_dir = root
        .join("target")
        .join("windows")
        .join("release")
        .join("bundle")
        .join("nsis");
    std::fs::create_dir_all(&bundle_dir)
        .map_err(|e| format!("cannot create {}: {e}", bundle_dir.display()))?;
    let version = std::fs::read_to_string(root.join("toolchain").join("Cargo.toml"))
        .ok()
        .and_then(|s| {
            s.lines()
                .take_while(|l| !l.trim_start().starts_with("[dependencies]") && !l.trim_start().starts_with("[[bin]]"))
                .find_map(|l| l.trim().strip_prefix("version = "))
                .map(|v| v.trim().trim_matches('"').to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let ver_define = format!("/DPRODUCT_VERSION={version}");
    let status = std::process::Command::new(&makensis)
        .current_dir(&windows_dir)
        .args(["/V2", &ver_define, "installer.nsi"])
        .creation_flags(NO_WINDOW)
        .status()
        .map_err(|e| format!("failed to execute {}: {e}", makensis.display()))?;
    if status.success() {
        Ok("makensis OK".into())
    } else {
        Err(format!("makensis failed (exit {:?})", status.code()))
    }
}

/// Builds the ordered list of files for `udtk prewarm`, strictly ordered by
/// cold-boot critical path (`unidtk.exe` -> `unidtk-ui.exe` -> `unidtk.redb`
/// -> VPN binaries -> DX12/DComp DLLs -> Intel GPU driver DLLs -> `unidtk_logs.redb` last).
fn build_prewarm_file_list(
    install: &std::path::Path,
    data_dir: &std::path::Path,
    system_root: &std::path::Path,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = vec![
        install.join("unidtk.exe"),
        install.join("unidtk-ui.exe"),
        data_dir.join("unidtk.redb"),
        install.join("vpn-helper.exe"),
        install.join(unidtk_api::paths::VPN_CORE_EXE_NAME),
        install.join("wintun.dll"),
    ];

    let system32 = system_root.join("System32");
    for dll in ["dxgi.dll", "d3d12.dll", "D3D12Core.dll", "dcomp.dll", "D3DSCache.dll"] {
        files.push(system32.join(dll));
    }

    // Warm the active Intel DX12 user-mode driver DLLs (newest iigd_dch* package).
    let repo_dir = system32.join("DriverStore").join("FileRepository");
    if let Ok(entries) = std::fs::read_dir(&repo_dir) {
        let mut intel_dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                if !name.starts_with("iigd_dch") {
                    return None;
                }
                let path = e.path();
                if !path.is_dir() {
                    return None;
                }
                let modified = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                Some((modified, path))
            })
            .collect();
        intel_dirs.sort_by(|a, b| b.0.cmp(&a.0));
        if let Some((_, driver_dir)) = intel_dirs.first() {
            for dll in [
                "igd12umd64.dll",
                "igd12um64xel.dll",
                "igc64.dll",
                "igdgmm64.dll",
                "igdgmm2_64.dll",
                "igdext64.dll",
                "igdinfo64.dll",
                "igd12dxva64.dll",
                "igddxvacommon64.dll",
            ] {
                files.push(driver_dir.join(dll));
            }
        }
    }

    // Defer the log database until after the desktop/DX12/VPN critical path.
    files.push(data_dir.join("unidtk_logs.redb"));

    // Warm the lazy on-demand Telegram worker and its TDLib/OpenSSL DLLs last:
    // TDLib stays unloaded at boot until the user opens Telegram.
    for file in [
        unidtk_api::paths::TG_WORKER_EXE_NAME,
        "tdjson.dll",
        "libcrypto-3-x64.dll",
        "libssl-3-x64.dll",
    ] {
        files.push(install.join(file));
    }
    files
}

/// `udtk prewarm [--data <dir>]` — reads UniDTK binaries, DX12/Intel GPU driver
/// DLLs, and redb databases into the Windows OS Page Cache without
/// `FILE_FLAG_SEQUENTIAL_SCAN` so cache pages stay resident across logon.
/// Intended to run as a `SYSTEM` task on `<BootTrigger>` and Fast Startup
/// (`BootType=1` `<EventTrigger>`), strictly read-only.
fn prewarm_cmd(args: &[String]) -> Result<String, String> {
    use std::os::windows::fs::OpenOptionsExt;

    let started = std::time::Instant::now();
    let data_dir = args
        .iter()
        .position(|a| a == "--data")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .unwrap_or_else(unidtk_api::paths::data_dir_view);

    let install = install_dir();
    let system_root = PathBuf::from(
        std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string()),
    );
    let files = build_prewarm_file_list(&install, &data_dir, &system_root);

    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total_bytes: u64 = 0;
    let mut warmed_files: usize = 0;

    for path in files {
        // Strictly read-only with default cache policy (`0`, no FILE_FLAG_SEQUENTIAL_SCAN)
        // so Windows keeps the warmed pages in standby/working cache instead of evicting them.
        let Ok(mut file) = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_ALL)
            .custom_flags(0)
            .open(&path)
        else {
            continue;
        };
        let mut read_any = false;
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 {
                break;
            }
            total_bytes += n as u64;
            read_any = true;
        }
        if read_any {
            warmed_files += 1;
        }
    }

    let mb = total_bytes as f64 / (1024.0 * 1024.0);
    let elapsed_ms = started.elapsed().as_millis();
    Ok(format!(
        "prewarmed {warmed_files} file(s), {mb:.1} MiB in {elapsed_ms} ms"
    ))
}

/// Scheduled task definitions
struct TaskDef {
    name: &'static str,
    xml_filename: &'static str,
    description: &'static str,
    elevated: bool,
}

const SCHEDULER_TASKS: &[TaskDef] = &[
    TaskDef {
        name: "UniDTK",
        xml_filename: "UniDTKTask.xml",
        description: "UniDTK logon autostart",
        elevated: false,
    },
    TaskDef {
        name: "UniDTKPrewarm",
        xml_filename: "UniDTKPrewarmTask.xml",
        description: "Boot-time OS page cache warmer",
        elevated: true,
    },
    TaskDef {
        name: "UniDTKSingbox",
        xml_filename: "UniDTKSingboxTask.xml",
        description: "VPN Sing-Box helper",
        elevated: true,
    },
    TaskDef {
        name: "UniDTKVpnStop",
        xml_filename: "UniDTKVpnStopTask.xml",
        description: "VPN stop helper",
        elevated: true,
    },
    TaskDef {
        name: "UniDTKVpnBoot",
        xml_filename: "UniDTKVpnBootTask.xml",
        description: "Boot-time VPN core pre-starter",
        elevated: true,
    },
];

const OBSOLETE_TASKS: &[&str] = &[
    "NothingWallpaper",
    "NothingWallpaperSingbox",
    "NothingWallpaperVpnStop",
    "NothingWallpaperXray",
];

/// `udtk doc` — the project's `rustup doc`. The source is the installed copy, else
/// the checkout; the HTML goes to the cache because Program Files is read-only.
/// `--check` needs the checkout, since it compares the book with the sources.
fn doc_cmd(args: &[String]) -> Result<String, String> {
    if args.iter().any(|a| a == "--check") {
        return doc_check();
    }
    let installed = install_dir().join("book");
    let source = if installed.join("README.md").exists() {
        installed
    } else {
        find_repo_root().ok_or("the book is neither installed nor in a checkout")?
    };
    // One component per join: explorer.exe cannot parse a path that mixes `/`
    // and `\`, and opens the Documents folder instead of the page.
    let output = dirs::data_local_dir()
        .ok_or("no local data directory")?
        .join("UniDTK")
        .join("cache")
        .join("book");
    let index = book::build(&source, &output)?;
    std::process::Command::new("explorer")
        .arg(&index)
        .spawn()
        .map_err(|e| format!("cannot open {}: {e}", index.display()))?;
    Ok(format!("Book: {}", index.display()))
}

fn doc_check() -> Result<String, String> {
    let root = find_repo_root().ok_or("udtk doc --check needs a checkout")?;
    let problems = book::check(&root, &cli_command_names());
    if problems.is_empty() {
        Ok("book: ok".to_string())
    } else {
        Err(format!("book: {} problem(s)
{}", problems.len(), problems.join("
")))
    }
}

/// A source tree has the kernel sources; an installed copy has only the task templates.
fn is_source_tree(dir: &std::path::Path) -> bool {
    dir.join("core/kernel/main.rs").exists()
}

fn in_source_checkout() -> bool {
    find_repo_root().is_some_and(|root| is_source_tree(&root))
}

fn find_repo_root() -> Option<std::path::PathBuf> {
    let mut dir = std::env::current_dir().unwrap_or_default();
    for _ in 0..6 {
        if dir.join("scheduler-tasks").exists() || dir.join("core/kernel/main.rs").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            break;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        for _ in 0..6 {
            if dir.join("scheduler-tasks").exists() || dir.join("core/kernel/main.rs").exists() {
                return Some(dir);
            }
            if !dir.pop() {
                break;
            }
        }
    }
    None
}

/// The directory that holds the program and its binaries.
///
/// The tasks start the application and the VPN helper **from where they are
/// installed**, so the substitution follows the CLI's own directory:
/// `C:\Program Files\UniDTK` in the installed copy, `target\windows\release` in a dev
/// run. The task templates hold no hardcoded absolute paths.
fn install_dir() -> std::path::PathBuf {
    unidtk_api::paths::install_dir()
}

/// `C:\Program Files\UniDTK`, where the NSIS installer puts the program in
/// perMachine mode. `udtk build` needs this explicit path to verify the install
/// in a dev run, where the CLI itself lies in `target\windows\release` with no installed
/// application next to it.
fn program_files_install_dir() -> std::path::PathBuf {
    let root = std::env::var("PROGRAMFILES")
        .or_else(|_| std::env::var("ProgramW6432"))
        .unwrap_or_else(|_| "C:\\Program Files".into());
    std::path::Path::new(&root).join("UniDTK")
}

/// The task template directory: a resource next to the program, or in a
/// checkout the repository's directory, so an edited template applies at once,
/// without a rebuild.
fn task_templates_dir() -> Option<std::path::PathBuf> {
    let installed = install_dir().join("scheduler-tasks");
    if installed.is_dir() {
        return Some(installed);
    }
    find_repo_root()
        .map(|root| root.join("scheduler-tasks"))
        .filter(|dir| dir.is_dir())
}

fn prepare_task_xml(raw_xml: &str, install_dir: &std::path::Path) -> String {
    let install_str = install_dir.to_string_lossy();
    let data_dir = unidtk_api::paths::data_dir_view();
    let data_str = data_dir.to_string_lossy();
    let current_user = std::env::var("USERNAME").unwrap_or_else(|_| "admin".into());

    let mut content = raw_xml
        .replace("@INSTALL_DIR@", &install_str)
        .replace("@DATA_DIR@", &data_str);
    if current_user != "admin" {
        content = content.replace("<UserId>admin</UserId>", &format!("<UserId>{current_user}</UserId>"));
    }
    content
}

fn is_task_registered(task_name: &str) -> bool {
    if std::process::Command::new("schtasks")
        .args(["/query", "/tn", task_name])
        .creation_flags(NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return true;
    }
    // SYSTEM-owned tasks (such as `UniDTKPrewarm`, principal S-1-5-18) deny
    // unelevated `schtasks /query`, whereas missing tasks return NotFound on
    // the backing task file in `%SystemRoot%\System32\Tasks`.
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let task_file = std::path::Path::new(&system_root)
        .join("System32")
        .join("Tasks")
        .join(task_name.trim_start_matches('\\'));
    match std::fs::metadata(&task_file) {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

fn write_task_xml_file(path: &std::path::Path, xml_str: &str) -> std::io::Result<()> {
    let mut content = xml_str.to_string();
    if content.contains("encoding=\"UTF-8\"") {
        content = content.replace("encoding=\"UTF-8\"", "encoding=\"UTF-16\"");
    }
    let mut bytes = vec![0xFF, 0xFE]; // UTF-16 LE BOM
    for u in content.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(path, bytes)
}

fn register_task_by_def(def: &TaskDef, install_dir: &std::path::Path) -> Result<String, String> {
    let templates = task_templates_dir()
        .ok_or("scheduler-tasks directory not found (neither next to the app nor in the checkout)")?;
    let xml_path = templates.join(def.xml_filename);
    if !xml_path.exists() {
        return Err(format!("Task XML not found at {}", xml_path.display()));
    }
    let raw = std::fs::read_to_string(&xml_path)
        .map_err(|e| format!("Failed to read {}: {e}", xml_path.display()))?;
    let prepared = prepare_task_xml(&raw, install_dir);

    let temp_xml = std::env::temp_dir().join(format!("unidtk_task_{}.xml", def.name));
    write_task_xml_file(&temp_xml, &prepared)
        .map_err(|e| format!("Failed to write temp XML {}: {e}", temp_xml.display()))?;

    let output = std::process::Command::new("schtasks")
        .args(["/create", "/tn", def.name, "/xml", &temp_xml.to_string_lossy(), "/f"])
        .output()
        .map_err(|e| format!("Failed to execute schtasks: {e}"))?;

    let _ = std::fs::remove_file(&temp_xml);

    if output.status.success() {
        return Ok(format!("Task '{}' registered successfully.", def.name));
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let temp_xml = std::env::temp_dir().join(format!("unidtk_task_{}.xml", def.name));
    let _ = write_task_xml_file(&temp_xml, &prepare_task_xml(&raw, install_dir));
    let ps_cmd = format!(
        "Start-Process schtasks.exe -ArgumentList '/create /tn {} /xml \"\"{}\"\" /f' -Verb RunAs -Wait",
        def.name,
        temp_xml.display()
    );
    let el_out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .creation_flags(NO_WINDOW)
        .output();
    let _ = std::fs::remove_file(&temp_xml);
    if el_out.map(|o| o.status.success()).unwrap_or(false) && is_task_registered(def.name) {
        return Ok(format!("Task '{}' registered successfully (elevated).", def.name));
    }

    Err(format!("Failed to register '{}': {stderr}", def.name))
}

fn unregister_task_by_name(name: &str) -> Result<String, String> {
    let output = std::process::Command::new("schtasks")
        .args(["/delete", "/tn", name, "/f"])
        .output()
        .map_err(|e| format!("Failed to execute schtasks: {e}"))?;

    if output.status.success() {
        return Ok(format!("Task '{name}' deleted."));
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let ps_cmd = format!(
        "Start-Process schtasks.exe -ArgumentList '/delete /tn {} /f' -Verb RunAs -Wait",
        name
    );
    let el_out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .creation_flags(NO_WINDOW)
        .output();
    if el_out.map(|o| o.status.success()).unwrap_or(false) && !is_task_registered(name) {
        Ok(format!("Task '{name}' deleted (elevated)."))
    } else {
        Err(format!("Failed to delete '{name}': {stderr}"))
    }
}

fn tasks_cmd(args: &[String]) -> Result<String, String> {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "status" | "list" => {
            let mut out = String::new();
            out.push_str("UniDTK Scheduled Tasks\n======================\n");
            for def in SCHEDULER_TASKS {
                let reg = is_task_registered(def.name);
                let state_str = if reg { "OK (Registered)" } else { "MISSING" };
                let type_str = if def.elevated { "Elevated" } else { "Unelevated" };
                out.push_str(&format!("{:<16} [{}] ({}, {})\n", def.name, state_str, def.description, type_str));
            }
            let mut obs_found = Vec::new();
            for &obs in OBSOLETE_TASKS {
                if is_task_registered(obs) {
                    obs_found.push(obs);
                }
            }
            if !obs_found.is_empty() {
                out.push_str("\n[!] Obsolete tasks detected (from older version):\n");
                for obs in obs_found {
                    out.push_str(&format!("    - {obs}\n"));
                }
                out.push_str("    Run 'udtk tasks cleanup-old' to remove them.\n");
            }
            Ok(out)
        }
        "register" => {
            // The tasks always start the installed copy (Program Files), even
            // when the CLI runs from `target\windows\release`: a development path never
            // reaches the scheduler. Nothing is copied anywhere; a second copy of
            // the same binary next to the data would drift to another version.
            let install = program_files_install_dir();
            if !install.join("vpn-helper.exe").is_file() {
                return Err(format!(
                    "vpn-helper.exe is not next to the app ({}). Run 'udtk build' or install the app first.",
                    install.display()
                ));
            }
            let target = args.get(2).map(|s| s.as_str()).unwrap_or("all");
            let mut results = Vec::new();
            // Registration errors must reach the exit code: the NSIS installer
            // runs this command via nsExec and checks its exit status — a
            // swallowed failure looked like a successful install while the
            // autostart task was silently missing.
            let mut failed = false;
            for def in SCHEDULER_TASKS {
                if target == "all" || target.eq_ignore_ascii_case(def.name) || (target == "autostart" && def.name == "UniDTK") {
                    match register_task_by_def(def, &install) {
                        Ok(msg) => results.push(msg),
                        Err(e) => {
                            failed = true;
                            results.push(e);
                        }
                    }
                }
            }
            if results.is_empty() {
                return Err(format!("Unknown task name '{target}'. Available: all, UniDTK, UniDTKPrewarm, UniDTKSingbox, UniDTKVpnStop, UniDTKVpnBoot"));
            }
            let report = results.join("\n");
            if failed {
                return Err(report);
            }
            Ok(report)
        }
        "unregister" => {
            let target = args.get(2).ok_or("usage: udtk tasks unregister <all|task-name>")?;
            let mut results = Vec::new();
            for def in SCHEDULER_TASKS {
                if target == "all" || target.eq_ignore_ascii_case(def.name) || (target == "autostart" && def.name == "UniDTK") {
                    match unregister_task_by_name(def.name) {
                        Ok(msg) => results.push(msg),
                        Err(e) => results.push(e),
                    }
                }
            }
            if results.is_empty() {
                return Err(format!("Unknown task name '{target}'"));
            }
            Ok(results.join("\n"))
        }
        "cleanup-old" => {
            let mut results = Vec::new();
            for &obs in OBSOLETE_TASKS {
                if is_task_registered(obs) {
                    match unregister_task_by_name(obs) {
                        Ok(msg) => results.push(msg),
                        Err(e) => results.push(e),
                    }
                }
            }
            if results.is_empty() {
                Ok("No obsolete tasks found.".into())
            } else {
                Ok(results.join("\n"))
            }
        }
        other => Err(format!("unknown tasks subcommand: {other}\nUsage: udtk tasks [status|register [name]|unregister <name>|cleanup-old]")),
    }
}

fn autostart_cmd(args: &[String]) -> Result<String, String> {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "status" => {
            let reg = is_task_registered("UniDTK");
            if reg {
                Ok("Autostart: ENABLED (task 'UniDTK' is registered in Task Scheduler)".into())
            } else {
                Ok("Autostart: DISABLED (task 'UniDTK' is not registered). Run 'udtk autostart enable' to enable.".into())
            }
        }
        "enable" | "on" => {
            let install = program_files_install_dir();
            let def = &SCHEDULER_TASKS[0]; // UniDTK task
            register_task_by_def(def, &install)
        }
        "disable" | "off" => {
            unregister_task_by_name("UniDTK")
        }
        other => Err(format!("unknown autostart subcommand: {other}\nUsage: udtk autostart [status|enable|disable]")),
    }
}

/// One PATH entry as it is compared: trimmed, no trailing backslash, no case.
fn normalized_path_entry(entry: &str) -> String {
    entry.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase()
}

/// Whether `dir` is one of the entries of `path_var`. An entry that merely contains
/// the directory in its name (`...\UniDTK2`) is another directory.
fn path_has_dir(path_var: &str, dir: &str) -> bool {
    let wanted = normalized_path_entry(dir);
    path_var.split(';').any(|entry| normalized_path_entry(entry) == wanted)
}

/// `path_var` without any entry that is `dir`.
fn path_without_dir(path_var: &str, dir: &str) -> String {
    let wanted = normalized_path_entry(dir);
    path_var
        .split(';')
        .filter(|entry| !entry.trim().is_empty() && normalized_path_entry(entry) != wanted)
        .collect::<Vec<_>>()
        .join(";")
}

/// `path_var` with `dir` as its last entry, unless it already is one.
fn path_with_dir(path_var: &str, dir: &str) -> String {
    if path_has_dir(path_var, dir) {
        return path_var.to_string();
    }
    let base = path_var.trim_end_matches(';');
    if base.is_empty() { dir.to_string() } else { format!("{base};{dir}") }
}

fn run_powershell(script: &str) -> Result<String, String> {
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to run powershell: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n']).to_string())
}

/// The User PATH as stored in the registry, with `%VARIABLES%` left unexpanded.
/// The PATH of this process is not it: it is a copy taken when the shell started.
fn user_path_raw() -> Result<String, String> {
    run_powershell(
        "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment'); \
         $k.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)",
    )
}

fn ensure_dir_in_user_path(dir: &std::path::Path) -> Result<bool, String> {
    let dir_str = dir.to_str().ok_or("Invalid path")?;
    let old = user_path_raw()?;
    if path_has_dir(&old, dir_str) {
        return Ok(false);
    }
    write_user_path(&path_with_dir(&old, dir_str))?;
    Ok(true)
}

/// Take `dir` out of the User PATH. `Ok(false)`: it was not there.
fn remove_dir_from_user_path(dir: &std::path::Path) -> Result<bool, String> {
    let dir_str = dir.to_str().ok_or("Invalid path")?;
    let old = user_path_raw()?;
    if !path_has_dir(&old, dir_str) {
        return Ok(false);
    }
    write_user_path(&path_without_dir(&old, dir_str))?;
    Ok(true)
}

fn write_user_path(new: &str) -> Result<(), String> {
    // Written to the registry with the value kind it already has (usually
    // REG_EXPAND_SZ, which a plain SetEnvironmentVariable would turn into REG_SZ),
    // then an environment change is broadcast, so programs started afterwards see it.
    // Setting and clearing a throwaway variable is what makes .NET send the broadcast.
    run_powershell(&format!(
        "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); \
         $kind = $k.GetValueKind('Path'); $k.SetValue('Path', '{}', $kind); \
         [Environment]::SetEnvironmentVariable('UDTK_PATH_REFRESH', '1', 'User'); \
         [Environment]::SetEnvironmentVariable('UDTK_PATH_REFRESH', $null, 'User')",
        new.replace('\'', "''")
    ))?;
    Ok(())
}

fn path_cmd(args: &[String]) -> Result<String, String> {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
    // Only the installed copy (Program Files) goes on PATH, wherever the CLI
    // was started from: a dev build from `target/windows/release` never does. No copies
    // of `udtk.exe` in the data directory: two copies drift apart in version.
    let bin_dir = program_files_install_dir();
    match sub {
        "status" | "check" => {
            // The registry's User PATH, not this process's copy of it: a directory added
            // a moment ago is in the first and not yet in the second.
            let user_path = user_path_raw()?;
            let bin_str = bin_dir.to_string_lossy();
            let in_user_path = path_has_dir(&user_path, &bin_str);
            let in_this_process = path_has_dir(&std::env::var("PATH").unwrap_or_default(), &bin_str);
            let udtk_exists = bin_dir.join("udtk.exe").exists();
            if in_user_path {
                let note = if in_this_process { "" } else { "\n  (this shell started before it was added: open a new one)" };
                Ok(format!("UniDTK CLI directory is in User PATH:\n  {}\n  udtk.exe present: {udtk_exists}{note}", bin_dir.display()))
            } else {
                Ok(format!("UniDTK CLI directory is NOT in User PATH:\n  {}\n  Run 'udtk path ensure' to add it.", bin_dir.display()))
            }
        }
        "ensure" | "add" => {
            if !bin_dir.join("udtk.exe").is_file() {
                return Err(format!("udtk.exe not found at {}", bin_dir.display()));
            }
            let added = ensure_dir_in_user_path(&bin_dir)?;
            let what = if added { "Added" } else { "Already in" };
            Ok(format!("{what} User PATH:\n  {}", bin_dir.display()))
        }
        "remove" | "rm" => {
            let removed = remove_dir_from_user_path(&bin_dir)?;
            let what = if removed { "Removed from" } else { "Was not in" };
            Ok(format!("{what} User PATH:\n  {}", bin_dir.display()))
        }
        other => Err(format!("unknown path subcommand: {other}\nUsage: udtk path [status|ensure|remove]")),
    }
}

fn run_cargo_check() -> (bool, String) {
    let mut dir = std::env::current_dir().unwrap_or_default();
    let mut toolchain = None;
    for _ in 0..6 {
        let candidate = dir.join("toolchain");
        if candidate.join("Cargo.toml").exists() {
            toolchain = Some(candidate);
            break;
        }
        if !dir.pop() {
            break;
        }
    }
    let toolchain = match toolchain {
        Some(t) => t,
        None => return (false, "toolchain not found".to_string()),
    };
    let envs = load_env();
    let mut cmd = std::process::Command::new("cargo");
    // The whole workspace: a crate that no binary uses yet must compile too.
    cmd.current_dir(&toolchain).args(["check", "--workspace"]);
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    match cmd.output() {
        Ok(output) => {
            let success = output.status.success();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let summary = if success {
                "cargo check: OK (backend compiles cleanly)".to_string()
            } else {
                format!("cargo check: FAILED\n{}", stderr.trim())
            };
            (success, summary)
        }
        Err(e) => (false, format!("cargo check: failed to run cargo: {e}")),
    }
}

const ALLOWED_DOCTOR_FLAGS: &[&str] = &[
    "-kernel", "--kernel",
    "-modules", "--modules",
    "-ping", "--ping",
    "-env", "--env",
    "-check", "--check",
    "-test", "--test",
    "-cargo", "--cargo",
    "-forge", "--forge",
    "-j", "--jobs",
    "-p", "--package",
    "-quick", "--quick",
    "-simulate", "--simulate",
    "-all", "--all",
];

/// Whether `arg` is a valid `udtk doctor` flag, including the value-carrying
/// forms `-jN`, `--jobs=N` and `--package=<pkg>` (a separate value after
/// `-j`/`--jobs`/`-p`/`--package` is skipped by the loop in `doctor_cmd`).
fn is_allowed_doctor_flag(arg: &str) -> bool {
    if ALLOWED_DOCTOR_FLAGS.contains(&arg) {
        return true;
    }
    if arg.starts_with("--jobs=") || arg.starts_with("--package=") {
        return true;
    }
    // Combined `-jN` form.
    arg.starts_with("-j") && arg.len() > 2 && arg[2..].chars().all(|c| c.is_ascii_digit())
}

/// Whether the flag consumes the following argument as its value.
fn doctor_flag_takes_value(arg: &str) -> bool {
    matches!(arg, "-j" | "--jobs" | "-p" | "--package")
}

/// Runs the release test suite for `udtk doctor -test`.
///
/// Parses the engine options, requires a checkout (`find_repo_root`), resolves
/// `forge.exe` for `Forge`/`Auto`, and streams the child's output directly via
/// `.status()` so the live test log reaches the caller's terminal. Returns
/// `Err` on a non-zero exit so `udtk` itself exits non-zero.
fn doctor_test(args: &[String]) -> Result<String, String> {
    let opts = parse_doctor_test_args(args)?;
    let root = find_repo_root().ok_or("udtk doctor -test needs a checkout (repo root not found)")?;
    let toolchain = find_toolchain().ok_or("toolchain not found (run from repo root)")?;
    let forge_available = find_forge_exe(&root).is_ok();
    let (engine, test_args) = doctor_test_args(&opts, forge_available);
    let envs = load_env();
    let (driver_label, mut cmd) = match engine {
        TestEngine::Forge => {
            let forge = find_forge_exe(&root)?;
            let mut c = std::process::Command::new(&forge);
            c.env("FORGE_EXPERIMENTAL_WINDOWS", "1");
            c.env("FORGE_TURBO", "true");
            if let Some(home) = forge_home_for(&root) {
                c.env("FORGE_HOME", home);
            }
            ("forge", c)
        }
        _ => ("cargo", std::process::Command::new("cargo")),
    };
    cmd.current_dir(&toolchain).args(&test_args);
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    if std::env::var_os("RUST_MIN_STACK").is_none() {
        cmd.env("RUST_MIN_STACK", "134217728");
    }
    let shown = format!("{driver_label} {}", test_args.join(" "));
    println!("udtk doctor -test: running `{shown}` ...");
    let status = cmd.status().map_err(|e| format!("failed to run {shown}: {e}"))?;
    if status.success() {
        Ok(format!("{shown}: OK"))
    } else {
        Err(format!(
            "{shown}: FAILED (exit {})",
            status.code().map(|c| c.to_string()).unwrap_or_else(|| "unknown".to_string())
        ))
    }
}

/// The `-check` section on the Zero-LLVM backend: `forge check --workspace`
/// with the same environment `udtk build -forge` uses.
fn run_forge_check() -> (bool, String) {
    let root = match find_repo_root() {
        Some(r) => r,
        None => return (false, "forge check: repo root not found (run from a checkout)".to_string()),
    };
    let forge = match find_forge_exe(&root) {
        Ok(f) => f,
        Err(e) => return (false, format!("forge check: {e}")),
    };
    let toolchain = match find_toolchain() {
        Some(t) => t,
        None => return (false, "forge check: toolchain not found (run from repo root)".to_string()),
    };
    let envs = load_env();
    let mut cmd = std::process::Command::new(&forge);
    cmd.current_dir(&toolchain)
        .args(["check", "--workspace"])
        .env("FORGE_EXPERIMENTAL_WINDOWS", "1")
        .env("FORGE_TURBO", "true");
    for (k, v) in &envs {
        cmd.env(k, v);
    }
    match cmd.output() {
        Ok(output) => {
            let success = output.status.success();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let summary = if success {
                "forge check: OK (backend compiles cleanly)".to_string()
            } else {
                format!("forge check: FAILED\n{}", stderr.trim())
            };
            (success, summary)
        }
        Err(e) => (false, format!("forge check: failed to run forge: {e}")),
    }
}


/// The `-env` section, derived from the modules' dependency manifests.
///
/// No file, task or model name is written here: every `DynamicLibrary`,
/// `Executable`, `ModelAsset` and `WindowsTask` a module declares via
/// `Module::dependencies()` is reported, with the manifest severity deciding
/// between FAIL and WARNING. This is the presence-only twin of the deep
/// `-modules` phase (PE validation, smoke probes), which reads the same
/// manifest. Returns the failure count plus the report text.
fn run_env_section() -> (usize, String) {
    let manifest = kernel_cli_manifest();
    let mut out = String::new();
    let mut failures = 0usize;
    out.push_str("dependencies & DLLs:\n");
    for dep in &manifest.dependencies {
        let check = format!("{}:dep:{}", dep.module, dep.id);
        let mandatory = dep.severity == "mandatory";
        match dep.kind.as_str() {
            "dll" => {
                let file_name = dep.file_name.as_deref().unwrap_or("");
                match unidtk_api::paths::resolve_binary(file_name) {
                    Some(path) => {
                        let missing: Vec<&str> = dep
                            .companions
                            .iter()
                            .map(String::as_str)
                            .filter(|c| unidtk_api::paths::resolve_binary(c).is_none())
                            .collect();
                        if missing.is_empty() {
                            out.push_str(&format!(
                                "  {check}: OK ({} at {})\n",
                                file_name,
                                path.display()
                            ));
                        } else {
                            let msg = format!(
                                "{check}: present, but companions missing: {}",
                                missing.join(", ")
                            );
                            if mandatory {
                                out.push_str(&format!("  [FAIL] {msg}\n"));
                                failures += 1;
                            } else {
                                out.push_str(&format!("  [WARN] {msg}\n"));
                            }
                        }
                    }
                    None => {
                        let msg = format!("{check}: MISSING ({})", dep.description);
                        if mandatory {
                            out.push_str(&format!("  [FAIL] {msg}\n"));
                            failures += 1;
                        } else {
                            out.push_str(&format!("  [WARN] {msg}\n"));
                        }
                    }
                }
            }
            "exe" => {
                let file_name = dep.file_name.as_deref().unwrap_or("");
                match unidtk_api::paths::resolve_binary(file_name) {
                    Some(path) => out.push_str(&format!(
                        "  {check}: OK ({} at {})\n",
                        file_name,
                        path.display()
                    )),
                    None => {
                        let msg = format!("{check}: MISSING ({})", dep.description);
                        if mandatory {
                            out.push_str(&format!("  [FAIL] {msg}\n"));
                            failures += 1;
                        } else {
                            out.push_str(&format!("  [WARN] {msg}\n"));
                        }
                    }
                }
            }
            "model" => {
                let relative_path = dep.relative_path.as_deref().unwrap_or("");
                match unidtk_api::paths::resolve_asset(relative_path) {
                    Some(path) => {
                        let mut bad: Vec<String> = Vec::new();
                        for (comp, c_min) in &dep.companion_files {
                            match unidtk_api::paths::resolve_asset(comp) {
                                Some(cp) => {
                                    let size = std::fs::metadata(&cp).map(|m| m.len()).unwrap_or(0);
                                    if size < *c_min {
                                        bad.push(format!("{comp} (size {size} < {c_min})"));
                                    }
                                }
                                None => bad.push(format!("{comp} (missing)")),
                            }
                        }
                        if bad.is_empty() {
                            out.push_str(&format!(
                                "  {check}: OK ({} at {})\n",
                                relative_path,
                                path.display()
                            ));
                        } else {
                            let msg = format!(
                                "{check}: present, but companions invalid: {}",
                                bad.join(", ")
                            );
                            if mandatory {
                                out.push_str(&format!("  [FAIL] {msg}\n"));
                                failures += 1;
                            } else {
                                out.push_str(&format!("  [WARN] {msg}\n"));
                            }
                        }
                    }
                    None => {
                        let msg = format!("{check}: MISSING ({})", dep.description);
                        if mandatory {
                            out.push_str(&format!("  [FAIL] {msg}\n"));
                            failures += 1;
                        } else {
                            out.push_str(&format!("  [WARN] {msg}\n"));
                        }
                    }
                }
            }
            "task" => {
                let task_name = dep.task_name.as_deref().unwrap_or("");
                let mark = if is_task_registered(task_name) {
                    "OK"
                } else if mandatory {
                    failures += 1;
                    "FAIL"
                } else {
                    "WARN"
                };
                out.push_str(&format!("  [{mark}] {check}: task '{task_name}'\n"));
            }
            _ => {}
        }
    }
    out.push('\n');

    match find_env_file() {
        Some(env_file) => out.push_str(&format!("  .env: OK ({})\n", env_file.display())),
        None if !in_source_checkout() => {
            out.push_str("  .env: not needed (installed copy, no source checkout)\n");
        }
        None => {
            out.push_str("  .env: MISSING (.env not found at the repository root)\n");
            failures += 1;
        }
    }
    out.push('\n');

    out.push_str("scheduled tasks:\n");
    for def in SCHEDULER_TASKS {
        let reg = is_task_registered(def.name);
        let mark = if reg { "OK" } else { "MISSING" };
        out.push_str(&format!("  {}: {} ({})\n", def.name, mark, def.description));
    }
    for dep in &manifest.dependencies {
        if dep.kind == "task" {
            if let Some(task_name) = dep.task_name.as_deref() {
                if !SCHEDULER_TASKS.iter().any(|def| def.name == task_name) {
                    out.push_str(&format!(
                        "  [WARN] task '{task_name}' declared by module '{}' is not managed by 'udtk tasks'\n",
                        dep.module
                    ));
                }
            }
        }
    }
    for &obs in OBSOLETE_TASKS {
        if is_task_registered(obs) {
            out.push_str(&format!(
                "  [!] obsolete task detected: {obs} (run 'udtk tasks cleanup-old')\n"
            ));
        }
    }
    out.push('\n');
    (failures, out)
}

fn run_kernel_checks() -> (bool, Vec<unidtk_api::CheckResult>) {
    let mut results = Vec::new();

    // 1. InMemoryModuleDb contract check
    let (db_ok, db_logs) = unidtk_api::capture_logs(|| {
        let db = unidtk_api::InMemoryModuleDb::new();
        let _ = db.kv_set("test_key", b"test_val");
        let get_ok = db.kv_get("test_key").ok().flatten() == Some(b"test_val".to_vec());
        let _ = db.kv_set("prefix:1", b"a");
        let _ = db.kv_set("prefix:2", b"b");
        let count_ok = db.kv_count("prefix:").unwrap_or(0) == 2;
        let list_ok = db.kv_list("prefix:").map(|l| l.len()).unwrap_or(0) == 2;
        let _ = db.kv_remove("test_key");
        let rm_ok = db.kv_get("test_key").ok().flatten().is_none();
        get_ok && count_ok && list_ok && rm_ok
    });
    if db_ok {
        results.push(
            unidtk_api::CheckResult::pass(
                "kernel:in_memory_db",
                "ModuleDb contract verified (CRUD, prefix list, count)",
            )
            .with_logs(db_logs),
        );
    } else {
        results.push(
            unidtk_api::CheckResult::fail(
                "kernel:in_memory_db",
                "ModuleDb contract violation during in-memory dry-run",
            )
            .with_logs(db_logs),
        );
    }

    // 2. Event bus state & pub/sub loopback check
    let (bus_ok, bus_logs) = unidtk_api::capture_logs(|| {
        unidtk_api::emit("doctor-test-event", serde_json::json!({"dry_run": true}));
        let s = unidtk_api::state("doctor-test-event");
        s.and_then(|v| v.get("dry_run").and_then(|b| b.as_bool())) == Some(true)
    });
    if bus_ok {
        results.push(
            unidtk_api::CheckResult::pass(
                "kernel:event_bus",
                "event bus loopback & state cache verified",
            )
            .with_logs(bus_logs),
        );
    } else {
        results.push(
            unidtk_api::CheckResult::fail(
                "kernel:event_bus",
                "event bus failed to retain emitted state",
            )
            .with_logs(bus_logs),
        );
    }

    // 3. System paths resolution
    let install = unidtk_api::paths::install_dir();
    let data = unidtk_api::paths::data_dir_view();
    let logs = unidtk_api::paths::logs_dir();
    let cache = unidtk_api::paths::cache_dir();
    results.push(unidtk_api::CheckResult::pass(
        "kernel:system_paths",
        format!(
            "install: {}, data: {}, logs: {}, cache: {}",
            install.display(),
            data.display(),
            logs.display(),
            cache.display()
        ),
    ));

    // 4. Task XML templates and user substitution check
    match task_templates_dir() {
        Some(tpl_dir) => {
            let mut valid_count = 0;
            for def in SCHEDULER_TASKS {
                let path = tpl_dir.join(def.xml_filename);
                if path.is_file() {
                    if let Ok(raw) = std::fs::read_to_string(&path) {
                        let prep = prepare_task_xml(&raw, &install);
                        if !prep.contains("@INSTALL_DIR@") && !prep.contains("@DATA_DIR@") {
                            valid_count += 1;
                        }
                    }
                }
            }
            results.push(unidtk_api::CheckResult::pass(
                "kernel:task_templates",
                format!(
                    "{valid_count}/{} templates verified and substituted",
                    SCHEDULER_TASKS.len()
                ),
            ));
        }
        None => {
            results.push(unidtk_api::CheckResult::warn(
                "kernel:task_templates",
                "scheduler-tasks template directory not found",
            ));
        }
    }

    // 5. Thread-local logger capture isolation check
    let (_, cap_logs) = unidtk_api::capture_logs(|| {
        unidtk_api::log("kernel-probe-log");
    });
    if cap_logs.contains(&"kernel-probe-log".to_string()) {
        results.push(unidtk_api::CheckResult::pass(
            "kernel:capture_logger",
            "thread-local log capture buffer isolated and functional",
        ));
    } else {
        results.push(unidtk_api::CheckResult::fail(
            "kernel:capture_logger",
            "thread-local log capture did not record emitted log line",
        ));
    }

    let all_ok = results
        .iter()
        .all(|r| r.status != unidtk_api::CheckStatus::Fail);
    (all_ok, results)
}

#[derive(serde::Deserialize)]
struct DoctorModulesPayload {
    all_ok: bool,
    modules: Vec<(String, Vec<unidtk_api::CheckResult>)>,
}

fn run_module_checks() -> (bool, Vec<(String, Vec<unidtk_api::CheckResult>)>) {
    let Some(unidtk) = find_sibling_unidtk() else {
        return (
            false,
            vec![(
                "kernel".into(),
                vec![unidtk_api::CheckResult::fail(
                    "kernel:binary",
                    "unidtk.exe not found next to udtk.exe (build or install first)",
                )],
            )],
        );
    };
    let mut cmd = std::process::Command::new(&unidtk);
    cmd.arg("--doctor-modules");
    if let Some(repo_root) = find_repo_root() {
        cmd.arg("--repo-root").arg(repo_root);
    }
    cmd.creation_flags(NO_WINDOW);
    match cmd.output() {
        Ok(out) if out.status.success() => {
            match serde_json::from_slice::<DoctorModulesPayload>(&out.stdout) {
                Ok(parsed) => (parsed.all_ok, parsed.modules),
                Err(e) => (
                    false,
                    vec![(
                        "kernel".into(),
                        vec![unidtk_api::CheckResult::fail(
                            "kernel:doctor_modules",
                            format!("invalid --doctor-modules JSON: {e}"),
                        )],
                    )],
                ),
            }
        }
        Ok(out) => (
            false,
            vec![(
                "kernel".into(),
                vec![unidtk_api::CheckResult::fail(
                    "kernel:doctor_modules",
                    format!(
                        "unidtk.exe --doctor-modules exited {:?}: {}",
                        out.status.code(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                )],
            )],
        ),
        Err(e) => (
            false,
            vec![(
                "kernel".into(),
                vec![unidtk_api::CheckResult::fail(
                    "kernel:doctor_modules",
                    format!("failed to run {}: {e}", unidtk.display()),
                )],
            )],
        ),
    }
}


fn run_ping_check() -> (bool, String) {
    let mut out = String::new();
    let t0 = std::time::Instant::now();
    let socket_addr: std::net::SocketAddr = match IPC.parse() {
        Ok(a) => a,
        Err(e) => return (false, format!("  [FAIL] IPC ping: invalid socket address: {e}\n")),
    };
    match TcpStream::connect_timeout(&socket_addr, Duration::from_millis(500)) {
        Ok(mut stream) => {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
            // The probe name comes from the inventory; the raw shape is
            // deliberate — a ping must work even against a kernel older than
            // the v1 envelope.
            let req = json!({"cmd": command_inventory::SIMULATE_PING}).to_string() + "\n";
            if stream.write_all(req.as_bytes()).is_err() {
                return (false, "  [FAIL] IPC ping: failed to send ping request\n".to_string());
            }
            use std::io::BufRead;
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap_or_else(|_| stream));
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    (false, "  [FAIL] IPC ping: socket closed without response\n".to_string())
                }
                Ok(_) => {
                    let d = t0.elapsed().as_millis();
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                        if val["ok"].as_bool().unwrap_or(false) {
                            out.push_str(&format!("  [OK] IPC ping ({d}ms): app is running\n"));
                            if let Ok(stats_out) =
                                ipc(json!({"cmd": command_inventory::SIMULATE_LOG_STATS}))
                            {
                                out.push_str(&format!("  [OK] logs telemetry: {stats_out}\n"));
                            }
                            let ping_result = &val["result"];
                            if is_native_host_ping(ping_result) {
                                match native_host_ping_verdict(ping_result) {
                                    Ok(summary) => out.push_str(&format!("  [OK] {summary}\n")),
                                    Err(e) => {
                                        out.push_str(&format!("  [FAIL] {e}\n"));
                                        return (false, out);
                                    }
                                }
                                match ipc(json!({"cmd": command_inventory::HOST_PING.name})) {
                                    Ok(host_ping) => {
                                        out.push_str(&format!("  [OK] host_ping proxy: {host_ping}\n"));
                                        (true, out)
                                    }
                                    Err(e) => {
                                        out.push_str(&format!("  [FAIL] host_ping proxy: {e}\n"));
                                        (false, out)
                                    }
                                }
                            } else {
                                // The kernel can answer while its native desktop host is down,
                                // which leaves the desk empty.
                                let mode = ping_result
                                    .get("host")
                                    .and_then(|h| h.get("mode"))
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("unknown");
                                out.push_str(&format!(
                                    "  [FAIL] native desktop host is not active (host mode: {mode})\n"
                                ));
                                (false, out)
                            }
                        } else {
                            (false, format!("  [FAIL] IPC ping: error: {}\n", val["error"].as_str().unwrap_or("unknown")))
                        }
                    } else {
                        (false, format!("  [FAIL] IPC ping: malformed json response: {line}\n"))
                    }
                }
            }
        }
        Err(e) => {
            (false, format!("  [FAIL] IPC ping: app is not running ({e})\n"))
        }
    }
}

/// udtk doctor — unified health check for compiler, dependencies, kernel, modules, and runtime IPC.
/// Use flags:
///   -kernel / --kernel   : dry-run functional emulation of kernel subsystems
///   -modules / --modules : dry-run functional emulation of all modules (unidtk-api)
///   -ping / --ping       : check live runtime IPC socket (127.0.0.1:26540) and log telemetry
///   -env / --env         : verify DLLs, .env, and scheduled tasks
///   -check / --check     : cargo check on backend (-forge switches to `forge check`)
///   -test / --test       : release test suite; -forge|-cargo pick the engine, -j N jobs, -p <pkg> packages
///   -quick / --quick     : skip cargo check (env + kernel + modules + ping)
///   -simulate / --simulate : native desktop host runtime simulation
///   -all / --all         : comprehensive audit (default)
fn doctor_cmd(args: &[String]) -> Result<String, (i32, String)> {
    if args.iter().any(|a| a == "--host") { return host::doctor(args).map_err(|e| (1, e)); }
    let mut idx = 1;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg.starts_with('-') && !is_allowed_doctor_flag(arg) {
            return Err((
                2,
                format!(
                    "unrecognized flag '{arg}'\nUsage: udtk doctor [-kernel] [-modules] [-ping] [-env] [-check [-forge|-cargo]] [-test [-forge|-cargo] [-j N] [-p <pkg>]] [-quick] [-simulate] [-all]"
                ),
            ));
        }
        if doctor_flag_takes_value(arg) {
            idx += 1; // the value belongs to the flag, not to the flag list
        }
        idx += 1;
    }

    let test_flag = args.iter().any(|a| a == "-test" || a == "--test");
    let check_flag = args.iter().any(|a| a == "-check" || a == "--check");
    let env_flag = args.iter().any(|a| a == "-env" || a == "--env");
    let kernel_flag = args.iter().any(|a| a == "-kernel" || a == "--kernel");
    let modules_flag = args.iter().any(|a| a == "-modules" || a == "--modules");
    let ping_flag = args.iter().any(|a| a == "-ping" || a == "--ping");
    let quick_flag = args.iter().any(|a| a == "-quick" || a == "--quick");
    let sim_flag = args.iter().any(|a| a == "-simulate" || a == "--simulate");
    let all_flag = args.iter().any(|a| a == "-all" || a == "--all");

    // Engine and test options, parsed once up front: pure validation, no
    // process is spawned here. `-cargo`/`-forge` need `-test` or `-check`;
    // `-j`/`-p` belong to `-test` alone.
    let test_opts = parse_doctor_test_args(args).map_err(|e| (2, e))?;
    let engine_flag = test_opts.engine != TestEngine::Auto;
    let jobs_or_packages = test_opts.jobs.is_some() || !test_opts.packages.is_empty();
    if engine_flag && !test_flag && !check_flag {
        return Err((
            2,
            "`-cargo`/`-forge` select the engine for `-test` or `-check`; pass one of those first".to_string(),
        ));
    }
    if jobs_or_packages && !test_flag {
        return Err((
            2,
            "`-j`/`-p` belong to `-test` alone: udtk doctor -test [-forge|-cargo] [-j N] [-p <pkg>]".to_string(),
        ));
    }

    let any_selective = check_flag || env_flag || kernel_flag || modules_flag || ping_flag || sim_flag;

    // `-test` runs the release test suite first and streams its log live; on
    // its own it is the whole command, combined with section selectors the
    // selected sections still run afterwards. A non-zero test exit aborts.
    let mut test_summary: Option<String> = None;
    if test_flag {
        match doctor_test(args) {
            Ok(summary) => {
                if !any_selective && !quick_flag && !all_flag {
                    return Ok(summary);
                }
                test_summary = Some(summary);
            }
            Err(e) => return Err((1, e)),
        }
    }

    let (run_compiler, run_env, run_kernel, run_modules, run_ping, run_sim) = if any_selective && !all_flag && !quick_flag {
        (check_flag, env_flag, kernel_flag, modules_flag, ping_flag, sim_flag)
    } else if quick_flag {
        (false, true, true, true, true, false)
    } else {
        (true, true, true, true, true, sim_flag)
    };

    let mut out = String::new();
    out.push_str("UniDTK doctor\n=============\n");
    if let Some(summary) = test_summary {
        out.push_str(&format!("{summary}\n\n"));
    }
    let mut total_failures = 0usize;

    // ── Compiler & Build Check ──
    if run_compiler {
        out.push_str("compiler & build:\n");
        let (ok, msg) = if test_opts.engine == TestEngine::Forge {
            run_forge_check()
        } else {
            run_cargo_check()
        };
        out.push_str(&format!("  {msg}\n\n"));
        if !ok {
            total_failures += 1;
        }
    }

    // ── Environment & Dependencies Check (from the module manifests) ──
    if run_env {
        let (env_failures, env_out) = run_env_section();
        out.push_str(&env_out);
        total_failures += env_failures;
    }

    // ── Kernel Diagnostics (dry-run emulation) ──
    if run_kernel {
        out.push_str("kernel diagnostics (dry-run emulation):\n");
        let (ok, results) = run_kernel_checks();
        if !ok {
            total_failures += 1;
        }
        for res in results {
            let tag = match res.status {
                unidtk_api::CheckStatus::Pass => "[OK]",
                unidtk_api::CheckStatus::Warn => "[WARN]",
                unidtk_api::CheckStatus::Fail => "[FAIL]",
            };
            out.push_str(&format!("  {tag} {} — {}\n", res.name, res.detail));
            for log in res.logs {
                out.push_str(&format!("         | {log}\n"));
            }
        }
        out.push('\n');
    }

    // ── Modules Diagnostics (dry-run emulation) ──
    if run_modules {
        out.push_str("modules diagnostics (dry-run emulation):\n");
        let (ok, mod_results) = run_module_checks();
        if !ok {
            total_failures += 1;
        }
        for (mod_name, checks) in mod_results {
            out.push_str(&format!("  {mod_name}:\n"));
            for res in checks {
                let tag = match res.status {
                    unidtk_api::CheckStatus::Pass => "[OK]",
                    unidtk_api::CheckStatus::Warn => "[WARN]",
                    unidtk_api::CheckStatus::Fail => "[FAIL]",
                };
                out.push_str(&format!("    {tag} {} — {}\n", res.name, res.detail));
                for log in res.logs {
                    out.push_str(&format!("           | {log}\n"));
                }
            }
        }
        out.push('\n');
    }

    // ── Runtime & IPC Check ──
    if run_ping {
        out.push_str("runtime & IPC:\n");
        let (ok, ping_out) = run_ping_check();
        out.push_str(&ping_out);
        if !ok {
            total_failures += 1;
        }
        out.push('\n');
    }

    // ── User Simulation Check ──
    if run_sim && run_simulation(&mut out) {
        total_failures += 1;
    }

    if total_failures > 0 {
        out.push_str(&format!(
            "[!] UniDTK doctor: FAILED ({total_failures} issue{} detected)\n",
            if total_failures == 1 { "" } else { "s" }
        ));
        Err((1, out))
    } else {
        out.push_str("[✓] UniDTK doctor: ALL CHECKS PASSED\n");
        Ok(out)
    }
}

/// Returns `true` when anything failed — without that, `doctor` could print
/// "ALL CHECKS PASSED" while the frontend probes were broken.
fn run_simulation(out: &mut String) -> bool {
    let mut any_failure = false;
    out.push_str("user simulation & health audit:\n");

    // 1. IPC Ping — the command name comes from the inventory, not a literal.
    let t0 = std::time::Instant::now();
    let ping_json: Option<serde_json::Value> = match ipc(json!({ "cmd": command_inventory::SIMULATE_PING })) {
        Ok(res) => {
            let d = t0.elapsed().as_millis();
            out.push_str(&format!("  [OK] IPC Ping ({d}ms): {res}\n"));
            serde_json::from_str(&res).ok()
        }
        Err(e) => {
            out.push_str(&format!("  [FAIL] IPC Ping: {e}\n"));
            return true;
        }
    };

    // 2. Redb Log Store Health — name from the inventory.
    let t0 = std::time::Instant::now();
    match ipc(json!({ "cmd": command_inventory::SIMULATE_LOG_STATS })) {
        Ok(stats) => {
            let d = t0.elapsed().as_millis();
            out.push_str(&format!("  [OK] Redb Logs ({d}ms): {stats}\n"));
        }
        Err(e) => {
            out.push_str(&format!("  [WARN] Redb Log Stats: {e}\n"));
        }
    }

    // 3. Frontend Error Log Audit — name from the inventory.
    let logs_cmd_name = command_inventory::SIMULATE_LOGS;
    match ipc(json!({ "cmd": logs_cmd_name, "args": { "level": "ERROR", "limit": 200 } })) {
        Ok(res) => {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&res) {
                let items = val.get("data").and_then(|d| d.as_array()).or_else(|| val.as_array());
                if let Some(arr) = items {
                    let fe_errors: Vec<_> = arr.iter()
                        .filter(|entry| {
                            let src = entry.get("source").and_then(|s| s.as_str()).unwrap_or("");
                            src.contains("frontend") || src.contains("webview")
                        })
                        .collect();
                    if fe_errors.is_empty() {
                        out.push_str("  [OK] Frontend Error Audit: Clean (0 unhandled JS exceptions)\n");
                    } else {
                        any_failure = true;
                        out.push_str(&format!("  [FAIL] Frontend Error Audit: {} exceptions detected:\n", fe_errors.len()));
                        for err in fe_errors.iter().take(3) {
                            let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("unknown");
                            out.push_str(&format!("         - {msg}\n"));
                        }
                    }
                }
            }
        }
        Err(e) => {
            out.push_str(&format!("  [WARN] Error Audit query: {e}\n"));
        }
    }

    // 4. Widget Configuration Inspection — name from the inventory.
    let t0 = std::time::Instant::now();
    match ipc(json!({ "cmd": command_inventory::SIMULATE_WIDGET_CONFIG })) {
        Ok(cfg_str) => {
            let d = t0.elapsed().as_millis();
            if let Ok(cfg) = serde_json::from_str::<serde_json::Value>(&cfg_str) {
                let data = cfg.get("data").unwrap_or(&cfg);
                let pos_count = data.get("positions").and_then(|p| p.as_object()).map(|o| o.len()).unwrap_or(0);
                if pos_count > 0 {
                    out.push_str(&format!("  [OK] Widget Config ({d}ms): Valid layout ({pos_count} widgets configured)\n"));
                } else {
                    out.push_str(&format!("  [WARN] Widget Config ({d}ms): Layout empty or missing positions\n"));
                }
            } else {
                any_failure = true;
                out.push_str(&format!("  [FAIL] Widget Config ({d}ms): Invalid JSON format\n"));
            }
        }
        Err(e) => {
            out.push_str(&format!("  [WARN] Widget Config: {e}\n"));
        }
    }

    // 5. Safe read-only probes of core modules — iterated from the inventory,
    // never hard-coded here. Probes are `read_only`, so `simulate` stays
    // non-destructive; the test `simulate_probes_name_real_socket_commands`
    // proves every entry names a real socket command.
    for probe in command_inventory::SIMULATE_PROBES {
        let args: serde_json::Value =
            serde_json::from_str(probe.args).unwrap_or(serde_json::json!({}));
        match ipc(json!({ "cmd": probe.command, "args": args })) {
            Ok(status) => out.push_str(&format!("  [OK] {}: {status}\n", probe.label)),
            Err(_) => out.push_str(&format!("  [INFO] {}: (idle or offline)\n", probe.label)),
        }
    }

    if ping_json.as_ref().is_some_and(is_native_host_ping) {
        out.push_str("\n  native host runtime simulation (kernel -> host socket proxies):\n");
        if let Some(ping) = ping_json.as_ref() {
            match native_host_ping_verdict(ping) {
                Ok(summary) => out.push_str(&format!("    [OK] {summary}\n")),
                Err(e) => {
                    any_failure = true;
                    out.push_str(&format!("    [FAIL] {e}\n"));
                }
            }
        }
        match ipc(json!({ "cmd": command_inventory::HOST_PING.name })) {
            Ok(raw) => out.push_str(&format!("    [OK] host_ping: {}\n", raw.trim())),
            Err(e) => {
                any_failure = true;
                out.push_str(&format!("    [FAIL] host_ping: {e}\n"));
            }
        }
        match ipc(json!({ "cmd": command_inventory::HOST_TREE.name })) {
            Ok(raw) => {
                let count = serde_json::from_str::<serde_json::Value>(&raw)
                    .ok()
                    .and_then(|v| v.as_array().map(|a| a.len()))
                    .unwrap_or(0);
                out.push_str(&format!("    [OK] host_tree: {count} element(s)\n"));
            }
            Err(e) => {
                any_failure = true;
                out.push_str(&format!("    [FAIL] host_tree: {e}\n"));
            }
        }
        match ipc(json!({ "cmd": command_inventory::HOST_FRAMES.name })) {
            Ok(raw) => out.push_str(&format!("    [OK] host_frames: {}\n", raw.trim())),
            Err(e) => {
                any_failure = true;
                out.push_str(&format!("    [FAIL] host_frames: {e}\n"));
            }
        }
        match ipc(json!({ "cmd": command_inventory::HOST_HIT.name, "args": { "x": 1, "y": 1 } })) {
            Ok(raw) => out.push_str(&format!("    [OK] host_hit(1,1): {}\n", raw.trim())),
            Err(e) => {
                any_failure = true;
                out.push_str(&format!("    [FAIL] host_hit(1,1): {e}\n"));
            }
        }
        out.push('\n');
        return any_failure;
    }
    if !ping_json.as_ref().is_some_and(is_native_host_ping) {
        any_failure = true;
        out.push_str("  [FAIL] native desktop host is not active (host mode is not native)\n");
    }
    out.push('\n');
    any_failure
}

fn help() -> String {
    "udtk — debug bridge to the running UniDTK app (Unified Desktop Täglich Kit)

USAGE:
  udtk doctor [-kernel] [-modules] [-ping] [-env] [-check [-forge|-cargo]] [-test [-forge|-cargo] [-j N] [-p <pkg>]] [-quick] [-simulate] [-all]
  udtk invoke <cmd> [json-args]
  udtk logs [-windows|--windows] [-android|--android] [--limit N] [--since ID] [--level LEVEL] [--source SOURCE]
  udtk gui [--json] [--force] [--host] <step>...   # tree | click:<key-or-path> | drag:<key-or-path>:<dx>:<dy>
  udtk shot [-windows|--windows] [-android|--android] [path] [--output path] [--json] [-q]
  udtk host [run|ping|tree|frames|bench [seconds] [--force]|shot [path]|hit <x> <y>|click <x> <y> [--force]|drag <x> <y> <dx> <dy>|desk <id> <field>=<value>...|quit]
  udtk doctor --host [-ping|-simulate]
  udtk help [--json]
  udtk cdp-list                           Retired; use udtk host
  udtk autostart [status|enable|disable]
  udtk tasks [status|register [name]|unregister <name>|cleanup-old]
  udtk prewarm [--data <dir>]             Warm binaries, DX12/Intel DLLs, and redb into OS page cache
  udtk doc [--check]                      Open the project book; --check finds what rotted in it
  udtk path [status|ensure|remove]
  udtk ota [status|sign <installer> [--version X.Y.Z] [--notes TEXT] [--android <apk>] [--android-version-code <N>] [--out PATH] [--key PATH]|verify <manifest>]
  udtk build [-windows|--windows] [-android|--android] [-forge|--forge] [-pack|--pack] [-j N] | stop | run [-windows|--windows] [-android|--android] [args...]"
        .to_string()
}

fn default_ota_key_path() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "cannot resolve user home directory".to_string())?;
    Ok(home.join(".unidtk").join("ota-signing.key"))
}

/// Parses `android:versionCode="N"` out of an AndroidManifest.xml text.
fn parse_android_version_code(xml: &str) -> Option<u32> {
    let marker = "android:versionCode=\"";
    let start = xml.find(marker)? + marker.len();
    let rest = &xml[start..];
    let end = rest.find('"')?;
    rest[..end].trim().parse::<u32>().ok()
}

/// Auto-detects the APK `versionCode` from `toolchain/android/AndroidManifest.xml`,
/// walking up from the current directory (the release workflow runs at the repo root).
fn detect_android_version_code() -> Option<u32> {
    let mut dir = std::env::current_dir().ok()?;
    for _ in 0..8 {
        let candidate = dir
            .join("toolchain")
            .join("android")
            .join("AndroidManifest.xml");
        if let Ok(xml) = std::fs::read_to_string(&candidate) {
            return parse_android_version_code(&xml);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

fn ota_cmd(args: &[String]) -> Result<String, String> {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "status" => ipc(json!({ "cmd": command_inventory::OTA_STATUS.name })),
        "verify" => {
            let path = args
                .get(2)
                .ok_or_else(|| "usage: udtk ota verify <ota-manifest.json>".to_string())?;
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read {path}: {e}"))?;
            let manifest: ota_manifest::OtaManifest = serde_json::from_str(&raw)
                .map_err(|e| format!("invalid manifest JSON: {e}"))?;
            ota_manifest::verify_manifest(&manifest)?;
            let mut out = format!(
                "manifest OK: v{} ({}, {} bytes, sha256={}, Ed25519 verified)",
                manifest.version,
                manifest.installer.filename,
                manifest.installer.size,
                manifest.installer.sha256
            );
            if let Some(apk) = &manifest.android {
                out.push_str(&format!(
                    "\n  android OK: {} ({} bytes, versionCode={}, sha256={})",
                    apk.filename, apk.size, apk.version_code, apk.sha256
                ));
            }
            Ok(out)
        }
        "sign" => {
            let installer_arg = args.get(2).ok_or_else(|| {
                "usage: udtk ota sign <installer.exe> [--version X.Y.Z] [--notes TEXT] [--android <apk>] [--android-version-code <N>] [--out PATH] [--key PATH]"
                    .to_string()
            })?;
            let installer_path = PathBuf::from(installer_arg);
            if !installer_path.is_file() {
                return Err(format!("installer not found: {}", installer_path.display()));
            }
            let filename = installer_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| "invalid installer filename".to_string())?
                .to_string();
            let mut version = env!("CARGO_PKG_VERSION").to_string();
            let mut notes = String::new();
            let mut android_apk: Option<PathBuf> = None;
            let mut android_version_code: Option<u32> = None;
            let mut out_path = installer_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("ota-manifest.json");
            let mut key_path = default_ota_key_path()?;

            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--version" => {
                        i += 1;
                        version = args
                            .get(i)
                            .ok_or_else(|| "--version requires a value".to_string())?
                            .trim()
                            .trim_start_matches('v')
                            .to_string();
                    }
                    "--notes" => {
                        i += 1;
                        notes = args
                            .get(i)
                            .ok_or_else(|| "--notes requires a value".to_string())?
                            .clone();
                    }
                    "--android" => {
                        i += 1;
                        android_apk = Some(PathBuf::from(
                            args.get(i)
                                .ok_or_else(|| "--android requires a value".to_string())?,
                        ));
                    }
                    "--android-version-code" => {
                        i += 1;
                        let raw = args
                            .get(i)
                            .ok_or_else(|| "--android-version-code requires a value".to_string())?;
                        android_version_code = Some(
                            raw.trim()
                                .parse::<u32>()
                                .map_err(|_| format!("invalid --android-version-code: {raw}"))?,
                        );
                    }
                    "--out" => {
                        i += 1;
                        out_path = PathBuf::from(
                            args.get(i)
                                .ok_or_else(|| "--out requires a value".to_string())?,
                        );
                    }
                    "--key" => {
                        i += 1;
                        key_path = PathBuf::from(
                            args.get(i)
                                .ok_or_else(|| "--key requires a value".to_string())?,
                        );
                    }
                    other => return Err(format!("unknown flag for udtk ota sign: {other}")),
                }
                i += 1;
            }

            let raw_key = std::fs::read_to_string(&key_path).map_err(|e| {
                format!("cannot read signing key {}: {e}", key_path.display())
            })?;
            use base64::Engine as _;
            let seed_bytes = base64::engine::general_purpose::STANDARD
                .decode(raw_key.trim())
                .map_err(|e| format!("invalid base64 signing key: {e}"))?;
            let seed: [u8; 32] = seed_bytes
                .try_into()
                .map_err(|_| "signing key must decode to a 32-byte Ed25519 seed".to_string())?;

            let size = std::fs::metadata(&installer_path)
                .map_err(|e| format!("stat {}: {e}", installer_path.display()))?
                .len();
            let sha256 = sha256_of(&installer_path)?;
            let tag = format!("v{version}");
            let url = format!(
                "https://github.com/avariiiiiiiiii/UniDTK/releases/download/{tag}/{filename}"
            );

            // Optional Android APK asset of the same release (switches the signed
            // payload to `unidtk-ota-v2`); without it the manifest stays v1.
            let android = match &android_apk {
                Some(apk_path) => {
                    if !apk_path.is_file() {
                        return Err(format!("android apk not found: {}", apk_path.display()));
                    }
                    let apk_filename = apk_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| "invalid apk filename".to_string())?
                        .to_string();
                    let apk_size = std::fs::metadata(apk_path)
                        .map_err(|e| format!("stat {}: {e}", apk_path.display()))?
                        .len();
                    let apk_sha256 = sha256_of(apk_path)?;
                    let version_code = match android_version_code {
                        Some(code) => code,
                        None => detect_android_version_code().ok_or_else(|| {
                            "cannot auto-detect android:versionCode from toolchain/android/AndroidManifest.xml — pass --android-version-code <N>".to_string()
                        })?,
                    };
                    let apk_url = format!(
                        "https://github.com/avariiiiiiiiii/UniDTK/releases/download/{tag}/{apk_filename}"
                    );
                    Some(ota_manifest::OtaAndroidAsset {
                        filename: apk_filename,
                        url: apk_url,
                        size: apk_size,
                        sha256: apk_sha256,
                        version_code,
                    })
                }
                None => None,
            };

            let published_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let mut manifest = ota_manifest::OtaManifest {
                version,
                tag,
                published_at,
                notes,
                installer: ota_manifest::OtaInstallerAsset {
                    filename,
                    url,
                    size,
                    sha256,
                },
                android,
                signature: String::new(),
            };
            ota_manifest::sign_manifest_with_seed(&mut manifest, &seed)?;
            // Prove the signing key matches the compiled-in public key before emitting.
            ota_manifest::verify_manifest(&manifest).map_err(|e| {
                format!("signed manifest failed verification against compiled-in OTA_PUBLIC_KEY: {e}")
            })?;
            let json_text = serde_json::to_string_pretty(&manifest)
                .map_err(|e| format!("serialize manifest: {e}"))?;
            std::fs::write(&out_path, format!("{json_text}\n"))
                .map_err(|e| format!("write {}: {e}", out_path.display()))?;
            let mut summary = format!(
                "signed OTA manifest written to {}\n  version: v{}\n  installer: {} ({} bytes)\n  sha256: {}",
                out_path.display(),
                manifest.version,
                manifest.installer.filename,
                manifest.installer.size,
                manifest.installer.sha256
            );
            if let Some(apk) = &manifest.android {
                summary.push_str(&format!(
                    "\n  android: {} ({} bytes, versionCode={})\n  android sha256: {}",
                    apk.filename, apk.size, apk.version_code, apk.sha256
                ));
            }
            Ok(summary)
        }
        other => Err(format!(
            "unknown ota subcommand '{other}' (expected status | sign | verify)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    #[test]
    fn ota_sign_parses_android_version_code_from_manifest_xml() {
        assert_eq!(
            super::parse_android_version_code(
                "<manifest package=\"com.unidtk.launcher\" android:versionCode=\"10200\" android:versionName=\"0.2.0\">"
            ),
            Some(10200)
        );
        assert_eq!(
            super::parse_android_version_code("android:versionCode=\"7\""),
            Some(7)
        );
        assert_eq!(super::parse_android_version_code("<manifest/>"), None);
        assert_eq!(
            super::parse_android_version_code("android:versionCode=\"abc\""),
            None
        );
        assert_eq!(super::parse_android_version_code("android:versionCode=\"\""), None);
    }

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(read: *mut *mut c_void, write: *mut *mut c_void, sa: *const SecurityAttributes, size: u32) -> i32;
        fn ReadFile(h: *mut c_void, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }

    // A pipe whose write end udtk holds as inheritable, as its stdout is when a
    // script reads `udtk build`: once udtk lets go of the write end, the reader
    // must see the end of the pipe while the started child still runs.
    #[test]
    fn a_detached_child_does_not_keep_the_callers_pipe_open() {
        let sa = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: std::ptr::null_mut(),
            b_inherit_handle: 1,
        };
        let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
        assert_ne!(unsafe { CreatePipe(&mut read, &mut write, &sa, 0) }, 0);
        super::keep_from_children(write);
        let mut child = std::process::Command::new("ping")
            .args(["-n", "6", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        unsafe { CloseHandle(write) };
        let started = std::time::Instant::now();
        let (mut byte, mut got) = (0u8, 0u32);
        let ok = unsafe { ReadFile(read, &mut byte, 1, &mut got, std::ptr::null_mut()) };
        let waited = started.elapsed();
        let child_alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        unsafe { CloseHandle(read) };
        assert_eq!((ok, got), (0, 0), "the read ends with a broken pipe, not data");
        assert!(child_alive, "the child must still run when the pipe ends");
        assert!(waited < std::time::Duration::from_secs(2), "the pipe ended only after {waited:?}, with the child");
    }

    #[test]
    fn a_path_entry_is_matched_whole() {
        let p = r"C:\Windows;C:\Program Files\UniDTK2\;D:\tools";
        assert!(!super::path_has_dir(p, r"C:\Program Files\UniDTK"));
        assert!(super::path_has_dir(p, r"c:\program files\unidtk2"));
        assert!(super::path_has_dir(r"C:\a;C:\Program Files\UniDTK\", r"C:\Program Files\UniDTK"));
    }

    #[test]
    fn path_without_dir_drops_only_that_entry() {
        let p = r"C:\Windows;C:\Program Files\UniDTK\;C:\Program Files\UniDTK2;;D:\tools";
        assert_eq!(
            super::path_without_dir(p, r"C:\Program Files\UniDTK"),
            r"C:\Windows;C:\Program Files\UniDTK2;D:\tools"
        );
        assert_eq!(super::path_without_dir(r"C:\a", r"C:\x"), r"C:\a");
    }

    #[test]
    fn path_with_dir_appends_once_and_never_leaves_an_empty_entry() {
        assert_eq!(super::path_with_dir("", r"C:\x"), r"C:\x");
        assert_eq!(super::path_with_dir(r"C:\a;", r"C:\x"), r"C:\a;C:\x");
        assert_eq!(super::path_with_dir(r"C:\a;C:\x\", r"C:\x"), r"C:\a;C:\x\");
    }

    #[test]
    fn stop_succeeds_only_when_nothing_is_left() {
        assert_eq!(super::stop_verdict(&[], 0).unwrap(), "stopped");
        assert!(super::stop_verdict(&[], 2).unwrap().contains("2 process"));
        assert!(super::stop_verdict(&[4, 8], 1).unwrap_err().contains("4, 8"));
    }

    #[test]
    fn build_args_default_to_both_platforms() {
        let (jobs, platforms, rest, err) = super::parse_build_args(&[]);
        assert!(err.is_ok());
        assert_eq!(jobs, None);
        assert!(platforms.windows && platforms.android && !platforms.forge);
        assert!(rest.is_empty());
    }

    #[test]
    fn build_args_flag_selects_one_platform() {
        let s = |list: &[&str]| list.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let (_, p, _, err) = super::parse_build_args(&s(&["-windows"]));
        assert!(err.is_ok());
        assert!(p.windows && !p.android && !p.forge);
        let (_, p, _, err) = super::parse_build_args(&s(&["--windows"]));
        assert!(err.is_ok());
        assert!(p.windows && !p.android && !p.forge);
        let (_, p, _, err) = super::parse_build_args(&s(&["-android"]));
        assert!(err.is_ok());
        assert!(!p.windows && p.android && !p.forge);
        let (_, p, _, err) = super::parse_build_args(&s(&["--android"]));
        assert!(err.is_ok());
        assert!(!p.windows && p.android && !p.forge);
        let (_, p, _, err) = super::parse_build_args(&s(&["-windows", "--android"]));
        assert!(err.is_ok());
        assert!(p.windows && p.android && !p.forge);
    }

    #[test]
    fn build_args_forge_combines_with_platforms_and_jobs() {
        let s = |list: &[&str]| list.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let (jobs, p, _, err) = super::parse_build_args(&s(&["-forge"]));
        assert!(err.is_ok());
        assert_eq!(jobs, None);
        assert!(p.windows && p.android && p.forge);
        let (jobs, p, _, err) = super::parse_build_args(&s(&["-windows", "--forge", "-j", "2"]));
        assert!(err.is_ok());
        assert_eq!(jobs, Some(2));
        assert!(p.windows && !p.android && p.forge);
        let (_, p, _, err) = super::parse_build_args(&s(&["-android", "-forge"]));
        assert!(err.is_ok());
        assert!(!p.windows && p.android && p.forge && !p.pack);
    }

    #[test]
    fn build_args_pack_selects_package_only_mode() {
        let s = |list: &[&str]| list.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let (jobs, p, _, err) = super::parse_build_args(&s(&["-windows", "-pack", "-j", "2"]));
        assert!(err.is_ok());
        assert_eq!(jobs, Some(2));
        assert!(p.windows && !p.android && p.pack);
        let (_, p, _, err) = super::parse_build_args(&s(&["--pack"]));
        assert!(err.is_ok());
        assert!(p.windows && p.android && p.pack);
    }

    #[test]
    fn find_forge_exe_discovers_repo_local_opt_forge() {
        if std::env::var_os("FORGE_HOME").is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("udtk-forge-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("opt").join("forge").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("forge.exe");
        std::fs::write(&fake, b"stub").unwrap();
        assert_eq!(super::find_forge_exe(&dir).unwrap(), fake);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_args_jobs_and_flags_combine() {
        let s = |list: &[&str]| list.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let (jobs, p, _, err) = super::parse_build_args(&s(&["-j", "4", "-android"]));
        assert!(err.is_ok());
        assert_eq!(jobs, Some(4));
        assert!(!p.windows && p.android);
        let (jobs, _, _, err) = super::parse_build_args(&s(&["-j", "0"]));
        assert!(err.is_err());
        assert_eq!(jobs, None);
        let (_, _, _, err) = super::parse_build_args(&s(&["-j"]));
        assert!(err.is_err());
    }

    #[test]
    fn the_held_exe_comes_back_unless_the_build_replaced_it() {
        let dir = std::env::temp_dir().join(format!("udtk-held-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("udtk.exe");
        std::fs::write(&exe, b"old").unwrap();
        {
            let _guard = super::HeldExe::hold(&exe).unwrap();
            assert!(!exe.exists());
        }
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        {
            let mut guard = super::HeldExe::hold(&exe).unwrap();
            std::fs::write(&exe, b"new").unwrap(); // what cargo does
            guard.release_for_new_build();
        }
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!dir.join("udtk.exe.held").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn test_prepare_task_xml_substitutions() {
        // The task templates hold no absolute path, only a placeholder that
        // registration substitutes. Check both the substitution and that no
        // placeholder is left.
        let sample = r#"
        <Exec>
          <Command>@INSTALL_DIR@\unidtk.exe</Command>
          <Arguments>prewarm --data "@DATA_DIR@"</Arguments>
          <WorkingDirectory>@INSTALL_DIR@</WorkingDirectory>
        </Exec>
        <UserId>admin</UserId>
        "#;
        let install = std::path::Path::new(r"D:\Projects\my-unidtk");
        let result = prepare_task_xml(sample, install);
        assert!(result.contains(r"D:\Projects\my-unidtk\unidtk.exe"));
        assert!(result.contains(r"<WorkingDirectory>D:\Projects\my-unidtk</WorkingDirectory>"));
        assert!(
            !result.contains("@INSTALL_DIR@") && !result.contains("@DATA_DIR@"),
            "placeholders must be fully substituted"
        );
    }

    #[test]
    fn newest_installer_wins_over_an_old_one() {
        let root = std::env::temp_dir().join(format!("udtk_installer_{}", std::process::id()));
        let nsis = root.join("target/windows/release/bundle/nsis");
        std::fs::create_dir_all(&nsis).unwrap();
        let old = nsis.join("Z_0.0.1-setup.exe");
        let new = nsis.join("A_0.0.2-setup.exe");
        std::fs::write(&new, "new").unwrap();
        std::fs::write(&old, "old").unwrap();
        // The older file gets the older timestamp, whatever the names say.
        let past = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(past).unwrap();
        assert_eq!(find_installer(&root).as_deref(), Some(new.as_path()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_tree_with_kernel_sources_is_a_source_checkout() {
        let dir = std::env::temp_dir().join(format!("udtk_tree_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("scheduler-tasks")).unwrap();
        assert!(!is_source_tree(&dir), "an installed copy has task templates only");
        std::fs::create_dir_all(dir.join("core/kernel")).unwrap();
        std::fs::write(dir.join("core/kernel/main.rs"), "").unwrap();
        assert!(is_source_tree(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_section_lists_manifest_dependencies() {
        // `-env` is presence-only rendering of `Module::dependencies()` via
        // `unidtk.exe --cli-manifest`: every declared dependency must appear.
        let (_, out) = run_env_section();
        for dep in &kernel_cli_manifest().dependencies {
            let check = format!("{}:dep:{}", dep.module, dep.id);
            assert!(
                out.contains(&check),
                "-env report is missing manifest dependency '{check}'"
            );
        }
        assert!(out.contains(".env"), "-env report lost the .env line");
        assert!(
            out.contains("scheduled tasks"),
            "-env report lost the scheduled tasks block"
        );
    }

    #[test]
    fn test_scheduler_tasks_definitions() {
        assert_eq!(SCHEDULER_TASKS.len(), 5);
        assert_eq!(SCHEDULER_TASKS[0].name, "UniDTK");
        assert_eq!(SCHEDULER_TASKS[0].elevated, false);
        assert_eq!(SCHEDULER_TASKS[1].name, "UniDTKPrewarm");
        assert_eq!(SCHEDULER_TASKS[1].elevated, true);
        assert_eq!(SCHEDULER_TASKS[2].name, "UniDTKSingbox");
        assert_eq!(SCHEDULER_TASKS[2].elevated, true);
        assert_eq!(SCHEDULER_TASKS[3].name, "UniDTKVpnStop");
        assert_eq!(SCHEDULER_TASKS[3].elevated, true);
        assert_eq!(SCHEDULER_TASKS[4].name, "UniDTKVpnBoot");
        assert_eq!(SCHEDULER_TASKS[4].elevated, true);
    }

    #[test]
    fn test_prune_keeps_live_and_drops_stale_resources() {
        let root = std::env::temp_dir().join("unidtk-prune-test");
        let _ = std::fs::remove_dir_all(&root);
        let modules = root.join("modules");
        let release = root.join("target/windows/release");
        for (path, file) in [
            (modules.join("mp3-player/ui"), "widget.js"),
            (modules.join("backend-only/rust"), "mod.rs"),
            (release.join("modules/mp3-player"), "widget.js"),
            (release.join("modules/yt-music"), "widget.js"),
            (release.join("modules/backend-only"), "widget.js"),
        ] {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(file), "x").unwrap();
        }

        prune_stale_resources(&root, &release);

        assert!(release.join("modules/mp3-player").is_dir(), "live module pruned");
        assert!(
            !release.join("modules/yt-music").exists(),
            "stale renamed module survived"
        );
        assert!(
            release.join("modules/backend-only").is_dir(),
            "staged module with a source counterpart must not be treated as stale"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cli_ping_and_shot_recognize_native_host_mode() {
        let ready_ping = serde_json::json!({
            "pong": true,
            "host": { "mode": "native", "pid": 4242, "generation": 1, "inspectorPort": 54321, "attached": true, "ready": true }
        });
        assert!(is_native_host_ping(&ready_ping));
        assert!(native_host_ping_verdict(&ready_ping).is_ok());

        let unattached = serde_json::json!({
            "pong": true,
            "host": { "mode": "native", "pid": 4242, "generation": 1, "inspectorPort": 54321, "attached": false, "ready": false }
        });
        assert!(native_host_ping_verdict(&unattached).is_err());

        let web_ping = serde_json::json!({
            "pong": true,
            "host": { "mode": "web", "pid": null, "generation": 0, "inspectorPort": null, "attached": false, "ready": false }
        });
        assert!(!is_native_host_ping(&web_ping));
    }

    #[test]
    fn prewarm_file_list_puts_hot_critical_path_first_and_logs_last() {
        let root = std::env::temp_dir().join(format!("udtk_prewarm_order_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = root.join("install");
        let data = root.join("data");
        let sys_root = root.join("Windows");
        let intel_dir = sys_root.join(r"System32\DriverStore\FileRepository\iigd_dch_test");
        std::fs::create_dir_all(&intel_dir).unwrap();

        let files = build_prewarm_file_list(&install, &data, &sys_root);
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            &names[..6],
            &[
                "unidtk.exe",
                "unidtk-ui.exe",
                "unidtk.redb",
                "vpn-helper.exe",
                unidtk_api::paths::VPN_CORE_EXE_NAME,
                "wintun.dll",
            ]
        );
        assert_eq!(names[6], "dxgi.dll");
        assert_eq!(names[10], "D3DSCache.dll");
        assert_eq!(names[11], "igd12umd64.dll");
        let logs_pos = names.iter().position(|n| n == "unidtk_logs.redb").unwrap();
        let worker_pos = names
            .iter()
            .position(|n| n == unidtk_api::paths::TG_WORKER_EXE_NAME)
            .unwrap();
        let tdjson_pos = names.iter().position(|n| n == "tdjson.dll").unwrap();
        let crypto_pos = names.iter().position(|n| n == "libcrypto-3-x64.dll").unwrap();
        let ssl_pos = names.iter().position(|n| n == "libssl-3-x64.dll").unwrap();
        assert!(
            logs_pos > 11
                && worker_pos > logs_pos
                && tdjson_pos > worker_pos
                && crypto_pos > tdjson_pos
                && ssl_pos > crypto_pos
        );
        assert_eq!(names.last().map(String::as_str), Some("libssl-3-x64.dll"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prewarm_task_xml_includes_fast_startup_event_trigger() {
        let raw = include_str!("../../scheduler-tasks/UniDTKPrewarmTask.xml");
        let prepared = prepare_task_xml(raw, std::path::Path::new(r"C:\Program Files\UniDTK"));
        assert!(!prepared.contains("@INSTALL_DIR@") && !prepared.contains("@DATA_DIR@"));
        assert!(prepared.contains("<BootTrigger>"));
        assert!(prepared.contains("<EventTrigger>"));

        let ev_start = prepared.find("<EventTrigger>").unwrap();
        let ev_end = prepared.find("</EventTrigger>").unwrap();
        let ev_block = &prepared[ev_start..ev_end];
        let enabled_pos = ev_block.find("<Enabled>true</Enabled>").unwrap();
        let sub_open = ev_block.find("<Subscription>").unwrap();
        let sub_close = ev_block.find("</Subscription>").unwrap();
        assert!(enabled_pos < sub_open, "<Enabled> must precede <Subscription>");

        let subscription = &ev_block[sub_open + "<Subscription>".len()..sub_close];
        assert!(!subscription.contains('<') && !subscription.contains('>'), "Subscription XML must be escaped");
        assert!(subscription.contains("&lt;QueryList&gt;&lt;Query Id=\"0\" Path=\"System\"&gt;"));
        assert!(subscription.contains("Microsoft-Windows-Kernel-Boot"));
        assert!(subscription.contains("EventID=27"));
        assert!(subscription.contains("Data[@Name='BootType']='1'"));
    }

    #[test]
    fn vpn_boot_task_xml_substitutes_dirs_and_triggers() {
        let raw = include_str!("../../scheduler-tasks/UniDTKVpnBootTask.xml");
        let prepared = prepare_task_xml(raw, std::path::Path::new(r"C:\Program Files\UniDTK"));
        assert!(!prepared.contains("@INSTALL_DIR@") && !prepared.contains("@DATA_DIR@"));
        assert!(prepared.contains("<BootTrigger>"));
        assert!(prepared.contains("<EventTrigger>"));
        assert!(prepared.contains("vpn-helper.exe"));
        assert!(prepared.contains("boot-start --data"));
        assert!(prepared.contains("S-1-5-18"));
    }

    fn doctor_argv(rest: &[&str]) -> Vec<String> {
        std::iter::once("doctor".to_string())
            .chain(rest.iter().map(|s| s.to_string()))
            .collect()
    }

    #[test]
    fn parse_doctor_test_args_defaults_to_auto() {
        let opts = super::parse_doctor_test_args(&doctor_argv(&["-test"])).unwrap();
        assert_eq!(opts.engine, super::TestEngine::Auto);
        assert_eq!(opts.jobs, None);
        assert!(opts.packages.is_empty());
    }

    #[test]
    fn parse_doctor_test_args_engine_flags() {
        let forge = super::parse_doctor_test_args(&doctor_argv(&["-test", "-forge"])).unwrap();
        assert_eq!(forge.engine, super::TestEngine::Forge);
        let cargo = super::parse_doctor_test_args(&doctor_argv(&["-test", "--cargo"])).unwrap();
        assert_eq!(cargo.engine, super::TestEngine::Cargo);
    }

    #[test]
    fn parse_doctor_test_args_jobs_forms() {
        let opts = super::parse_doctor_test_args(&doctor_argv(&["-test", "-j", "4"])).unwrap();
        assert_eq!(opts.jobs, Some(4));
        let opts = super::parse_doctor_test_args(&doctor_argv(&["-test", "-j2"])).unwrap();
        assert_eq!(opts.jobs, Some(2));
        let opts = super::parse_doctor_test_args(&doctor_argv(&["-test", "--jobs=3"])).unwrap();
        assert_eq!(opts.jobs, Some(3));
    }

    #[test]
    fn parse_doctor_test_args_package_forms() {
        let opts = super::parse_doctor_test_args(&doctor_argv(&["-test", "-p", "a", "-p", "b"])).unwrap();
        assert_eq!(opts.packages, vec!["a".to_string(), "b".to_string()]);
        let opts = super::parse_doctor_test_args(&doctor_argv(&["-test", "--package=c"])).unwrap();
        assert_eq!(opts.packages, vec!["c".to_string()]);
    }

    #[test]
    fn parse_doctor_test_args_rejects_cargo_forge_conflict() {
        let err = super::parse_doctor_test_args(&doctor_argv(&["-test", "-cargo", "-forge"])).unwrap_err();
        assert!(err.contains("cannot combine"), "{err}");
    }

    #[test]
    fn parse_doctor_test_args_rejects_bad_values() {
        assert!(super::parse_doctor_test_args(&doctor_argv(&["-test", "-j", "0"])).is_err());
        assert!(super::parse_doctor_test_args(&doctor_argv(&["-test", "-j", "abc"])).is_err());
        assert!(super::parse_doctor_test_args(&doctor_argv(&["-test", "-j"])).is_err());
        assert!(super::parse_doctor_test_args(&doctor_argv(&["-test", "-p"])).is_err());
    }

    #[test]
    fn doctor_test_args_resolve_engine_and_jobs() {
        let auto = super::DoctorTestOpts { engine: super::TestEngine::Auto, jobs: None, packages: Vec::new() };
        let (engine, args) = super::doctor_test_args(&auto, true);
        assert_eq!(engine, super::TestEngine::Forge);
        assert_eq!(args, vec!["test", "--release", "--workspace", "-j", "2"]);
        let (engine, args) = super::doctor_test_args(&auto, false);
        assert_eq!(engine, super::TestEngine::Cargo);
        assert_eq!(args, vec!["test", "--release", "--workspace", "-j", "1"]);
        let forge = super::DoctorTestOpts { engine: super::TestEngine::Forge, jobs: None, packages: Vec::new() };
        let (engine, args) = super::doctor_test_args(&forge, false);
        assert_eq!(engine, super::TestEngine::Forge);
        assert_eq!(args, vec!["test", "--release", "--workspace", "-j", "2"]);
        let cargo = super::DoctorTestOpts { engine: super::TestEngine::Cargo, jobs: None, packages: Vec::new() };
        let (engine, args) = super::doctor_test_args(&cargo, true);
        assert_eq!(engine, super::TestEngine::Cargo);
        assert_eq!(args, vec!["test", "--release", "--workspace", "-j", "1"]);
    }

    #[test]
    fn doctor_test_args_packages_replace_workspace() {
        let opts = super::DoctorTestOpts {
            engine: super::TestEngine::Auto,
            jobs: Some(4),
            packages: vec!["a".to_string(), "b".to_string()],
        };
        let (_, args) = super::doctor_test_args(&opts, true);
        assert_eq!(args, vec!["test", "--release", "-p", "a", "-p", "b", "-j", "4"]);
    }

    #[test]
    fn doctor_flag_validation_accepts_test_option_forms() {
        for ok in [
            "-test", "--test", "-cargo", "--cargo", "-forge", "--forge", "-j", "--jobs", "-j4",
            "--jobs=3", "-p", "--package", "--package=c",
        ] {
            assert!(super::is_allowed_doctor_flag(ok), "{ok}");
        }
        for bad in ["-j0x", "-jobs", "-testx", "-p=a"] {
            assert!(!super::is_allowed_doctor_flag(bad), "{bad}");
        }
    }

    #[test]
    fn doctor_cmd_rejects_engine_flags_without_test_or_check() {
        for flag in ["-cargo", "-forge"] {
            let err = super::doctor_cmd(&doctor_argv(&[flag])).unwrap_err();
            assert_eq!(err.0, 2);
            assert!(err.1.contains("-test"), "{flag}: {}", err.1);
        }
    }

    #[test]
    fn doctor_cmd_rejects_jobs_and_packages_without_test() {
        for rest in [vec!["-j", "4"], vec!["-p", "a"], vec!["-check", "-j", "4"]] {
            let err = super::doctor_cmd(&doctor_argv(&rest)).unwrap_err();
            assert_eq!(err.0, 2);
            assert!(err.1.contains("-test"), "{rest:?}: {}", err.1);
        }
    }

    #[test]
    fn doctor_cmd_rejects_cargo_forge_together() {
        let err = super::doctor_cmd(&doctor_argv(&["-test", "-cargo", "-forge"])).unwrap_err();
        assert_eq!(err.0, 2);
        assert!(err.1.contains("cannot combine"), "{}", err.1);
    }
}

