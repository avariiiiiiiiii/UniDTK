//! Native VPN helper: part of the `vpn` module, not a separate utility.
//!
//! A separate process is needed for exactly one reason: creating the TUN adapter requires
//! administrator rights, while the shell itself must stay unelevated (otherwise the window
//! cannot be re-parented under `WorkerW` — see `toolchain/build.rs`). So this is a second
//! binary of the same module, not a foreign tool: its source lives next to the module
//! (`modules/vpn/helper/`), and it is built by the single manifest `toolchain/Cargo.toml`.
//!
//! This also replaces the previous chain
//! `wscript.exe → vpn_hidden_launch.vbs → powershell.exe → vpn_stop.ps1`,
//! which took several seconds to start (WMI/.NET) and did not fit within the Windows
//! shutdown time budget.
//!
//! It is launched by the `UniDTKSingbox` / `UniDTKVpnStop` scheduler tasks with a single
//! argument:
//! * `start [--data <dir>]`      — launch the selected VPN engine from `singbox_config.json` as a separate process
//!   (no window, survives this process) and remember its PID;
//! * `stop [--data <dir>]`       — stop the recorded VPN engine (verifying the process image and PID so that
//!   nothing else is affected) and write the same nonce to `vpn_stop.done` that the
//!   application-side protocol expects;
//! * `boot-start [--data <dir>]` — run at Windows boot (`SYSTEM`) before logon: checks `vpn_boot.json`,
//!   waits up to 45 s for a usable non-virtual IPv4 default route, then launches the selected VPN engine.
//!
//! Layout: binaries (both VPN engines and the helper) come from the program directory
//! ([`unidtk_api::paths::install_dir`]); state (PID, config, markers) lives in `--data <dir>`
//! when provided (used by `SYSTEM` boot tasks) or [`unidtk_api::paths::data_dir`].
#![windows_subsystem = "windows"]

use serde::Deserialize;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const NORMAL_PRIORITY_CLASS: u32 = 0x0000_0020;

const TUN_NAME: &str = "wallpaper-tun";
const BOOT_NETWORK_WAIT: Duration = Duration::from_secs(45);
const BOOT_NETWORK_POLL: Duration = Duration::from_millis(200);

#[derive(Deserialize)]
struct VpnBootManifest {
    enabled: bool,
    #[serde(default)]
    server_key: String,
    #[serde(default)]
    tun_literal: String,
}

/// Logs directory inside the active data root (`<data>\logs`).
fn logs_dir_for(data: &Path) -> PathBuf {
    data.join("logs")
}

/// The sing-box binary, located next to the program like its other binaries.
fn singbox_exe() -> PathBuf {
    unidtk_api::paths::singbox_exe()
}

/// Where a log may grow before it is moved to `<name>.1` (the previous `.1` goes).
const LOG_LIMIT: u64 = 1024 * 1024;
/// `singbox.log` is moved aside on the next start past this size: it had reached 15 MB,
/// and the kernel reads its tail after every failed connect.
const CORE_LOG_LIMIT: u64 = 5 * 1024 * 1024;

/// Whether this elevated process may write into `dir`: it lives in the user's own
/// profile, so a junction or symlink there would point an administrator's write
/// anywhere on the disk. A missing directory is created first; a link is refused.
fn safe_dir(base: &Path, dir: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let _ = std::fs::create_dir_all(dir);
    // The data directory and everything between it and `dir` must be plain folders.
    let mut checked = Some(dir);
    while let Some(path) = checked {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 && meta.is_dir() => {}
            _ => return false,
        }
        if path == base {
            break;
        }
        checked = path.parent().filter(|parent| parent.starts_with(base));
    }
    true
}

/// Moves `path` to `<path>.1` once it is larger than `limit`.
fn rotate(path: &Path, limit: u64) {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > limit) {
        let mut aside = path.as_os_str().to_owned();
        aside.push(".1");
        let _ = std::fs::rename(path, PathBuf::from(aside));
    }
}

