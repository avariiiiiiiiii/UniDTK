//! Android kernel OTA updater (`r[kernel.core-invisible]`, `r[install.data-in-localappdata]`).
//!
//! Mirrors the Windows updater contract exactly (same `"ota-state"` JSON shape consumed by
//! `core/ui/menu.rs`), but the payload is the release's signed Android APK:
//! checks public GitHub Releases (`ota-manifest.json`), verifies the manifest's Ed25519
//! signature against the compiled-in public key, enforces SemVer + `versionCode` upgrade
//! ordering (no downgrades), downloads the APK into the app's `filesDir/updates/` with
//! HTTP Range resume and streaming SHA-256 checks, and hands the staged APK to the
//! system PackageInstaller through the JNI bridge on explicit user approval.

#![cfg(target_os = "android")]

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Digest;

use crate::ota_manifest::{
    is_newer_android, is_newer_version, is_safe_apk_filename, verify_manifest, OtaAndroidAsset,
    OtaManifest, DEFAULT_MANIFEST_URL,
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
    status: String, // idle | checking | up_to_date | available | downloading | ready | error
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

/// Version code of the installed launcher package, 0 when the bridge is unavailable.
fn current_version_code() -> u32 {
    unidtk_api::android_bridge::platform()
        .map(|p| p.app_version_code())
        .unwrap_or(0)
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
        let scheme_ok = parsed.scheme() == "https" || (cfg!(test) && parsed.scheme() == "http");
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
    let mut f = fs::File::open(path)
        .map_err(|e| format!("не удалось открыть {}: {e}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("ошибка чтения {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Snapshot shape identical to the Windows updater (the menu parses these exact keys),
/// plus `"platform": "android"`; `update` describes the signed APK asset.
fn snapshot_from(st: &RuntimeState) -> Value {
    let update = st.manifest.as_ref().and_then(|m| {
        m.android.as_ref().map(|apk| {
            json!({
                "version": m.version,
                "tag": m.tag,
                "publishedAt": m.published_at,
                "notes": m.notes,
                "filename": apk.filename,
                "size": apk.size,
                "sha256": apk.sha256,
            })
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
        "platform": "android",
    })
}

fn publish_snapshot(st: &RuntimeState) -> Value {
    let snap = snapshot_from(st);
    crate::events::publish(EVENT, snap.clone());
    snap
}

/// Loads persisted OTA config from `redb` into memory.
pub fn init_from_db(db: &UniDtkDatabase) {
    let cfg = db.get_ota_config().unwrap_or_default();
    let snap = {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.config = cfg;
        snapshot_from(&guard)
    };
    crate::events::publish(EVENT, snap);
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

fn verify_staged_apk(path: &Path, apk: &OtaAndroidAsset) -> Result<(), String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("файл обновления не найден ({}): {e}", path.display()))?;
    if !meta.is_file() || meta.len() != apk.size {
        return Err(format!(
            "размер APK ({}) не совпадает с манифестом ({})",
            meta.len(),
            apk.size
        ));
    }
    let sha = sha256_file(path)?;
    if !sha.eq_ignore_ascii_case(&apk.sha256) {
        return Err("SHA-256 APK не совпадает с подписанным манифестом".into());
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
            let Some(apk) = manifest.android.clone() else {
                // A newer release without an APK must not read as "up to date".
                if is_newer_version(CURRENT_VERSION, &manifest.version) {
                    guard.status = "error".into();
                    guard.manifest = Some(manifest.clone());
                    guard.staged_path = None;
                    guard.bytes_done = 0;
                    guard.bytes_total = 0;
                    guard.message = Some(format!(
                        "В релизе v{} нет Android APK",
                        manifest.version
                    ));
                    return Ok(publish_snapshot(&guard));
                }
                guard.status = "up_to_date".into();
                guard.manifest = None;
                guard.staged_path = None;
                guard.bytes_done = 0;
                guard.bytes_total = 0;
                guard.message = Some("Установлена актуальная версия".into());
                return Ok(publish_snapshot(&guard));
            };
            if !is_newer_android(
                CURRENT_VERSION,
                current_version_code(),
                &manifest.version,
                apk.version_code,
            ) {
                guard.status = "up_to_date".into();
                guard.manifest = None;
                guard.staged_path = None;
                guard.bytes_done = 0;
                guard.bytes_total = 0;
                guard.message = Some("Установлена актуальная версия".into());
                return Ok(publish_snapshot(&guard));
            }
            let staged = unidtk_api::paths::updates_dir().join(&apk.filename);
            if staged.is_file() && verify_staged_apk(&staged, &apk).is_ok() {
                guard.status = "ready".into();
                guard.bytes_done = apk.size;
                guard.bytes_total = apk.size;
                guard.staged_path = Some(staged);
                guard.manifest = Some(manifest);
                guard.message = Some("Обновление загружено и готово к установке".into());
            } else {
                guard.status = "available".into();
                guard.bytes_done = 0;
                guard.bytes_total = apk.size;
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

/// Removes stale `.apk` / `.part` artifacts, keeping the files of the update being staged.
fn cleanup_stale_apks(dir: &Path, keep: &[&Path]) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || keep.iter().any(|k| path.as_path() == *k) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".apk") || name.ends_with(".part") {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Downloads the verified APK asset with HTTP Range resume and streaming SHA-256 (`ota_download`).
pub fn download_now() -> Result<Value, String> {
    let (manifest, apk) = {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Err("операция обновления уже выполняется".into());
        }
        let Some(m) = guard.manifest.clone() else {
            return Err("нет доступного обновления — сначала выполните проверку".into());
        };
        let Some(apk) = m.android.clone() else {
            return Err("в этом релизе нет Android APK".into());
        };
        if !is_newer_android(
            CURRENT_VERSION,
            current_version_code(),
            &m.version,
            apk.version_code,
        ) {
            return Err("доступная версия не новее установленной".into());
        }
        verify_manifest(&m)?;
        let dir = unidtk_api::paths::updates_dir();
        let final_path = dir.join(&apk.filename);
        if final_path.is_file() && verify_staged_apk(&final_path, &apk).is_ok() {
            guard.status = "ready".into();
            guard.staged_path = Some(final_path.clone());
            guard.bytes_done = apk.size;
            guard.bytes_total = apk.size;
            guard.message = Some("Обновление загружено и готово к установке".into());
            return Ok(publish_snapshot(&guard));
        }
        guard.in_flight = true;
        guard.status = "downloading".into();
        guard.bytes_done = 0;
        guard.bytes_total = apk.size;
        guard.message = None;
        publish_snapshot(&guard);
        (m, apk)
    };

    let dir = unidtk_api::paths::updates_dir();
    let final_path = dir.join(&apk.filename);
    let mut part_os = final_path.as_os_str().to_os_string();
    part_os.push(".part");
    let part_path = PathBuf::from(part_os);

    cleanup_stale_apks(&dir, &[final_path.as_path(), part_path.as_path()]);

    let res = download_apk_to_part(&apk, &part_path, &final_path);
    let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.in_flight = false;
    match res {
        Ok(()) => {
            guard.status = "ready".into();
            guard.staged_path = Some(final_path.clone());
            guard.bytes_done = apk.size;
            guard.bytes_total = apk.size;
            guard.message = Some("Обновление загружено и проверено".into());
            crate::log_line(format!(
                "ota: staged apk {} (v{} code {})",
                final_path.display(),
                manifest.version,
                apk.version_code
            ));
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

fn download_apk_to_part(
    apk: &OtaAndroidAsset,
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
            let resume_from = if existing < apk.size {
                existing
            } else {
                let _ = fs::remove_file(part_path);
                0
            };
            let range_hdr = (resume_from > 0).then(|| format!("bytes={resume_from}-"));
            match http_get_allowlisted(transport, &apk.url, range_hdr.as_deref()) {
                Ok(FetchOutcome::NotFound) => {
                    return Err("файл APK не найден на сервере (404)".into());
                }
                Ok(FetchOutcome::Ok(resp)) => {
                    let status = resp.status();
                    let append = resume_from > 0 && status == 206;
                    let mut done = if append { resume_from } else { 0 };
                    // Streaming SHA-256 over the whole file: the resumed prefix first,
                    // then every newly received chunk.
                    let mut hasher = sha2::Sha256::new();
                    if append {
                        let mut prefix = fs::File::open(part_path)
                            .map_err(|e| format!("не удалось открыть .part: {e}"))?;
                        let mut buf = [0u8; 64 * 1024];
                        loop {
                            let n = prefix
                                .read(&mut buf)
                                .map_err(|e| format!("ошибка чтения .part: {e}"))?;
                            if n == 0 {
                                break;
                            }
                            hasher.update(&buf[..n]);
                        }
                    }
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
                                if done > apk.size {
                                    let _ = fs::remove_file(part_path);
                                    return Err(
                                        "размер файла превысил заявленный в манифесте".into()
                                    );
                                }
                                hasher.update(&buf[..n]);
                                file.write_all(&buf[..n])
                                    .map_err(|e| format!("ошибка записи .part: {e}"))?;
                                if last_emit.elapsed() >= PROGRESS_INTERVAL {
                                    let mut guard =
                                        state_lock().lock().unwrap_or_else(|p| p.into_inner());
                                    guard.bytes_done = done;
                                    guard.bytes_total = apk.size;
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
                    if done != apk.size {
                        last_err = format!("загружено {done} из {} байт", apk.size);
                        continue;
                    }
                    let sha = hex_lower(&hasher.finalize());
                    if !sha.eq_ignore_ascii_case(&apk.sha256) {
                        let _ = fs::remove_file(part_path);
                        return Err("SHA-256 APK не совпадает с подписанным манифестом".into());
                    }
                    if final_path.exists() {
                        let _ = fs::remove_file(final_path);
                    }
                    fs::rename(part_path, final_path)
                        .map_err(|e| format!("не удалось сохранить APK: {e}"))?;
                    return Ok(());
                }
                Err(e) => last_err = e,
            }
        }
        std::thread::sleep(Duration::from_secs(u64::from(attempt)));
    }
    Err(format!("не удалось скачать обновление: {last_err}"))
}

/// Re-verifies the staged APK and hands it to the system PackageInstaller (`ota_install`).
///
/// The status stays `"ready"` in every outcome so the user can retry: the message carries
/// the system-installer hint, the "Install unknown apps" instruction, or the failure reason.
pub fn install_now() -> Result<Value, String> {
    let (manifest, apk, staged) = {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Err("операция обновления уже выполняется".into());
        }
        let Some(manifest) = guard.manifest.clone() else {
            return Err("нет подготовленного обновления".into());
        };
        let Some(apk) = manifest.android.clone() else {
            return Err("в этом релизе нет Android APK".into());
        };
        let Some(staged) = guard.staged_path.clone() else {
            return Err("APK ещё не загружен".into());
        };
        if !is_newer_android(
            CURRENT_VERSION,
            current_version_code(),
            &manifest.version,
            apk.version_code,
        ) {
            return Err("установка более старой или текущей версии запрещена".into());
        }
        if !is_safe_apk_filename(&apk.filename) {
            return Err("небезопасное имя файла APK".into());
        }
        let updates_root = unidtk_api::paths::updates_dir();
        if staged.parent() != Some(updates_root.as_path()) {
            return Err("файл APK находится вне каталога updates".into());
        }
        verify_manifest(&manifest)?;
        verify_staged_apk(&staged, &apk)?;
        guard.in_flight = true;
        (manifest, apk, staged)
    };

    let call_result = match unidtk_api::android_bridge::platform() {
        Some(platform) => platform.install_apk(&staged.to_string_lossy()),
        None => Err("android bridge unavailable".into()),
    };

    let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.in_flight = false;
    match call_result {
        Ok(reply) if reply == "ok" => {
            guard.status = "ready".into();
            guard.message =
                Some("Открыт системный установщик Android — подтвердите обновление".into());
            crate::log_line(format!(
                "ota: system installer opened for {} (v{} -> v{} code {})",
                staged.display(),
                CURRENT_VERSION,
                manifest.version,
                apk.version_code
            ));
            Ok(publish_snapshot(&guard))
        }
        Ok(reply) if reply == "permission_required" => {
            guard.status = "ready".into();
            guard.message = Some(
                "Разрешите установку из UniDTK в открывшихся настройках Android, затем нажмите «Установить» ещё раз"
                    .into(),
            );
            Ok(publish_snapshot(&guard))
        }
        Ok(other) => {
            let err = format!("неожиданный ответ установщика Android: {other}");
            guard.status = "ready".into();
            guard.message = Some(err.clone());
            publish_snapshot(&guard);
            Err(err)
        }
        Err(err) => {
            guard.status = "ready".into();
            guard.message = Some(err.clone());
            publish_snapshot(&guard);
            Err(err)
        }
    }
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

    fn apk_asset(dir: &Path, payload: &[u8]) -> (PathBuf, OtaAndroidAsset) {
        let file = dir.join("unidtk-android.apk");
        fs::write(&file, payload).unwrap();
        let sha = sha256_file(&file).unwrap();
        let apk = OtaAndroidAsset {
            filename: "unidtk-android.apk".into(),
            url: "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v9.9.9/unidtk-android.apk".into(),
            size: payload.len() as u64,
            sha256: sha,
            version_code: 10200,
        };
        (file, apk)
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
    fn staged_apk_verification_catches_size_and_hash_mismatch() {
        let dir = std::env::temp_dir().join(format!("unidtk_ota_droid_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let (file, apk) = apk_asset(&dir, b"fake-apk-payload-bytes");
        verify_staged_apk(&file, &apk).expect("valid staged apk passes");

        let mut wrong_sha = apk.clone();
        wrong_sha.sha256 = "0".repeat(64);
        assert!(verify_staged_apk(&file, &wrong_sha).is_err());

        let mut wrong_size = apk.clone();
        wrong_size.size += 1;
        assert!(verify_staged_apk(&file, &wrong_size).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_shape_matches_the_menu_contract() {
        let manifest = OtaManifest {
            version: "9.9.9".into(),
            tag: "v9.9.9".into(),
            published_at: "2026-12-29T12:00:00Z".into(),
            notes: "notes".into(),
            installer: crate::ota_manifest::OtaInstallerAsset {
                filename: "UniDTK_9.9.9_x64-setup.exe".into(),
                url: "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v9.9.9/UniDTK_9.9.9_x64-setup.exe".into(),
                size: 1,
                sha256: "a".repeat(64),
            },
            android: Some(OtaAndroidAsset {
                filename: "unidtk-android.apk".into(),
                url: "https://github.com/avariiiiiiiiii/UniDTK/releases/download/v9.9.9/unidtk-android.apk".into(),
                size: 26_800_000,
                sha256: "c".repeat(64),
                version_code: 10200,
            }),
            signature: String::new(),
        };
        let st = RuntimeState {
            status: "available".into(),
            manifest: Some(manifest),
            staged_path: None,
            bytes_done: 0,
            bytes_total: 26_800_000,
            message: None,
            config: OtaConfig::default(),
            in_flight: false,
        };
        let snap = snapshot_from(&st);
        // Every key `core/ui/menu.rs` `OtaUiState::from_value` reads must be present.
        for key in [
            "currentVersion",
            "status",
            "update",
            "bytesDone",
            "bytesTotal",
            "staged",
            "message",
            "autoCheck",
            "lastCheckedAt",
        ] {
            assert!(snap.get(key).is_some(), "missing snapshot key {key}");
        }
        assert_eq!(snap["platform"], "android");
        assert_eq!(snap["status"], "available");
        let update = &snap["update"];
        assert_eq!(update["version"], "9.9.9");
        assert_eq!(update["tag"], "v9.9.9");
        assert_eq!(update["filename"], "unidtk-android.apk");
        assert_eq!(update["size"], 26_800_000u64);
        assert_eq!(update["sha256"], "c".repeat(64));
    }

    #[test]
    fn cleanup_removes_stale_apks_but_keeps_the_staged_pair() {
        let dir = std::env::temp_dir().join(format!("unidtk_ota_clean_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let final_path = dir.join("unidtk-android.apk");
        let part_path = dir.join("unidtk-android.apk.part");
        let stale_apk = dir.join("UniDTK-0.1.0-arm64.apk");
        let stale_part = dir.join("UniDTK-0.1.0-arm64.apk.part");
        let unrelated = dir.join("notes.txt");
        for f in [&final_path, &part_path, &stale_apk, &stale_part, &unrelated] {
            fs::write(f, b"x").unwrap();
        }
        cleanup_stale_apks(&dir, &[final_path.as_path(), part_path.as_path()]);
        assert!(final_path.is_file());
        assert!(part_path.is_file());
        assert!(!stale_apk.exists());
        assert!(!stale_part.exists());
        assert!(unrelated.is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
