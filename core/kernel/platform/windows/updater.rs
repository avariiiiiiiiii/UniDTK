//! Kernel OTA updater (`r[kernel.core-invisible]`, `r[install.data-in-localappdata]`).
//!
//! Checks public GitHub Releases (`ota-manifest.json`), verifies the manifest's
//! Ed25519 signature against the compiled-in public key, enforces strict SemVer
//! upgrade ordering (no downgrades), downloads the signed NSIS installer into
//! `%LOCALAPPDATA%\UniDTK\updates\` with HTTP Range resume and SHA-256 checks,
//! and launches silent `/S /RELAUNCH` installation on explicit user approval.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;

use crate::ota_manifest::{
    is_newer_version, is_safe_installer_filename, verify_manifest, OtaManifest,
    DEFAULT_MANIFEST_URL,
};
use crate::unidtk_db::UniDtkDatabase;

/// State event published on the kernel event bus whenever OTA status changes.
pub const EVENT: &str = "ota-state";

/// Running application version from `toolchain/Cargo.toml` (single source of truth).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Local sing-box SOCKS5 inbound port (fallback when direct HTTPS is blocked).
const SOCKS_PORT: u16 = 12908;
const MAX_REDIRECTS: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(25);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const AUTO_CHECK_INTERVAL_SECS: i64 = 6 * 3600;
const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(20);
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const USER_AGENT: &str = concat!("UniDTK/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OtaConfig {
    #[serde(default = "default_auto_check")]
    pub auto_check: bool,
    #[serde(default)]
    pub last_checked_at: i64,
}

fn default_auto_check() -> bool {
    true
}

impl Default for OtaConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            last_checked_at: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct RuntimeState {
    status: String, // idle | checking | up_to_date | available | downloading | ready | installing | error
    manifest: Option<OtaManifest>,
    staged_path: Option<PathBuf>,
    bytes_done: u64,
    bytes_total: u64,
    message: Option<String>,
    config: OtaConfig,
    in_flight: bool,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            status: "idle".into(),
            manifest: None,
            staged_path: None,
            bytes_done: 0,
            bytes_total: 0,
            message: None,
            config: OtaConfig::default(),
            in_flight: false,
        }
    }
}

static STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();

fn state_lock() -> &'static Mutex<RuntimeState> {
    STATE.get_or_init(|| Mutex::new(RuntimeState::default()))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn manifest_url() -> String {
    std::env::var("UNIDTK_OTA_MANIFEST_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_MANIFEST_URL.to_string())
}

fn is_allowed_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if cfg!(test) && (h == "127.0.0.1" || h == "localhost") {
        return true;
    }
    h == "github.com"
        || h.ends_with(".github.com")
        || h == "githubusercontent.com"
        || h.ends_with(".githubusercontent.com")
}