/// One line per event, with the local time: without it a stop could not be placed
/// against the application's own log, and one nobody asked for could not be found.
fn helper_log_in(data: &Path, message: &str) {
    let dir = logs_dir_for(data);
    if !safe_dir(data, &dir) {
        return;
    }
    let path = dir.join("vpn_helper.log");
    rotate(&path, LOG_LIMIT);
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(file, "{now} [{}] {message}", std::process::id());
    }
}

fn parse_args() -> (String, PathBuf) {
    let mut args = std::env::args().skip(1);
    let mut mode = String::new();
    let mut data_override: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--data" {
            if let Some(dir) = args.next() {
                if !dir.trim().is_empty() {
                    data_override = Some(PathBuf::from(dir));
                }
            }
        } else if mode.is_empty() {
            mode = arg;
        }
    }
    let data = data_override.unwrap_or_else(unidtk_api::paths::data_dir);
    (mode, data)
}

fn main() {
    let (mode, data) = parse_args();
    let code = match mode.as_str() {
        "start" => start_in(&data),
        "stop" => stop_in(&data),
        "boot-start" => boot_start(&data),
        "probe" | "--probe" | "check" => 0,
        other => {
            helper_log_in(&data, &format!("unknown mode: {other}"));
            2
        }
    };
    std::process::exit(code);
}

/// Cross-session exclusive lock file (`FILE_SHARE_NONE`) serializing
/// `boot-start` (Session 0 `SYSTEM`), `start`, and `stop` (elevated user
/// session). Released automatically by Windows when dropped or terminated.
#[cfg(windows)]
fn acquire_helper_lock(dir: &Path, budget: Duration) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    let lock_path = dir.join("vpn_helper.lock");
    let deadline = Instant::now() + budget;
    loop {
        match std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lock_path)
        {
            Ok(file) => return Some(file),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

#[cfg(not(windows))]
fn acquire_helper_lock(_dir: &Path, _budget: Duration) -> Option<()> {
    Some(())
}

/// Spawn the selected VPN engine detached and remember its PID. Exits immediately: the core
/// must outlive this helper (exactly like the old VBS launch), and a resident
/// helper would keep the `UniDTKSingbox` task "running" forever.
fn start_in(dir: &Path) -> i32 {
    let logs = logs_dir_for(dir);
    if !safe_dir(dir, dir) || !safe_dir(dir, &logs) {
        helper_log_in(dir, "start: the data directory is a link; refusing to start an elevated core");
        return 1;
    }
    let Some(_lock) = acquire_helper_lock(dir, Duration::from_secs(5)) else {
        helper_log_in(dir, "start: helper lock busy for 5s; refusing unlocked start");
        return 1;
    };
    start_in_locked(dir, &logs)
}

fn is_our_core(path: &str) -> bool {
    [singbox_exe(), unidtk_api::paths::xray_exe()].iter()
        .any(|exe| path.eq_ignore_ascii_case(&exe.to_string_lossy()))
}

fn start_in_locked(dir: &Path, logs: &Path) -> i32 {
    let config = dir.join("singbox_config.json");
    if !config.exists() {
        helper_log_in(dir, "start: singbox_config.json missing");
        return 1;
    }
    // Check whether the core is already running BEFORE rotating its log files.
    if let Some(pid) = read_pid(dir) {
        if process_is_vpn_core(pid) {
            helper_log_in(dir, &format!("start: VPN core pid {pid} already running"));
            return 0;
        }
    }

    // No executable, listeners or log path are taken from the profile. Read
    // the plan once, then validate it again and send the generated JSON on stdin.
    use std::os::windows::fs::MetadataExt;
    if !std::fs::symlink_metadata(&config).is_ok_and(|m|
        m.is_file() && m.file_attributes() & 0x400 == 0 && m.len() <= 2 * 1024 * 1024) {
        helper_log_in(dir,"start: invalid VPN plan file");
        return 1;
    }
    let Some(plan) = std::fs::read(&config).ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else {
        helper_log_in(dir,"start: invalid VPN plan JSON");
        return 1;
    };
    if plan.get("engine").is_some() {
        let xray = unidtk_api::paths::xray_exe();
        if !xray.exists() {
            helper_log_in(dir, &format!("start: Xray not found at {}", xray.display()));
            return 1;
        }
        let core_log = dir.join("singbox.log");
        rotate(&core_log, CORE_LOG_LIMIT);
        ensure_firewall_rule(dir, &xray);
        let flags = CREATE_NO_WINDOW | DETACHED_PROCESS | NORMAL_PRIORITY_CLASS;
        return match unidtk_mod_vpn::xray_core::start_plan_with_log(&plan, flags, Some(&core_log)) {
            Ok(mut child) => {
                if std::fs::write(dir.join("vpn_core.pid"), child.id().to_string()).is_err() {
                    let _ = child.kill();
                    let _ = child.wait();
                    helper_log_in(dir,"start: native VPN PID write failed; child stopped");
                    return 1;
                }
                helper_log_in(dir,&format!("start: spawned Xray pid {}", child.id()));
                0
            }
            Err(err) => {
                helper_log_in(dir, &format!("start: Xray launch or validation failed: {err}"));
                1
            }
        };
    }

    let exe = singbox_exe();
    if !exe.exists() {
        helper_log_in(dir, &format!("start: sing-box not found at {}", exe.display()));
        return 1;
    }

    rotate(&dir.join("singbox.log"), CORE_LOG_LIMIT);
    let stderr_path = logs.join("singbox_stderr.log");
    rotate(&stderr_path, LOG_LIMIT);
    // A panic of the core goes to stderr, not to its own log: keep it.
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&stderr_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    // Ensure the Windows Firewall inbound TCP allow rule exists for the `system`
    // TUN stack's loopback forwarder. Handled here (in the short-lived elevated
    // helper) so `unidtk-vpn-core.exe` does not pull COM (`ole32`/`oleaut32`) into
    // its permanent working set.
    ensure_firewall_rule(dir, &exe);

    match Command::new(&exe)
        .args(["run", "-c"])
        .arg(&config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | NORMAL_PRIORITY_CLASS)
        .spawn()
    {
        Ok(child) => {
            let _ = std::fs::write(dir.join("vpn_core.pid"), child.id().to_string());
            helper_log_in(dir, &format!("start: spawned sing-box pid {}", child.id()));
            0
        }
        Err(error) => {
            helper_log_in(dir, &format!("start: spawn failed: {error}"));
            1
        }
    }
}

/// Boot-time pre-start (`SYSTEM` `<BootTrigger>`): checks `vpn_boot.json` and
/// `singbox_config.json`, waits up to 45 s for a usable non-virtual IPv4 default
/// route via Win32 IP Helper, then re-checks the manifest + running PID under
/// the cross-session helper lock before launching `sing-box.exe`.
/// Exits `0` cleanly when boot pre-start is disabled or no WAN appears within 45 s.
fn boot_start(dir: &Path) -> i32 {
    let manifest_path = dir.join("vpn_boot.json");
    let read_manifest = || -> Option<VpnBootManifest> {
        let text = std::fs::read_to_string(&manifest_path).ok()?;
        serde_json::from_str::<VpnBootManifest>(&text).ok()
    };
    let Some(manifest) = read_manifest() else {
        return 0;
    };
    if !manifest.enabled || manifest.server_key.is_empty() || manifest.tun_literal.is_empty() {
        return 0;
    }
    let logs = logs_dir_for(dir);
    if !safe_dir(dir, dir) || !safe_dir(dir, &logs) {
        helper_log_in(dir, "boot-start: the data directory is a link; refusing");
        return 1;
    }
    if !dir.join("singbox_config.json").exists() {
        helper_log_in(dir, "boot-start: singbox_config.json missing; skipping");
        return 0;
    }
    if let Some(pid) = read_pid(dir) {
        if process_is_vpn_core(pid) {
            helper_log_in(dir, &format!("boot-start: VPN core pid {pid} already running"));
            return 0;
        }
    }

    let deadline = Instant::now() + BOOT_NETWORK_WAIT;
    let started = Instant::now();
    loop {
        if has_ipv4_default_route() {
            let Some(_lock) = acquire_helper_lock(dir, Duration::from_secs(5)) else {
                helper_log_in(dir, "boot-start: helper lock busy for 5s; skipping");
                return 0;
            };
            // Re-validate manifest and live core AFTER waiting: the user may have
            // logged on, disabled auto-connect, switched servers, or already started
            // sing-box while we were waiting for WAN.
            let Some(current) = read_manifest() else {
                helper_log_in(dir, "boot-start: vpn_boot.json disappeared while waiting; skipping");
                return 0;
            };
            if !current.enabled
                || current.server_key != manifest.server_key
                || current.tun_literal.is_empty()
            {
                helper_log_in(
                    dir,
                    "boot-start: vpn_boot.json changed or disabled while waiting; skipping",
                );
                return 0;
            }
            if let Some(pid) = read_pid(dir) {
                if process_is_vpn_core(pid) {
                    helper_log_in(
                        dir,
                        &format!("boot-start: VPN core pid {pid} already started during wait"),
                    );
                    return 0;
                }
            }
            helper_log_in(
                dir,
                &format!(
                    "boot-start: IPv4 route ready after {}ms; starting server_key={}",
                    started.elapsed().as_millis(),
                    current.server_key
                ),
            );
            return start_in_locked(dir, &logs);
        }
        if Instant::now() >= deadline {
            helper_log_in(
                dir,
                "boot-start: no usable IPv4 default route within 45s; exiting cleanly",
            );
            return 0;
        }
        std::thread::sleep(BOOT_NETWORK_POLL);
    }
}

/// Stop the recorded VPN engine and echo the stop nonce. Always writes the
/// done-marker: the app's waiter treats it as "the stop has run", and a hung
/// kill would otherwise stall every connect/disconnect for its full timeout.
fn stop_in(dir: &Path) -> i32 {
    if !safe_dir(dir, dir) {
        helper_log_in(dir, "stop: the data directory is a link; refusing to write its markers");
        return 1;
    }
    let _lock = acquire_helper_lock(dir, Duration::from_secs(5));
    if _lock.is_none() {
        helper_log_in(dir, "stop: helper lock busy for 5s; proceeding so done-marker is still written");
    }
    enable_debug_privilege(dir);
    let request = std::fs::read_to_string(dir.join("vpn_stop.cutoff")).unwrap_or_default();
    let mut lines = request.lines().map(str::trim);
    let nonce = lines.next().unwrap_or_default().to_string();
    // The application writes its request (`<its pid>-<n>`, then the time) just before it
    // runs this task. A request older than that was not written for this run: someone
    // ran the task or this helper by hand.
    let asked = lines
        .next()
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        .map(|time| chrono::Utc::now().signed_duration_since(time).num_seconds());
    match asked {
        Some(age) if age <= 15 => helper_log_in(dir, &format!("stop: requested by the app, nonce {nonce} ({age} s ago)")),
        Some(age) => helper_log_in(dir, &format!("stop: NOT requested by the app: the last request ({nonce}) is {age} s old")),
        None => helper_log_in(dir, "stop: NOT requested by the app: no request on file"),
    }

    if let Some(pid) = read_pid(dir) {
        match terminate_matching_process(pid, is_our_core) {
            Ok(TerminateOutcome::Terminated) => {
                helper_log_in(dir, &format!("stop: terminated VPN core pid {pid}"));
            }
            Ok(TerminateOutcome::AlreadyExited | TerminateOutcome::AlreadyExiting) => {
                helper_log_in(dir, &format!("stop: VPN core pid {pid} already exited"));
            }
            Ok(TerminateOutcome::ImageMismatch) => {
                helper_log_in(dir, &format!("stop: pid {pid} is not a bundled VPN engine; not killing"));
            }
            Err(error) => {
                helper_log_in(dir, &format!("stop: could not terminate VPN core pid {pid}: {error}"));
            }
        }
        let _ = std::fs::remove_file(dir.join("vpn_core.pid"));
    } else {
        helper_log_in(dir, "stop: no recorded pid (nothing to kill)");
    }
    // A core can outlive its PID file: the helper may die between `spawn` and the
    // write, or the app is killed first. Its TUN then black-holes the network with
    // no record left to kill, so the sweep is the only recovery. Matched by the
    // exact image path, so nothing else is ever touched.
    let swept = sweep_orphaned_cores(dir);
    if swept > 0 {
        helper_log_in(dir, &format!("stop: swept {swept} orphaned VPN engine process(es)"));
    }

    // Plain UTF-8, no BOM: the app compares the trimmed contents to the nonce.
    match std::fs::write(dir.join("vpn_stop.done"), &nonce) {
        Ok(()) => 0,
        Err(error) => {
            helper_log_in(dir, &format!("stop: write done-marker failed: {error}"));
            1
        }
    }
}

fn read_pid(dir: &Path) -> Option<u32> {
    std::fs::read_to_string(dir.join("vpn_core.pid"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
}

/// Checks the Windows Firewall registry store for an active inbound TCP allow
/// rule for `exe` (~0.2 ms, zero child process). Only when missing (fresh
/// install or new path) does it add the rule via `netsh` once.
#[cfg(windows)]
fn ensure_firewall_rule(data: &Path, exe: &Path) {
    let exe_str = exe.to_string_lossy();
    let app_needle = format!("|app={}|", exe_str.to_ascii_lowercase());
    if firewall_rule_exists(&app_needle) {
        return;
    }
    let rule_name = format!("sing-tun ({exe_str})");
    let status = Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={rule_name}"),
            "dir=in",
            "action=allow",
            &format!("program={exe_str}"),
            "protocol=tcp",
            "profile=any",
            "enable=yes",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    match status {
        Ok(s) if s.success() => helper_log_in(data, &format!("start: added firewall rule for {exe_str}")),
        Ok(s) => helper_log_in(data, &format!("start: netsh firewall rule add exited {s}")),
        Err(err) => helper_log_in(data, &format!("start: netsh firewall rule add failed: {err}")),
    }
}

#[cfg(windows)]
fn firewall_rule_exists(app_needle_lower: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_NO_MORE_ITEMS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ,
    };
    let subkey: Vec<u16> =
        "SYSTEM\\CurrentControlSet\\Services\\SharedAccess\\Parameters\\FirewallPolicy\\FirewallRules\0"
            .encode_utf16()
            .collect();
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut name_buf = [0u16; 256];
        let mut data_buf = [0u8; 4096];
        let mut index: u32 = 0;
        let mut found = false;
        loop {
            let mut name_len = name_buf.len() as u32;
            let mut data_len = data_buf.len() as u32;
            let mut value_type: u32 = 0;
            let status = RegEnumValueW(
                hkey,
                index,
                windows::core::PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                Some(&mut value_type),
                Some(data_buf.as_mut_ptr()),
                Some(&mut data_len),
            );
            if status == ERROR_NO_MORE_ITEMS {
                break;
            }
            index += 1;
            if status.is_err() || value_type != REG_SZ.0 || data_len < 2 {
                continue;
            }
            let u16_len = (data_len as usize) / 2;
            let words: Vec<u16> = data_buf[..u16_len * 2]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&w| w != 0)
                .collect();
            let text = String::from_utf16_lossy(&words).to_ascii_lowercase();
            if text.contains(app_needle_lower)
                && text.contains("|action=allow|")
                && text.contains("|active=true|")
                && text.contains("|dir=in|")
                && text.contains("|protocol=6|")
            {
                found = true;
                break;
            }
        }
        let _ = RegCloseKey(hkey);
        found
    }
}