fn is_non_public_ip(host: &str) -> bool {
    if cfg!(test) {
        return false;
    }
    let h = host.trim_matches(['[', ']']);
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        Ok(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

#[derive(Clone, Copy)]
enum Transport {
    Direct,
    Socks,
}

impl Transport {
    fn agent(self) -> Result<ureq::Agent, String> {
        let builder = ureq::AgentBuilder::new()
            .user_agent(USER_AGENT)
            .redirects(0)
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_read(READ_TIMEOUT)
            .timeout_write(WRITE_TIMEOUT);
        let builder = match self {
            Transport::Direct => builder,
            Transport::Socks => {
                let proxy = ureq::Proxy::new(format!("socks5://127.0.0.1:{SOCKS_PORT}"))
                    .map_err(|e| format!("SOCKS5 proxy error: {e}"))?;
                builder.proxy(proxy)
            }
        };
        Ok(builder.build())
    }
}

enum FetchOutcome {
    Ok(ureq::Response),
    NotFound,
}

fn http_get_allowlisted(
    transport: Transport,
    start_url: &str,
    range: Option<&str>,
) -> Result<FetchOutcome, String> {
    let agent = transport.agent()?;
    let mut current = start_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = url::Url::parse(&current).map_err(|e| format!("некорректный URL: {e}"))?;
        let scheme_ok = parsed.scheme() == "https"
            || (cfg!(test) && parsed.scheme() == "http");
        if !scheme_ok {
            return Err("OTA URL должен использовать HTTPS".into());
        }
        let host = parsed.host_str().unwrap_or("");
        if !is_allowed_host(host) || is_non_public_ip(host) {
            return Err(format!("неразрешённый хост OTA: {host}"));
        }
        let mut req = agent.get(&current);
        if let Some(r) = range {
            req = req.set("Range", r);
        }
        match req.call() {
            Ok(resp) if (300..400).contains(&resp.status()) => {
                let loc = resp
                    .header("Location")
                    .ok_or_else(|| "редирект без Location".to_string())?;
                current = parsed
                    .join(loc)
                    .map_err(|e| format!("некорректный Location: {e}"))?
                    .to_string();
            }
            Ok(resp) => return Ok(FetchOutcome::Ok(resp)),
            Err(ureq::Error::Status(404, _)) => return Ok(FetchOutcome::NotFound),
            Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => {
                let loc = resp
                    .header("Location")
                    .ok_or_else(|| "редирект без Location".to_string())?;
                current = parsed
                    .join(loc)
                    .map_err(|e| format!("некорректный Location: {e}"))?
                    .to_string();
            }
            Err(e) => return Err(format!("ошибка сети OTA: {e}")),
        }
    }
    Err("превышен лимит редиректов OTA".into())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("не удалось открыть {}: {e}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("ошибка чтения {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn snapshot_from(st: &RuntimeState) -> Value {
    let update = st.manifest.as_ref().map(|m| {
        json!({
            "version": m.version,
            "tag": m.tag,
            "publishedAt": m.published_at,
            "notes": m.notes,
            "filename": m.installer.filename,
            "size": m.installer.size,
            "sha256": m.installer.sha256,
        })
    });
    json!({
        "currentVersion": CURRENT_VERSION,
        "status": st.status,
        "update": update,
        "bytesDone": st.bytes_done,
        "bytesTotal": st.bytes_total,
        "staged": st.staged_path.as_ref().is_some_and(|p| p.is_file()),
        "message": st.message,
        "autoCheck": st.config.auto_check,
        "lastCheckedAt": st.config.last_checked_at,
    })
}

fn publish_snapshot(st: &RuntimeState) -> Value {
    let snap = snapshot_from(st);
    crate::events::publish(EVENT, snap.clone());
    snap
}

/// Loads persisted OTA config from `redb` into memory and removes stale staged installers.
pub fn init_from_db(db: &UniDtkDatabase) {
    let cfg = db.get_ota_config().unwrap_or_default();
    let snap = {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.config = cfg;
        snapshot_from(&guard)
    };
    crate::events::publish(EVENT, snap);
    cleanup_stale_updates();
}

/// Removes finished or orphaned update artifacts for versions <= `CURRENT_VERSION`.
fn cleanup_stale_updates() {
    let dir = unidtk_api::paths::data_dir_view().join("updates");
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(ver) = version_from_setup_filename(&name) {
            if !is_newer_version(CURRENT_VERSION, ver) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn version_from_setup_filename(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("UniDTK_")?;
    let ver = rest.split('_').next()?;
    crate::ota_manifest::SemVer::parse(ver).map(|_| ver)
}

/// Read-only snapshot served over both socket and UI doors (`ota_status`).
pub fn status() -> Value {
    let guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    snapshot_from(&guard)
}

/// Updates persisted OTA configuration (`ota_config_set`).
pub fn set_config(db: &UniDtkDatabase, auto_check: Option<bool>) -> Result<Value, String> {
    let mut cfg = {
        let guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.config.clone()
    };
    if let Some(auto) = auto_check {
        cfg.auto_check = auto;
    }
    db.set_ota_config(&cfg)?;
    let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.config = cfg;
    Ok(publish_snapshot(&guard))
}

fn verify_staged_file(path: &Path, manifest: &OtaManifest) -> Result<(), String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("файл обновления не найден ({}): {e}", path.display()))?;
    if !meta.is_file() || meta.len() != manifest.installer.size {
        return Err(format!(
            "размер файла обновления ({}) не совпадает с манифестом ({})",
            meta.len(),
            manifest.installer.size
        ));
    }
    let sha = sha256_file(path)?;
    if !sha.eq_ignore_ascii_case(&manifest.installer.sha256) {
        return Err("SHA-256 файла обновления не совпадает с подписанным манифестом".into());
    }
    Ok(())
}

/// Fetches, verifies, and evaluates the latest GitHub Release manifest (`ota_check`).
pub fn check_now(db: Option<&UniDtkDatabase>) -> Result<Value, String> {
    {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Ok(snapshot_from(&guard));
        }
        guard.in_flight = true;
        guard.status = "checking".into();
        guard.message = None;
        publish_snapshot(&guard);
    }

    let url = manifest_url();
    let result = fetch_manifest_with_fallback(&url);
    let now = unix_now();

    let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.in_flight = false;
    match result {
        Ok(None) => {
            guard.config.last_checked_at = now;
            if let Some(db) = db {
                let _ = db.set_ota_config(&guard.config);
            }
            guard.status = "up_to_date".into();
            guard.manifest = None;
            guard.staged_path = None;
            guard.bytes_done = 0;
            guard.bytes_total = 0;
            guard.message = Some("Релизы ещё не опубликованы".into());
            Ok(publish_snapshot(&guard))
        }
        Ok(Some(manifest)) => {
            guard.config.last_checked_at = now;
            if let Some(db) = db {
                let _ = db.set_ota_config(&guard.config);
            }
            if !is_newer_version(CURRENT_VERSION, &manifest.version) {
                guard.status = "up_to_date".into();
                guard.manifest = None;
                guard.staged_path = None;
                guard.bytes_done = 0;
                guard.bytes_total = 0;
                guard.message = Some("Установлена актуальная версия".into());
                return Ok(publish_snapshot(&guard));
            }
            let staged = unidtk_api::paths::data_dir_view()
                .join("updates")
                .join(&manifest.installer.filename);
            if staged.is_file() && verify_staged_file(&staged, &manifest).is_ok() {
                guard.status = "ready".into();
                guard.bytes_done = manifest.installer.size;
                guard.bytes_total = manifest.installer.size;
                guard.staged_path = Some(staged);
                guard.manifest = Some(manifest);
                guard.message = Some("Обновление загружено и готово к установке".into());
            } else {
                guard.status = "available".into();
                guard.bytes_done = 0;
                guard.bytes_total = manifest.installer.size;
                guard.staged_path = None;
                guard.manifest = Some(manifest);
                guard.message = None;
            }
            Ok(publish_snapshot(&guard))
        }
        Err(err) => {
            guard.status = "error".into();
            guard.message = Some(err.clone());
            publish_snapshot(&guard);
            Err(err)
        }
    }
}

fn fetch_manifest_with_fallback(url: &str) -> Result<Option<OtaManifest>, String> {
    let transports = if cfg!(test) {
        &[Transport::Direct][..]
    } else {
        &[Transport::Direct, Transport::Socks][..]
    };
    let mut last_err = String::new();
    for &transport in transports {
        match http_get_allowlisted(transport, url, None) {
            Ok(FetchOutcome::NotFound) => return Ok(None),
            Ok(FetchOutcome::Ok(resp)) => {
                let mut body = Vec::new();
                resp.into_reader()
                    .take(MAX_MANIFEST_BYTES + 1)
                    .read_to_end(&mut body)
                    .map_err(|e| format!("ошибка чтения манифеста OTA: {e}"))?;
                if body.len() as u64 > MAX_MANIFEST_BYTES {
                    return Err("манифест OTA превышает лимит 256 КБ".into());
                }
                let manifest: OtaManifest = serde_json::from_slice(&body)
                    .map_err(|e| format!("повреждён JSON манифеста OTA: {e}"))?;
                verify_manifest(&manifest)?;
                return Ok(Some(manifest));
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Downloads the verified installer asset with HTTP Range resume and SHA-256 check (`ota_download`).
pub fn download_now() -> Result<Value, String> {
    let manifest = {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Err("операция обновления уже выполняется".into());
        }
        let Some(m) = guard.manifest.clone() else {
            return Err("нет доступного обновления — сначала выполните проверку".into());
        };
        if !is_newer_version(CURRENT_VERSION, &m.version) {
            return Err("доступная версия не новее установленной".into());
        }
        verify_manifest(&m)?;
        let dir = unidtk_api::paths::updates_dir();
        let final_path = dir.join(&m.installer.filename);
        if final_path.is_file() && verify_staged_file(&final_path, &m).is_ok() {
            guard.status = "ready".into();
            guard.staged_path = Some(final_path);
            guard.bytes_done = m.installer.size;
            guard.bytes_total = m.installer.size;
            guard.message = Some("Обновление загружено и готово к установке".into());
            return Ok(publish_snapshot(&guard));
        }
        guard.in_flight = true;
        guard.status = "downloading".into();
        guard.bytes_total = m.installer.size;
        guard.message = None;
        publish_snapshot(&guard);
        m
    };

    let dir = unidtk_api::paths::updates_dir();
    let final_path = dir.join(&manifest.installer.filename);
    let mut part_os = final_path.as_os_str().to_os_string();
    part_os.push(".part");
    let part_path = PathBuf::from(part_os);

    let res = download_installer_to_part(&manifest, &part_path, &final_path);
    let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.in_flight = false;
    match res {
        Ok(()) => {
            guard.status = "ready".into();
            guard.staged_path = Some(final_path);
            guard.bytes_done = manifest.installer.size;
            guard.bytes_total = manifest.installer.size;
            guard.message = Some("Обновление загружено и проверено".into());
            Ok(publish_snapshot(&guard))
        }
        Err(err) => {
            guard.status = "error".into();
            guard.message = Some(err.clone());
            publish_snapshot(&guard);
            Err(err)
        }
    }
}

fn download_installer_to_part(
    manifest: &OtaManifest,
    part_path: &Path,
    final_path: &Path,
) -> Result<(), String> {
    let transports = if cfg!(test) {
        &[Transport::Direct][..]
    } else {
        &[Transport::Direct, Transport::Socks][..]
    };
    let mut last_err = String::new();
    for attempt in 1..=3u32 {
        for &transport in transports {
            if crate::is_shutting_down() {
                return Err("загрузка прервана при выходе".into());
            }
            let existing = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
            let resume_from = if existing < manifest.installer.size {
                existing
            } else {
                let _ = fs::remove_file(part_path);
                0
            };
            let range_hdr = (resume_from > 0).then(|| format!("bytes={resume_from}-"));
            match http_get_allowlisted(transport, &manifest.installer.url, range_hdr.as_deref()) {
                Ok(FetchOutcome::NotFound) => {
                    return Err("файл установщика не найден на сервере (404)".into());
                }
                Ok(FetchOutcome::Ok(resp)) => {
                    let status = resp.status();
                    let append = resume_from > 0 && status == 206;
                    let mut done = if append { resume_from } else { 0 };
                    let mut file = if append {
                        OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(part_path)
                            .map_err(|e| format!("не удалось открыть .part: {e}"))?
                    } else {
                        fs::File::create(part_path)
                            .map_err(|e| format!("не удалось создать .part: {e}"))?
                    };
                    let mut reader = resp.into_reader();
                    let mut buf = [0u8; 64 * 1024];
                    let mut last_emit = Instant::now();
                    let mut stream_err = None;
                    loop {
                        if crate::is_shutting_down() {
                            return Err("загрузка прервана при выходе".into());
                        }
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                done = done.saturating_add(n as u64);
                                if done > manifest.installer.size {
                                    let _ = fs::remove_file(part_path);
                                    return Err("размер файла превысил заявленный в манифесте".into());
                                }
                                file.write_all(&buf[..n])
                                    .map_err(|e| format!("ошибка записи .part: {e}"))?;
                                if last_emit.elapsed() >= PROGRESS_INTERVAL {
                                    let mut guard =
                                        state_lock().lock().unwrap_or_else(|p| p.into_inner());
                                    guard.bytes_done = done;
                                    guard.bytes_total = manifest.installer.size;
                                    publish_snapshot(&guard);
                                    last_emit = Instant::now();
                                }
                            }
                            Err(e) => {
                                stream_err = Some(format!("обрыв загрузки: {e}"));
                                break;
                            }
                        }
                    }
                    let _ = file.flush();
                    drop(file);
                    if let Some(err) = stream_err {
                        last_err = err;
                        continue;
                    }
                    if done != manifest.installer.size {
                        last_err = format!(
                            "загружено {done} из {} байт",
                            manifest.installer.size
                        );
                        continue;
                    }
                    verify_staged_file(part_path, manifest).inspect_err(|_| {
                        let _ = fs::remove_file(part_path);
                    })?;
                    if final_path.exists() {
                        let _ = fs::remove_file(final_path);
                    }
                    fs::rename(part_path, final_path)
                        .map_err(|e| format!("не удалось сохранить установщик: {e}"))?;
                    return Ok(());
                }
                Err(e) => last_err = e,
            }
        }
        std::thread::sleep(Duration::from_secs(u64::from(attempt)));
    }
    Err(format!("не удалось скачать обновление: {last_err}"))
}

/// Re-verifies the staged installer and launches silent `/S /RELAUNCH` upgrade (`ota_install`).
pub fn install_now() -> Result<Value, String> {
    let (manifest, staged) = {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Err("операция обновления уже выполняется".into());
        }
        let Some(manifest) = guard.manifest.clone() else {
            return Err("нет подготовленного обновления".into());
        };
        let Some(staged) = guard.staged_path.clone() else {
            return Err("установщик ещё не загружен".into());
        };
        if !is_newer_version(CURRENT_VERSION, &manifest.version) {
            return Err("установка более старой или текущей версии запрещена".into());
        }
        if !is_safe_installer_filename(&manifest.installer.filename) {
            return Err("небезопасное имя файла установщика".into());
        }
        let updates_root = unidtk_api::paths::updates_dir();
        if staged.parent() != Some(updates_root.as_path()) {
            return Err("файл установщика находится вне каталога updates".into());
        }
        verify_manifest(&manifest)?;
        verify_staged_file(&staged, &manifest)?;
        guard.in_flight = true;
        guard.status = "installing".into();
        guard.message = Some("Запуск установки и перезапуск UniDTK…".into());
        publish_snapshot(&guard);
        (manifest, staged)
    };

    if let Err(err) = launch_silent_installer(&staged) {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.in_flight = false;
        guard.status = "error".into();
        guard.message = Some(err.clone());
        publish_snapshot(&guard);
        return Err(err);
    }

    crate::log_line(format!(
        "ota: launched silent upgrade installer {} (v{} -> v{})",
        staged.display(),
        CURRENT_VERSION,
        manifest.version
    ));
    Ok(status())
}

fn launch_silent_installer(installer: &Path) -> Result<(), String> {
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let file = HSTRING::from(installer.as_os_str());
    let params = w!("/S /RELAUNCH");
    let dir = installer
        .parent()
        .map(|p| HSTRING::from(p.as_os_str()));
    // Try elevated `runas` first (perMachine Program Files install); fall back to `open`.
    let rc = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            &file,
            params,
            dir.as_ref()
                .map(|d| windows::core::PCWSTR(d.as_ptr()))
                .unwrap_or(windows::core::PCWSTR::null()),
            SW_HIDE,
        )
    };
    if rc.0 as isize > 32 {
        return Ok(());
    }
    let rc2 = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &file,
            params,
            dir.as_ref()
                .map(|d| windows::core::PCWSTR(d.as_ptr()))
                .unwrap_or(windows::core::PCWSTR::null()),
            SW_HIDE,
        )
    };
    if rc2.0 as isize <= 32 {
        return Err(format!(
            "не удалось запустить установщик обновления (код {})",
            rc2.0 as isize
        ));
    }
    Ok(())
}