#[cfg(not(windows))]
fn ensure_firewall_rule(_data: &Path, _exe: &Path) {}

/// Stop only our bundled engines; another application with the same basename is not ours.
/// The PID file covers the normal case; this covers a core that outlived it.
#[cfg(windows)]
fn sweep_orphaned_cores(data: &Path) -> usize {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut swept = 0;
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return 0;
        };
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = Process32FirstW(snapshot, &mut entry).is_ok();
        while found {
            let pid = entry.th32ProcessID;
            let end = entry.szExeFile.iter().position(|&w| w == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            // Narrow the candidate list before opening process handles. The
            // full installed path is still verified on the opened handle.
            let candidate = name.eq_ignore_ascii_case(unidtk_api::paths::VPN_CORE_EXE_NAME)
                || name.eq_ignore_ascii_case(unidtk_api::paths::XRAY_CORE_EXE_NAME);
            if candidate && pid != 0 && pid != std::process::id() {
                match terminate_matching_process(pid, is_our_core) {
                    Ok(TerminateOutcome::Terminated) => swept += 1,
                    Ok(
                        TerminateOutcome::ImageMismatch
                        | TerminateOutcome::AlreadyExited
                        | TerminateOutcome::AlreadyExiting,
                    ) => {}
                    Err(error) => {
                        helper_log_in(data, &format!("stop: could not sweep VPN core pid {pid}: {error}"));
                    }
                }
            }
            found = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    swept
}

#[cfg(not(windows))]
fn sweep_orphaned_cores(_data: &Path) -> usize {
    0
}

/// RAII wrapper for a Win32 `HANDLE` so every exit path closes it once.
#[cfg(windows)]
struct OwnedHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn query_image_lower(handle: windows::Win32::Foundation::HANDLE) -> Option<String> {
    use windows::Win32::System::Threading::{QueryFullProcessImageNameW, PROCESS_NAME_FORMAT};
    let mut buffer = [0u16; 1024];
    let mut size = buffer.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
        .is_ok()
    };
    ok.then(|| String::from_utf16_lossy(&buffer[..size as usize]).to_ascii_lowercase())
}

#[cfg(windows)]
fn process_is_vpn_core(pid: u32) -> bool {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let Ok(raw) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let handle = OwnedHandle(raw);
    query_image_lower(handle.0)
        .is_some_and(|path| is_our_core(&path))
}

/// Enables `SeDebugPrivilege` on the helper's token once so an elevated
/// Administrator `stop` can terminate a bundled VPN engine started at boot by `SYSTEM`.
#[cfg(windows)]
fn enable_debug_privilege(dir: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use windows::Win32::Foundation::{GetLastError, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID};
        use windows::Win32::Security::{
            AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES,
            SE_DEBUG_NAME, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
            TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut raw_token = HANDLE::default();
            if let Err(error) = OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut raw_token,
            ) {
                helper_log_in(dir, &format!("debug-priv: OpenProcessToken failed: {error}"));
                return;
            }
            let token = OwnedHandle(raw_token);
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(None, SE_DEBUG_NAME, &mut luid).is_ok() {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                match AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None) {
                    Ok(()) => {
                        if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
                            helper_log_in(
                                dir,
                                "debug-priv: SeDebugPrivilege not assigned to helper token",
                            );
                        }
                    }
                    Err(error) => {
                        helper_log_in(
                            dir,
                            &format!("debug-priv: AdjustTokenPrivileges failed: {error}"),
                        );
                    }
                }
            }
        }
    });
}