/// Spawns the deferred background auto-check thread (never blocks startup).
pub fn start_background_checker(app: crate::KernelHandle) {
    let _ = std::thread::Builder::new()
        .name("unidtk-ota".into())
        .spawn(move || {
            // Defer initial check so cold/warm startup pays zero network/CPU cost.
            for _ in 0..STARTUP_CHECK_DELAY.as_secs() {
                if crate::is_shutting_down() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            loop {
                if crate::is_shutting_down() {
                    return;
                }
                let should_check = {
                    let guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
                    guard.config.auto_check
                        && !guard.in_flight
                        && unix_now().saturating_sub(guard.config.last_checked_at)
                            >= AUTO_CHECK_INTERVAL_SECS
                };
                if should_check {
                    let db = app.db();
                    match check_now(db.as_deref()) {
                        Ok(snap) => {
                            let st = snap["status"].as_str().unwrap_or("idle");
                            crate::log_line(format!("ota: background check finished ({st})"));
                        }
                        Err(e) => {
                            crate::log_line(format!("ota: background check skipped/failed: {e}"));
                        }
                    }
                }
                // Sleep in 5 s slices up to 15 min so shutdown exits promptly.
                for _ in 0..180 {
                    if crate::is_shutting_down() {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_filename_version_extraction() {
        assert_eq!(
            version_from_setup_filename("UniDTK_0.2.0_x64-setup.exe"),
            Some("0.2.0")
        );
        assert_eq!(
            version_from_setup_filename("UniDTK_0.2.0_x64-setup.exe.part"),
            Some("0.2.0")
        );
        assert_eq!(version_from_setup_filename("random.exe"), None);
    }

    #[test]
    fn ota_host_allowlist_checks_github_only() {
        assert!(is_allowed_host("github.com"));
        assert!(is_allowed_host("objects.githubusercontent.com"));
        assert!(is_allowed_host("release-assets.githubusercontent.com"));
        assert!(!is_allowed_host("evil.example.com"));
        assert!(!is_allowed_host("github.com.evil.org"));
    }

    #[test]
    fn staged_file_verification_catches_size_and_hash_mismatch() {
        let dir = std::env::temp_dir().join(format!("unidtk_ota_verify_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("UniDTK_9.9.9_x64-setup.exe");
        let payload = b"fake-nsis-payload-bytes";
        fs::write(&file, payload).unwrap();
        let sha = sha256_file(&file).unwrap();

        let manifest = OtaManifest {
            version: "9.9.9".into(),
            tag: "v9.9.9".into(),
            published_at: String::new(),
            notes: String::new(),
            installer: crate::ota_manifest::OtaInstallerAsset {
                filename: "UniDTK_9.9.9_x64-setup.exe".into(),
                url: "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v9.9.9/UniDTK_9.9.9_x64-setup.exe".into(),
                size: payload.len() as u64,
                sha256: sha.clone(),
            },
            android: None,
            signature: String::new(),
        };
        verify_staged_file(&file, &manifest).expect("valid staged file passes");

        let mut wrong_sha = manifest.clone();
        wrong_sha.installer.sha256 = "0".repeat(64);
        assert!(verify_staged_file(&file, &wrong_sha).is_err());

        let mut wrong_size = manifest;
        wrong_size.installer.size += 1;
        assert!(verify_staged_file(&file, &wrong_size).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