#[cfg(not(windows))]
fn enable_debug_privilege(_dir: &Path) {}

#[derive(Default)]
struct AdapterSnapshot {
    friendly_name: String,
    description: String,
    oper_up: bool,
    has_ipv4: bool,
    if_index: u32,
    if_type: u32,
    is_loopback: bool,
}

const IF_TYPE_PROP_VIRTUAL: u32 = 53;
const IF_TYPE_TUNNEL: u32 = 131;
const DUMMY_ROUTE_METRIC_THRESHOLD: u32 = 9000;

fn is_virtual_or_tunnel_adapter(adapter: &AdapterSnapshot) -> bool {
    if adapter.is_loopback
        || adapter.if_type == IF_TYPE_PROP_VIRTUAL
        || adapter.if_type == IF_TYPE_TUNNEL
        || adapter.friendly_name.eq_ignore_ascii_case(TUN_NAME)
    {
        return true;
    }
    let name = adapter.friendly_name.to_ascii_lowercase();
    let desc = adapter.description.to_ascii_lowercase();
    name.contains("zerotier")
        || desc.contains("zerotier")
        || name.contains("tailscale")
        || desc.contains("tailscale")
        || name.contains("happ-")
        || name.contains("happ tunnel")
        || desc.contains("happ tunnel")
        || desc.contains("wintun")
        || desc.contains("wireguard")
}

#[cfg(windows)]
fn has_ipv4_default_route() -> bool {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK,
        IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_TABLE2,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buffer: Vec<u64> = Vec::new();
    let mut adapters = Vec::new();
    let mut adapters_ok = false;
    for _ in 0..4 {
        buffer.resize((size as usize).div_ceil(8).max(1), 0);
        let adapter = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let result = unsafe {
            GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(adapter), &mut size)
        };
        if result == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if result != NO_ERROR.0 {
            return false;
        }
        let mut current = adapter;
        while !current.is_null() {
            let entry = unsafe { &*current };
            let friendly_name = if entry.FriendlyName.is_null() {
                String::new()
            } else {
                unsafe { entry.FriendlyName.to_string().unwrap_or_default() }
            };
            let description = if entry.Description.is_null() {
                String::new()
            } else {
                unsafe { entry.Description.to_string().unwrap_or_default() }
            };
            let oper_up = entry.OperStatus == IfOperStatusUp;
            let if_index = unsafe { entry.Anonymous1.Anonymous.IfIndex };
            let if_type = entry.IfType;
            let is_loopback = if_type == IF_TYPE_SOFTWARE_LOOPBACK;
            let mut has_ipv4 = false;
            let mut unicast = entry.FirstUnicastAddress;
            while !unicast.is_null() {
                let address = unsafe { &(*unicast).Address };
                if address.iSockaddrLength >= std::mem::size_of::<SOCKADDR_IN>() as i32
                    && !address.lpSockaddr.is_null()
                {
                    let sockaddr = unsafe { &*(address.lpSockaddr as *const SOCKADDR_IN) };
                    if sockaddr.sin_family == AF_INET {
                        has_ipv4 = true;
                        break;
                    }
                }
                unicast = unsafe { (*unicast).Next };
            }
            adapters.push(AdapterSnapshot {
                friendly_name,
                description,
                oper_up,
                has_ipv4,
                if_index,
                if_type,
                is_loopback,
            });
            current = entry.Next;
        }
        adapters_ok = true;
        break;
    }
    if !adapters_ok {
        return false;
    }
    let up_ifindices: std::collections::HashSet<u32> = adapters
        .iter()
        .filter(|a| a.oper_up && a.has_ipv4 && !is_virtual_or_tunnel_adapter(a))
        .map(|a| a.if_index)
        .collect();
    if up_ifindices.is_empty() {
        return false;
    }

    let mut ready = false;
    unsafe {
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        if GetIpForwardTable2(AF_INET, &mut table) != NO_ERROR || table.is_null() {
            return false;
        }
        let count = (*table).NumEntries as usize;
        let rows = (*table).Table.as_ptr();
        for index in 0..count {
            let row = &*rows.add(index);
            if row.DestinationPrefix.Prefix.si_family == AF_INET
                && row.DestinationPrefix.PrefixLength == 0
                && row.Loopback.0 == 0
                && row.Metric < DUMMY_ROUTE_METRIC_THRESHOLD
                && up_ifindices.contains(&row.InterfaceIndex)
            {
                ready = true;
                break;
            }
        }
        FreeMibTable(table.cast());
    }
    ready
}

#[cfg(not(windows))]
fn has_ipv4_default_route() -> bool {
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminateOutcome {
    Terminated,
    AlreadyExited,
    AlreadyExiting,
    ImageMismatch,
}

/// Verifies `pid`'s executable image and terminates it through ONE handle
/// (`PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE`),
/// closing the PID-reuse window and ensuring `WaitForSingleObject` actually waits.
#[cfg(windows)]
fn terminate_matching_process<F>(pid: u32, matches_image: F) -> Result<TerminateOutcome, String>
where
    F: FnOnce(&str) -> bool,
{
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    const STILL_ACTIVE_CODE: u32 = 259;

    unsafe {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        let handle = match OpenProcess(access, false, pid) {
            Ok(raw) => OwnedHandle(raw),
            Err(open_err) => {
                // Only surface an error if the PID actually belongs to a still-live
                // matching image (non-matching system processes are expected to deny access).
                let Ok(q_raw) = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                ) else {
                    return Ok(TerminateOutcome::ImageMismatch);
                };
                let q_handle = OwnedHandle(q_raw);
                let Some(path) = query_image_lower(q_handle.0) else {
                    return Ok(TerminateOutcome::ImageMismatch);
                };
                if !matches_image(&path) {
                    return Ok(TerminateOutcome::ImageMismatch);
                }
                let mut exit_code = STILL_ACTIVE_CODE;
                let exited = WaitForSingleObject(q_handle.0, 0) == WAIT_OBJECT_0
                    || (GetExitCodeProcess(q_handle.0, &mut exit_code).is_ok()
                        && exit_code != STILL_ACTIVE_CODE);
                if exited {
                    return Ok(TerminateOutcome::AlreadyExited);
                }
                return Err(format!("OpenProcess: {open_err}"));
            }
        };

        let Some(path) = query_image_lower(handle.0) else {
            return Ok(TerminateOutcome::ImageMismatch);
        };
        if !matches_image(&path) {
            return Ok(TerminateOutcome::ImageMismatch);
        }

        let mut exit_code = STILL_ACTIVE_CODE;
        if WaitForSingleObject(handle.0, 0) == WAIT_OBJECT_0
            || (GetExitCodeProcess(handle.0, &mut exit_code).is_ok()
                && exit_code != STILL_ACTIVE_CODE)
        {
            return Ok(TerminateOutcome::AlreadyExited);
        }

        match TerminateProcess(handle.0, 0) {
            Ok(()) => {
                // Bounded wait: helper must not linger indefinitely; app re-checks TUN/SOCKS.
                let _ = WaitForSingleObject(handle.0, 2000);
                Ok(TerminateOutcome::Terminated)
            }
            Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                // With PROCESS_TERMINATE already granted on `handle`, Windows returns
                // ERROR_ACCESS_DENIED (from STATUS_PROCESS_IS_TERMINATING) while a
                // previously killed process is finishing kernel IRP teardown (e.g. Wintun).
                let _ = WaitForSingleObject(handle.0, 500);
                Ok(TerminateOutcome::AlreadyExiting)
            }
            Err(error) => Err(format!("TerminateProcess: {error}")),
        }
    }
}

#[cfg(not(windows))]
fn terminate_matching_process<F>(_pid: u32, _matches_image: F) -> Result<TerminateOutcome, String>
where
    F: FnOnce(&str) -> bool,
{
    Ok(TerminateOutcome::ImageMismatch)
}
