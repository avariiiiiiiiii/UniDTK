#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(not(target_os = "android"))]
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
#[cfg(not(target_os = "android"))]
use unidtk_api::paths::vpn_helper_exe;

#[cfg(target_os = "android")]
mod android_tun;
mod hwid;
mod ru_routing;
mod settings;
mod subscription;
use settings::{store, SettingsStore, Snapshot, VpnSettings};
use unidtk_api::settings::{ModuleSettings, SettingKind, SettingSpec};

/// What the VPN shows in the menu's declared fields (`r[modules.settings-contract]`).
const DECLARED_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        key: "subscriptions",
        label: "Подписки",
        summary: "Ссылки на подписки; серверы всех подписок в одном списке",
        kind: SettingKind::TextList { placeholder: "https://…", max_items: 8, max_chars: 4096 },
        secret: true,
    },
    SettingSpec {
        key: "auto_connect",
        label: "Подключаться при запуске",
        summary: "VPN включится сам, когда запустится UniDTK",
        kind: SettingKind::Switch { default: false },
        secret: false,
    },
];

/// The kernel's keeper of [`DECLARED_SETTINGS`], from the module's context.
static DECLARED: std::sync::OnceLock<Arc<dyn ModuleSettings>> = std::sync::OnceLock::new();

/// Moves what the old record held for the menu into the settings contract, once each (a
/// stored version means it moved, or the person has set it since): the subscription
/// address, auto-connect and the home server; then the remembered server becomes a key of
/// the first subscription. Never stops start-up: an error is logged and start-up goes on.
fn migrate_settings(store: &SettingsStore, declared: &dyn ModuleSettings) {
    let record = store.raw_record().unwrap_or(serde_json::Value::Null);
    let mut moved = Vec::new();
    let mut move_value = |key: &str, value: serde_json::Value| match declared.get(key) {
        Ok(current) if current.version == 0 => match declared.set(key, value, Some(0)) {
            Ok(_) => moved.push(key.to_string()),
            Err(error) => unidtk_api::log(format!("vpn: {key} not moved into the settings contract: {error}")),
        },
        Ok(_) => {}
        Err(error) => unidtk_api::log(format!("vpn: {key} not moved into the settings contract: {error}")),
    };
    if let Some(url) = record["subscription_url"].as_str().map(str::trim).filter(|url| !url.is_empty()) {
        match subscription::normalize_link(url) {
            Ok(url) if !url.is_empty() => move_value("subscriptions", json!([url])),
            Ok(_) => {}
            Err(error) => unidtk_api::log(format!("vpn: the stored subscription was not moved: {error}")),
        }
    }
    if record["auto_connect"] == true {
        move_value("auto_connect", json!(true));
    }
    if !moved.is_empty() {
        unidtk_api::log(format!("vpn: moved into the settings contract: {}", moved.join(", ")));
    }
    // A remembered server from the one-subscription days is a plain tag; it becomes the
    // key of the first subscription's server of that name. Check read-only first so
    // normal startups skip an unconditional synchronous redb write transaction.
    if let Ok((_, subscriptions)) = store.subscriptions() {
        if let Some(first) = subscriptions.first() {
            let plain = |tag: &str| !subscriptions.iter().any(|sub| tag.starts_with(&format!("{}/", sub.id)));
            let needs_prefix = store.read().is_ok_and(|settings| {
                settings.last_tag.as_deref().is_some_and(plain)
                    || (!settings.default_tag.is_empty() && plain(&settings.default_tag))
            });
            if needs_prefix {
                let _ = store.update(|settings| {
                    if let Some(tag) = settings.last_tag.take() {
                        settings.last_tag = Some(if plain(&tag) { format!("{}/{tag}", first.id) } else { tag });
                    }
                    if !settings.default_tag.is_empty() && plain(&settings.default_tag) {
                        settings.default_tag = format!("{}/{}", first.id, settings.default_tag);
                    }
                });
            }
        }
    }
}

/// The remembered server's subscription, when it is one of the current ones.
fn subscription_of<'a>(key: &str, subscriptions: &'a [settings::Subscription]) -> Option<&'a settings::Subscription> {
    subscriptions.iter().find(|sub| key.starts_with(&format!("{}/", sub.id)))
}

/// Connect at start-up; off when the contract cannot be read.
fn auto_connect_on() -> bool {
    DECLARED.get().and_then(|declared| declared.get("auto_connect").ok()).is_some_and(|stored| stored.value == true)
}


/// The child processes of the desktop module (`sing-box check`, the server check's own
/// core, the network snapshot's shell commands) must never flash a console window. Android
/// has no child processes at all — the engine is a library in this process.
#[cfg(not(target_os = "android"))]
trait NoConsole {
    fn no_console(&mut self) -> &mut Self;
}

#[cfg(windows)]
impl NoConsole for Command {
    fn no_console(&mut self) -> &mut Self {
        self.creation_flags(CREATE_NO_WINDOW)
    }
}

#[cfg(all(not(windows), not(target_os = "android")))]
impl NoConsole for Command {
    fn no_console(&mut self) -> &mut Self {
        self
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const SOCKS_PORT: u16 = 12908;
const TUN_NAME: &str = "wallpaper-tun";

/// Publishes the current tunnel state to the contract.
///
/// The module used to call `telegram::on_vpn_state_changed()`, and telegram called
/// `vpn::is_connected()`, forming a cycle between two modules. Now vpn
/// only declares its state, and telegram subscribes to the event: Cargo no longer
/// lets them depend on each other.
fn publish_vpn_state() {
    unidtk_api::emit(
        "vpn",
        json!({
            "connected": is_connected(),
            "connecting": is_connecting(),
            "auto_connect": auto_connect_on(),
        }),
    );
}

// unidtk.exe itself must stay unelevated (see build.rs for why —
// an elevated wallpaper window can't be reparented under explorer.exe's
// WorkerW due to UIPI). TUN creation needs admin, so sing-box runs via a
// pre-registered elevated scheduled task; this process starts/stops it
// directly through the Windows Task Scheduler 2.0 COM API, which doesn't
// itself require elevation once the task exists.
#[cfg(not(target_os = "android"))]
const SINGBOX_TASK: &str = "UniDTKSingbox";
#[cfg(not(target_os = "android"))]
const VPN_STOP_TASK: &str = "UniDTKVpnStop";

/// UniDTK data directory (comes from the contract, not a local copy of the logic).
fn data_dir() -> std::path::PathBuf {
    unidtk_api::paths::data_dir()
}

/// sing-box binary to run: our bundled extended fork (XHTTP support), resolved
/// through the contract so telegram does not need this module to find it.
#[cfg(not(target_os = "android"))]
pub(crate) fn singbox_exe() -> std::path::PathBuf {
    unidtk_api::paths::singbox_exe()
}

fn singbox_config_path() -> std::path::PathBuf {
    data_dir().join("singbox_config.json")
}

fn singbox_log_path() -> std::path::PathBuf {
    data_dir().join("singbox.log")
}

#[cfg(not(target_os = "android"))]
fn vpn_core_pid_path() -> std::path::PathBuf {
    data_dir().join("vpn_core.pid")
}

/// Written by `perform_stop()` before it fires the stop task, read by the
/// elevated helper: line 1 is the nonce, line 2 the RFC 3339 UTC instant the
/// stop was *requested*.
#[cfg(not(target_os = "android"))]
fn stop_cutoff_path() -> std::path::PathBuf {
    data_dir().join("vpn_stop.cutoff")
}

/// Written by the elevated helper once it has finished killing; contains
/// the nonce it was handed, so a waiter can tell this run's completion apart
/// from a previous one's.
fn stop_done_path() -> std::path::PathBuf {
    data_dir().join("vpn_stop.done")
}

/// Boot pre-start authorization manifest shared with `vpn-helper.exe boot-start`.
#[cfg(not(target_os = "android"))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct VpnBootManifest {
    enabled: bool,
    #[serde(default)]
    server_key: String,
    #[serde(default)]
    tun_literal: String,
}

fn vpn_boot_path() -> std::path::PathBuf {
    data_dir().join("vpn_boot.json")
}

#[cfg(not(target_os = "android"))]
fn read_vpn_boot_manifest_at(path: &std::path::Path) -> Option<VpnBootManifest> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(not(target_os = "android"))]
fn write_vpn_boot_manifest_at(path: &std::path::Path, manifest: &VpnBootManifest) -> Result<(), String> {
    if read_vpn_boot_manifest_at(path).as_ref() == Some(manifest) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_string_pretty(manifest).map_err(|e| format!("serialize vpn_boot: {e}"))?;
    std::fs::write(path, body).map_err(|e| format!("write vpn_boot: {e}"))
}

#[cfg(not(target_os = "android"))]
fn manifest_matches_server(manifest: &VpnBootManifest, server_key: &str) -> bool {
    manifest.enabled
        && !server_key.is_empty()
        && manifest.server_key == server_key
        && !manifest.tun_literal.is_empty()
}

#[cfg(not(target_os = "android"))]
fn sync_vpn_boot_manifest_at(
    path: &std::path::Path,
    enabled: bool,
    server_key: &str,
    tun_literal_override: Option<&str>,
) {
    let existing = read_vpn_boot_manifest_at(path).unwrap_or_default();
    let tun_literal = match tun_literal_override {
        Some(tun) => tun.to_string(),
        None if existing.server_key == server_key && !server_key.is_empty() => existing.tun_literal,
        None => String::new(),
    };
    let next = VpnBootManifest {
        enabled,
        server_key: server_key.to_string(),
        tun_literal,
    };
    if let Err(error) = write_vpn_boot_manifest_at(path, &next) {
        unidtk_api::log(format!("vpn: could not sync vpn_boot.json: {error}"));
    }
}

/// Android has no boot pre-start: the OS grants a tunnel through its own consent
/// dialog, and only while the app runs. Kept as a no-op so every state transition
/// keeps one spelling on both platforms.
#[cfg(target_os = "android")]
fn sync_vpn_boot_manifest_at(
    _path: &std::path::Path,
    _enabled: bool,
    _server_key: &str,
    _tun_literal_override: Option<&str>,
) {
}

fn remembered_server_key_from(settings: &VpnSettings) -> String {
    settings
        .last_tag
        .clone()
        .filter(|t| !t.is_empty())
        .or_else(|| (!settings.default_tag.is_empty()).then(|| settings.default_tag.clone()))
        .unwrap_or_default()
}

// ── Commands ────────────────────────────────────────────────────────────────
// The writes answer `null` or the settings, exactly as the Tauri commands of the
// same names did, so the interface sees the same shapes.
// The Rune picker supplies an optional revision through the same contract (r[ipc.one-contract]).

unidtk_api::module_commands! {
    impl VpnModule {
        read_only "vpn_status" "VPN runtime status" |this| Ok(status(&this.runtime));
        read_ui(long) "vpn_list_servers" "VPN servers" |this, subscription_revision: Option<u64>| list_servers(&this.runtime, subscription_revision);
        read_ui "vpn_groups" "Each subscription: its provider's words, its server count and this machine's device id for it" |this| Ok(groups_status(&this.runtime));
        write(long) "vpn_refresh_servers" "Fetch the subscription again" |this| refresh_servers(&this.runtime);
        write(long) "vpn_connect" "Connect to a server (or the selected one)" |this, key: Option<String>, subscription_revision: Option<u64>| {
            unidtk_api::log(format!("vpn: command connect key={key:?}"));
            connect(&this.runtime, key, subscription_revision)
        };
        write(long) "vpn_disconnect" "Drop the current connection" |this| {
            disconnect(&this.runtime);
            Ok(())
        };
        write "vpn_select_server" "Select the server to connect to" |this, key: String| select_server(&this.runtime, key);
        // Not a read, though it answers with measurements: it takes a global
        // in-progress guard and stores the results.
        write(long) "vpn_ping_all" "Measure latency of every server" |this, subscription_revision: Option<u64>| ping_all(&this.runtime, subscription_revision);
    }
}

fn load_settings() -> Result<VpnSettings, String> {
    store()?.read()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct VpnServer {
    pub tag: String,
    #[serde(default = "default_protocol_vless")]
    pub protocol: String,
    pub uuid: String,
    pub host: String,
    pub port: u16,
    pub network: String,
    #[serde(default = "default_security")]
    pub security: String,
    pub sni: String,
    pub fp: String,
    pub pbk: String,
    pub sid: String,
    pub flow: String,
    pub path: String,
    #[serde(rename = "serviceName")]
    pub service_name: String,
    /// Optional custom Host header / authority for `ws` or `xhttp` transports when it differs from SNI.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transport_host: String,
    /// Optional `xhttp` transport mode (`auto`, `packet-up`, `stream-up`, `stream-one`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub xhttp_mode: String,
    /// `<subscription id>/<tag>`: what connect, the check and the panel name it by.
    #[serde(default)]
    pub key: String,
    /// Its subscription's id.
    #[serde(default)]
    pub group: String,
    /// TLS certificate verification is enabled by default (`false`); only an
    /// explicit `allowInsecure=1` / `insecure=1` parameter in a subscription URI
    /// opts into skipping verification (#274).
    #[serde(default)]
    pub tls_insecure: bool,
    #[serde(default)]
    pub tls_alpn: Option<Vec<String>>,
    /// Enables native sing-box TLS ClientHello fragmentation (`tls.fragment = true`),
    /// translated from Xray `finalmask` / `freedom` fragment profiles.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tls_fragment: bool,
    /// Enables native sing-box TLS record fragmentation (`tls.record_fragment = true`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub tls_record_fragment: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A server as the list commands show it: no id, password or key. Served on the
/// authenticated UI door (`vpn_list_servers` is `read_ui`); full credentials
/// stay in the module and its private cache (`r[ipc.socket-read-only]`).
#[derive(Clone, Serialize)]
pub struct ServerView {
    pub key: String,
    pub tag: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub network: String,
    pub security: String,
}

impl From<&VpnServer> for ServerView {
    fn from(server: &VpnServer) -> Self {
        Self {
            key: server.key.clone(),
            tag: server.tag.clone(),
            protocol: server.protocol.clone(),
            host: server.host.clone(),
            port: server.port,
            network: server.network.clone(),
            security: server.security.clone(),
        }
    }
}

fn default_protocol_vless() -> String {
    "vless".into()
}

fn default_security() -> String {
    "reality".into()
}

#[derive(Clone, Serialize)]
pub struct VpnStatus {
    pub connected: bool,
    pub connecting: bool,
    /// The selected server's key (`<subscription id>/<tag>`).
    pub selected_tag: Option<String>,
    /// Its name, for the panel to show.
    pub selected_name: Option<String>,
    #[serde(rename = "proxyLatencyMs")]
    pub proxy_latency_ms: Option<u32>,
    #[serde(rename = "proxyError")]
    pub proxy_error: Option<String>,
    /// True when post-connect public IP could not be confirmed different from
    /// pre-connect (same IP, or either lookup failed). Informational only —
    /// does NOT force `connected = false` (shared-egress multi-hop can legitimately
    /// reuse an exit IP).
    #[serde(rename = "ipUnverified")]
    pub ip_unverified: bool,
    pub error: Option<String>,
    pub auto_connect: bool,
    /// The current subscription, when the settings snapshot is available.
    pub subscription_revision: Option<u64>,
    /// A refresh can add profiles while the subscription URL (revision) is unchanged.
    pub servers_generation: u64,
    /// Subscription entries that cannot be represented safely by either engine.
    #[serde(rename = "skippedServers")]
    pub skipped_servers: usize,
}

#[derive(Default, Clone)]
pub struct VpnRuntime {
    // Arc so a detached background thread (post-connect IP verification) can
    // hold its own handle and write back after connect() has already
    // returned, without needing runtime's borrow to outlive the call.
    inner: Arc<Mutex<RuntimeInner>>,
}

#[derive(Default)]
struct RuntimeInner {
    servers: Vec<VpnServer>,
    servers_revision: u64,
    servers_generation: u64,
    selected_tag: Option<String>,
    proxy_latency_ms: Option<u32>,
    proxy_error: Option<String>,
    /// See `VpnStatus::ip_unverified`. Sticky from last successful connect.
    ip_unverified: bool,
    connected: bool,
    /// The revision used to start the live tunnel. Meaningful while connected.
    connected_revision: u64,
    connecting: bool,
    last_error: Option<String>,
    /// Entries of the last subscription this module could not use.
    skipped_servers: usize,
    /// Each subscription's notes and failure from the last fetch for this revision.
    groups: Vec<Group>,
    /// The provider answered for this revision, servers or not: a list of placeholders
    /// only is an answer, and fetching it again on every call would only repeat it.
    fetched: bool,
    /// Revision for which a detached background stale-while-revalidate refresh was
    /// already spawned, preventing redundant concurrent refreshes.
    bg_refresh_revision: Option<u64>,
}

impl RuntimeInner {
    fn use_subscription(&mut self, revision: u64) {
        if self.servers_revision != revision {
            self.servers_revision = revision;
            self.servers.clear();
            self.skipped_servers = 0;
            self.groups.clear();
            self.fetched = false;
            self.bg_refresh_revision = None;
        }
    }

    /// Why there is no server to use: a provider's refusal, else a note, else a failure.
    fn no_servers(&self) -> String {
        let groups = &self.groups;
        groups
            .iter()
            .find_map(|g| g.refusal.clone())
            .or_else(|| groups.iter().find_map(|g| g.comments.first().map(|note| format!("В подписке нет серверов: {note}"))))
            .or_else(|| groups.iter().find_map(|g| g.error.clone()))
            .unwrap_or_else(|| "no servers available".to_string())
    }

    fn reserve_connect(
        &mut self,
        settings_store: &SettingsStore,
        snapshot: &Snapshot,
        tag: Option<&str>,
    ) -> Result<Option<(VpnServer, u64)>, String> {
        // A URL write can commit while the runtime waits on a subscription fetch.
        // Order reservation against that write, then release both locks for bring-up.
        settings_store.with_current_subscription(snapshot.revision, || {
            if self.servers.is_empty() {
                return Err(self.no_servers());
            }
            let settings = &snapshot.settings;
            let remembered = self
                .selected_tag
                .as_deref()
                .or(settings.last_tag.as_deref())
                .filter(|tag| !tag.is_empty())
                .or(Some(settings.default_tag.as_str()));
            let (server, fell_back) = pick_server(&self.servers, tag, remembered)?;
            if fell_back {
                unidtk_api::log(format!(
                    "vpn: remembered server {remembered:?} not in subscription; connecting to '{}' instead",
                    server.tag
                ));
            }
            // Two subscriptions can use the same tag for different servers.
            if self.connected
                && self.connected_revision == snapshot.revision
                && self.selected_tag.as_deref() == Some(server.key.as_str())
            {
                unidtk_api::log(format!("vpn: connect to '{}' ignored: already connected to it", server.tag));
                return Ok(None);
            }
            let epoch = CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
            self.connecting = true;
            CONNECTING.store(true, std::sync::atomic::Ordering::SeqCst);
            self.last_error = None;
            self.proxy_latency_ms = None;
            self.proxy_error = None;
            self.ip_unverified = false;
            Ok(Some((server, epoch)))
        })
    }
}

// ─── Subscription parsing ───

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(byte) =
                    u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
                {
                    out.push(byte);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next()?;
            let value = parts.next().unwrap_or("");
            Some((key.to_string(), url_decode(value)))
        })
        .collect()
}

fn parse_tls_insecure(params: &std::collections::HashMap<String, String>) -> bool {
    params.iter().any(|(k, v)| {
        (k.eq_ignore_ascii_case("allowInsecure") || k.eq_ignore_ascii_case("insecure"))
            && matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
    })
}

fn parse_vless_line(line: &str) -> Option<VpnServer> {
    let rest = line.strip_prefix("vless://")?;
    let (main_part, fragment) = match rest.split_once('#') {
        Some((m, f)) => (m, url_decode(f)),
        None => (rest, String::new()),
    };
    let (auth_and_host, query) = main_part.split_once('?').unwrap_or((main_part, ""));
    let (uuid, host_port) = auth_and_host.split_once('@')?;
    let (host, port_str) = host_port.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    let params = parse_query(query);

    let tag = if fragment.is_empty() {
        format!("{host}:{port}")
    } else {
        fragment
    };

    let pbk = params.get("pbk").cloned().unwrap_or_default();
    let sni = params.get("sni").cloned().unwrap_or_default();
    let sec_param = params.get("security").cloned().unwrap_or_default();
    let security = if sec_param == "reality" || !pbk.is_empty() {
        "reality".to_string()
    } else if sec_param == "tls" || !sni.is_empty() {
        "tls".to_string()
    } else {
        "none".to_string()
    };

    Some(VpnServer {
        tag,
        protocol: "vless".into(),
        uuid: uuid.to_string(),
        host: host.to_string(),
        port,
        network: params.get("type").cloned().unwrap_or_else(|| "tcp".into()),
        security,
        sni,
        fp: params.get("fp").cloned().unwrap_or_else(|| "chrome".into()),
        pbk,
        sid: params.get("sid").cloned().unwrap_or_default(),
        flow: params.get("flow").cloned().unwrap_or_default(),
        path: params.get("path").cloned().unwrap_or_else(|| "/".into()),
        service_name: params.get("serviceName").cloned().unwrap_or_default(),
        transport_host: params.get("host").cloned().unwrap_or_default(),
        xhttp_mode: params.get("mode").cloned().unwrap_or_default(),
        key: String::new(),
        group: String::new(),
        tls_insecure: parse_tls_insecure(&params),
        tls_alpn: None,
        tls_fragment: false,
        tls_record_fragment: false,
    })
}

fn parse_trojan_line(line: &str) -> Option<VpnServer> {
    let rest = line.strip_prefix("trojan://")?;
    let (main_part, fragment) = match rest.split_once('#') {
        Some((m, f)) => (m, url_decode(f)),
        None => (rest, String::new()),
    };
    let (auth_and_host, query) = main_part.split_once('?').unwrap_or((main_part, ""));
    let (password, host_port) = auth_and_host.split_once('@')?;
    let (host, port_str) = host_port.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    let params = parse_query(query);

    let tag = if fragment.is_empty() {
        format!("{host}:{port}")
    } else {
        fragment
    };

    let sni = params.get("sni").cloned().unwrap_or_else(|| host.to_string());
    let sec_param = params.get("security").cloned().unwrap_or_else(|| "tls".into());

    Some(VpnServer {
        tag,
        protocol: "trojan".into(),
        uuid: password.to_string(),
        host: host.to_string(),
        port,
        network: params.get("type").cloned().unwrap_or_else(|| "tcp".into()),
        security: sec_param,
        sni,
        fp: params.get("fp").cloned().unwrap_or_else(|| "chrome".into()),
        pbk: String::new(),
        sid: String::new(),
        flow: String::new(),
        path: params.get("path").cloned().unwrap_or_else(|| "/".into()),
        service_name: params.get("serviceName").cloned().unwrap_or_default(),
        transport_host: params.get("host").cloned().unwrap_or_default(),
        xhttp_mode: params.get("mode").cloned().unwrap_or_default(),
        key: String::new(),
        group: String::new(),
        tls_insecure: parse_tls_insecure(&params),
        tls_alpn: None,
        tls_fragment: false,
        tls_record_fragment: false,
    })
}

/// A subscription body is base64 of a link list, or the plain list itself.
fn decode_subscription(raw: &str) -> Result<String, String> {
    let body = raw.trim().trim_start_matches('\u{feff}').trim_start();
    if body.starts_with(['[', '{']) || body.lines().any(|l| l.trim_start().starts_with("vless://") || l.trim_start().starts_with("trojan://")) {
        return Ok(body.to_string());
    }
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(body))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(body))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body))
        .map_err(|e| format!("subscription decode failed: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The servers of a decoded subscription that this module can use, and how many
/// entries it had to leave out (other schemes such as ss:// or vmess://, and
/// links of a supported scheme that do not parse). Blank lines and comments do not count.
fn parse_subscription(decoded: &str) -> (Vec<VpnServer>, usize) {
    let mut servers = Vec::new();
    let mut skipped = 0;
    for line in decoded
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let parsed = if line.starts_with("vless://") {
            parse_vless_line(line)
        } else if line.starts_with("trojan://") {
            parse_trojan_line(line)
        } else {
            None
        };
        match parsed {
            Some(server) => servers.push(server),
            None => skipped += 1,
        }
    }
    (servers, skipped)
}

/// Which server a connect request means. A request that names a tag the
/// subscription does not have is an error: connecting somewhere else without a word
/// would hand the user a different exit. A remembered tag that is gone falls back to
/// the first server, and the flag says so, so the caller can report it.
fn pick_server(
    servers: &[VpnServer],
    requested: Option<&str>,
    remembered: Option<&str>,
) -> Result<(VpnServer, bool), String> {
    if let Some(tag) = requested.filter(|t| !t.is_empty()) {
        return servers
            .iter()
            .find(|s| s.key == tag)
            .cloned()
            .map(|s| (s, false))
            .ok_or_else(|| format!("server '{tag}' is not in the subscription"));
    }
    if let Some(tag) = remembered.filter(|t| !t.is_empty()) {
        if let Some(server) = servers.iter().find(|s| s.key == tag) {
            return Ok((server.clone(), false));
        }
    }
    servers
        .first()
        .cloned()
        .map(|s| (s, true))
        .ok_or_else(|| "no servers available".to_string())
}

// ─── Config builders ───

/// sing-box outbound for one subscription server (vless/trojan + TLS + transport).
///
/// Transport mapping from the subscription's Xray-style fields:
/// - `tcp` → no transport (plain TCP), `ws` → ws, `grpc` → grpc;
/// - `xhttp`/`splithttp` → the extended fork's `xhttp` transport. Upstream
///   sing-box has no such transport, and the fork requires an explicit padding
///   range (padding cannot be disabled).
/// The name a server presents in TLS and in the `Host` header: the sni when the
/// link names one, else the host itself. Once the dial address is an IP literal,
/// this is the only domain left in the outbound.
fn tls_name(server: &VpnServer) -> &str {
    if server.sni.is_empty() {
        &server.host
    } else {
        &server.sni
    }
}

// ─── Addresses: the dial literal and a free TUN subnet ───
//
// #538: the generated config asked sing-box to resolve the proxy's own hostname
// through a DNS server whose `detour` is that very proxy. sing-box detects the
// cycle and every dial fails with "DNS resolution loop detected", so the TUN and
// the SOCKS port came up while no traffic ever left the machine. The dial
// address is therefore resolved here, at config-build time, and written as a
// literal; the domain stays in `server_name` (and in the ws `Host` header), so
// TLS/Reality and SNI still see the name the link asked for.
//
// The TUN address used to be the literal `172.19.0.1/30`, which Happ's
// `happ-xray` adapter holds while it runs: an elevated sing-box then died at
// `set ipv4 address: The object already exists`. A free /30 is picked per
// connect instead, and any /30 that overlaps an adapter's or a route's range is
// skipped.

/// How long a system DNS lookup may take before the connect reports an honest
/// failure instead of hanging.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(4);

/// How many /30 candidates are tried in each range before the next range is
/// scanned; a full range is millions of subnets, and a scan must stay cheap.
#[cfg(not(target_os = "android"))]
const TUN_CANDIDATES_PER_RANGE: u32 = 2048;

/// A /30 range the TUN must not claim, as a network address and a prefix length.
#[cfg(not(target_os = "android"))]
type V4Range = (u32, u8);

#[cfg(not(target_os = "android"))]
fn parse_v4(text: &str) -> Option<u32> {
    let mut parts = text.split('.');
    let mut value = 0u32;
    for _ in 0..4 {
        let part: u32 = parts.next()?.parse().ok()?;
        if part > 255 {
            return None;
        }
        value = (value << 8) | part;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(value)
}

#[cfg(not(target_os = "android"))]
fn show_v4(value: u32) -> String {
    format!(
        "{}.{}.{}.{}",
        (value >> 24) & 0xff,
        (value >> 16) & 0xff,
        (value >> 8) & 0xff,
        value & 0xff
    )
}

/// A subnet's first and last address, both inclusive.
#[cfg(not(target_os = "android"))]
fn range_bounds((net, prefix): V4Range) -> (u32, u32) {
    let prefix = prefix.min(32);
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let start = net & mask;
    (start, start | !mask)
}

/// Whether two ranges share an address.
#[cfg(not(target_os = "android"))]
fn ranges_overlap(a: V4Range, b: V4Range) -> bool {
    let (a_start, a_end) = range_bounds(a);
    let (b_start, b_end) = range_bounds(b);
    a_start <= b_end && b_start <= a_end
}

/// The IPv4 `/30` subnets this machine already reaches: every adapter's own
/// subnet (on-link) and every route's destination. A TUN address inside one of
/// them would either fail to be set or shadow a LAN under `strict_route`.
#[cfg(windows)]
#[cfg(not(target_os = "android"))]
fn occupied_v4_ranges() -> Vec<V4Range> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GAA_FLAG_INCLUDE_PREFIX,
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_TABLE2,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let mut ranges: Vec<V4Range> = Vec::new();

    // Adapters: their unicast addresses with the on-link prefix length.
    let flags = GAA_FLAG_INCLUDE_PREFIX
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    // `u64` backing so the header is 8-byte aligned; `size` is the byte count.
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..4 {
        buffer.resize((size as usize).div_ceil(8).max(1), 0);
        let adapter = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let result = unsafe {
            GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(adapter), &mut size)
        };
        // GetAdaptersAddresses reports its errors as plain Win32 codes (`u32`).
        if result == ERROR_BUFFER_OVERFLOW.0 {
            continue;
        }
        if result != NO_ERROR.0 {
            unidtk_api::log(format!("vpn: GetAdaptersAddresses failed: {result}"));
            break;
        }
        let mut current = adapter;
        while !current.is_null() {
            let entry = unsafe { &*current };
            let mut unicast = entry.FirstUnicastAddress;
            while !unicast.is_null() {
                let address = unsafe { &(*unicast).Address };
                if address.iSockaddrLength >= std::mem::size_of::<SOCKADDR_IN>() as i32
                    && !address.lpSockaddr.is_null()
                {
                    let sockaddr = unsafe { &*(address.lpSockaddr as *const SOCKADDR_IN) };
                    if sockaddr.sin_family == AF_INET {
                        let ip = u32::from_be(unsafe { sockaddr.sin_addr.S_un.S_addr });
                        let prefix = unsafe { (*unicast).OnLinkPrefixLength }.min(32);
                        ranges.push((ip, prefix));
                    }
                }
                unicast = unsafe { (*unicast).Next };
            }
            current = entry.Next;
        }
        break;
    }

    // Routes: destination prefixes, so a /30 inside a routed (not on-link) subnet
    // cannot take the TUN over a corporate or VPN range.
    unsafe {
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        if GetIpForwardTable2(AF_INET, &mut table) == NO_ERROR && !table.is_null() {
            let count = (*table).NumEntries as usize;
            let rows = (*table).Table.as_ptr();
            for index in 0..count {
                let row = &*rows.add(index);
                let destination = row.DestinationPrefix.Prefix;
                if destination.si_family == AF_INET {
                    let ip = u32::from_be(destination.Ipv4.sin_addr.S_un.S_addr);
                    // The default route covers everything and says nothing about a
                    // LAN; an aggregate shorter than /8 is a carrier or tunnel
                    // advertisement, not an on-link subnet. Only a real subnet can
                    // collide with the TUN, and only a real subnet is worth the scan.
                    let prefix = row.DestinationPrefix.PrefixLength;
                    if (8..=30).contains(&prefix) {
                        ranges.push((ip, prefix));
                    }
                }
            }
            FreeMibTable(table.cast());
        }
    }

    // Ranges no TUN may ever use, whatever the adapters say.
    ranges.push((parse_v4("0.0.0.0").unwrap_or(0), 8));
    ranges.push((parse_v4("127.0.0.0").unwrap_or(0), 8));
    ranges.push((parse_v4("169.254.0.0").unwrap_or(0), 16));
    ranges.push((parse_v4("224.0.0.0").unwrap_or(0), 4));
    ranges.push((parse_v4("240.0.0.0").unwrap_or(0), 4));
    ranges.push((parse_v4("100.64.0.0").unwrap_or(0), 10));
    ranges
}

#[cfg(not(windows))]
#[cfg(not(target_os = "android"))]
fn occupied_v4_ranges() -> Vec<V4Range> {
    vec![(parse_v4("0.0.0.0").unwrap_or(0), 8), (parse_v4("127.0.0.0").unwrap_or(0), 8)]
}

/// The `/30` the TUN takes: the address written into sing-box, and the literal
/// the readiness check expects on the adapter. `172.19.0.0/30` stays first, so a
/// machine without a conflicting client keeps the address it always had.
#[cfg(not(target_os = "android"))]
fn pick_tun_address(occupied: &[V4Range]) -> (String, String) {
    let scans: [V4Range; 5] = [
        // The address every earlier connect used, tried first so an ordinary
        // machine keeps it.
        (parse_v4("172.19.0.0").unwrap_or(0), 30),
        // Its own /16 next: one subnet over from the old address keeps logs and
        // packet captures comparable to the ones support already has.
        (parse_v4("172.19.0.0").unwrap_or(0), 16),
        (parse_v4("172.16.0.0").unwrap_or(0), 12),
        (parse_v4("10.0.0.0").unwrap_or(0), 8),
        (parse_v4("192.168.0.0").unwrap_or(0), 16),
    ];
    for scan in scans {
        let (start, end) = range_bounds(scan);
        let mut base = start;
        let mut tried = 0u32;
        while base <= end && tried < TUN_CANDIDATES_PER_RANGE {
            let candidate = (base, 30);
            if !occupied.iter().any(|held| ranges_overlap(candidate, *held)) {
                return (format!("{}/30", show_v4(base + 1)), show_v4(base + 1));
            }
            base = base.saturating_add(4);
            tried += 1;
        }
    }
    // Every scan was exhausted (a machine with a subnet over most of the private
    // space). The old fixed address is still the best guess; the connect reports
    // its own failure if it is taken.
    unidtk_api::log("vpn: no free TUN /30 found; falling back to 172.19.0.1/30");
    let fallback = parse_v4("172.19.0.1").unwrap_or(0);
    (format!("{}/30", show_v4(fallback)), show_v4(fallback))
}

enum DialLookup {
    Immediate(Result<String, String>),
    Pending(std::thread::JoinHandle<Result<String, String>>),
}

fn resolve_ipv4_literal(host: &str) -> Option<String> {
    host.trim()
        .parse::<std::net::Ipv4Addr>()
        .ok()
        .map(|ip| ip.to_string())
}

fn begin_dial_resolution(host: &str) -> DialLookup {
    if let Some(ip) = resolve_ipv4_literal(host) {
        return DialLookup::Immediate(Ok(ip));
    }
    let target = host.trim().to_string();
    DialLookup::Pending(std::thread::spawn(move || resolve_ipv4(&target)))
}

fn finish_dial_resolution(lookup: DialLookup) -> Result<String, String> {
    match lookup {
        DialLookup::Immediate(result) => result,
        DialLookup::Pending(handle) => handle
            .join()
            .unwrap_or_else(|_| Err("the resolver thread panicked".into())),
    }
}

/// The IPv4 literal sing-box dials: the server's host when it already is one, else
/// the system resolver's first IPv4 answer, bounded by [`RESOLVE_TIMEOUT`].
/// `getaddrinfo` cannot be cancelled, so the lookup runs on a thread that is
/// abandoned when the deadline passes; the result is read through a channel.
fn resolve_ipv4(host: &str) -> Result<String, String> {
    let host = host.trim();
    if let Some(ip) = resolve_ipv4_literal(host) {
        return Ok(ip);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let target = host.to_string();
    std::thread::spawn(move || {
        use std::net::ToSocketAddrs;
        // A name that does not resolve and a name with only IPv6 answers are different
        // faults; reading both as "no IPv4" called a deleted server IPv6-only.
        let answer = (target.as_str(), 0).to_socket_addrs().map(|mut addresses| {
            addresses.find_map(|address| match address.ip() {
                std::net::IpAddr::V4(v4) => Some(v4.to_string()),
                std::net::IpAddr::V6(_) => None,
            })
        });
        let _ = tx.send(answer);
    });
    match rx.recv_timeout(RESOLVE_TIMEOUT) {
        Ok(Ok(Some(address))) => Ok(address),
        Ok(Ok(None)) => Err(format!(
            "the VPN server '{host}' has no IPv4 address; a tunnel over IPv6 only is not supported"
        )),
        Ok(Err(error)) => Err(format!("the VPN server '{host}' does not resolve: {error}")),
        Err(_) => Err(format!(
            "could not resolve the VPN server '{host}' within {} s; check the network or the subscription",
            RESOLVE_TIMEOUT.as_secs()
        )),
    }
}

/// Every server's dial literal for one ping run: one lookup per distinct host, so
/// `vpn_ping_all` does not pay the timeout once per server. A host that cannot be
/// dialled (no name, or IPv6 only) keeps its reason, which its row reports.
fn resolve_dials(servers: &[VpnServer]) -> std::collections::HashMap<String, Result<String, String>> {
    use std::collections::HashMap;
    let mut dials = HashMap::new();
    for server in servers {
        if dials.contains_key(&server.host) {
            continue;
        }
        let dial = resolve_ipv4(&server.host);
        if let Err(error) = &dial {
            unidtk_api::log(format!("vpn: ping cannot dial '{}': {error}", server.host));
        }
        dials.insert(server.host.clone(), dial);
    }
    dials
}

fn build_singbox_outbound(server: &VpnServer, tag: &str, dial: &str) -> serde_json::Value {
    let mut outbound = if server.protocol == "trojan" {
        json!({
            "type": "trojan",
            "tag": tag,
            "server": dial,
            "server_port": server.port,
            "password": server.uuid,
        })
    } else {
        let mut obj = json!({
            "type": "vless",
            "tag": tag,
            "server": dial,
            "server_port": server.port,
            "uuid": server.uuid,
        });
        if !server.flow.is_empty() {
            obj["flow"] = json!(server.flow);
        }
        obj
    };

    let fingerprint = if server.fp.is_empty() {
        "chrome"
    } else {
        server.fp.as_str()
    };
    let name = tls_name(server);
    if server.security == "reality" {
        outbound["tls"] = json!({
            "enabled": true,
            "server_name": name,
            "utls": { "enabled": true, "fingerprint": fingerprint },
            "reality": {
                "enabled": true,
                "public_key": server.pbk,
                "short_id": server.sid,
                // Xray 26 servers require the post-quantum X25519MLKEM768 key share in REALITY.
                "support_x25519mlkem768": true
            }
        });
    } else if server.security == "tls" {
        outbound["tls"] = json!({
            "enabled": true,
            "server_name": name,
            "insecure": server.tls_insecure,
        });
        if server.tls_alpn.is_none() || !server.fp.is_empty() {
            outbound["tls"]["utls"] = json!({ "enabled": true, "fingerprint": fingerprint });
        }
        match &server.tls_alpn {
            Some(alpn) if !alpn.is_empty() => outbound["tls"]["alpn"] = json!(alpn),
            Some(_) => {},
            None => outbound["tls"]["alpn"] = json!(["h2", "http/1.1"]),
        }
    }

    if outbound.get("tls").is_some() {
        if server.tls_fragment {
            outbound["tls"]["fragment"] = json!(true);
            outbound["tls"]["fragment_fallback_delay"] = json!("500ms");
        }
        if server.tls_record_fragment {
            outbound["tls"]["record_fragment"] = json!(true);
        }
    }

    match server.network.as_str() {
        "ws" => {
            let ws_host = if server.transport_host.is_empty() {
                name
            } else {
                server.transport_host.as_str()
            };
            outbound["transport"] = json!({
                "type": "ws",
                "path": server.path,
                "headers": { "Host": ws_host }
            });
        }
        "grpc" => {
            outbound["transport"] = json!({
                "type": "grpc",
                "service_name": server.service_name
            });
        }
        "xhttp" | "splithttp" => {
            let mut transport = json!({
                "type": "xhttp",
                "path": server.path,
                "x_padding_bytes": "100-1000"
            });
            if !server.transport_host.is_empty() {
                transport["host"] = json!(server.transport_host);
            }
            if !server.xhttp_mode.is_empty() {
                transport["mode"] = json!(server.xhttp_mode);
            }
            outbound["transport"] = transport;
        }
        _ => {}
    }

    outbound
}

/// Full client config for the selected `server`: TUN in, local SOCKS in
/// (readiness probe + watchdog), and proxy out.
///
/// `dial` is the IPv4 literal sing-box connects to (see [`resolve_ipv4`]: the
/// proxy's own hostname must never be resolved through the proxy, `#538`), and
/// `tun` the TUN address chosen for this connect ([`pick_tun_address`]).
fn build_singbox_config(
    server: &VpnServer,
    dial: &str,
    tun: &str,
) -> serde_json::Value {
    let singbox_log = singbox_log_path().to_string_lossy().into_owned();

    let outbounds = vec![
        build_singbox_outbound(server, "proxy", dial),
        json!({ "type": "direct", "tag": "direct" }),
    ];

    let ru_domains = ru_routing::singbox_domain_suffixes();
    let rules = vec![
        // Self-bypass needs no `process_name` rule on Windows: `auto_detect_interface`
        // binds every outbound socket to the physical NIC (`IP_UNICAST_IF`), `sing-tun`
        // disables `WeakHostSend`, `strict_route` installs a WFP `ALE_APP_ID` permit
        // for the core process, and `dial` is already a resolved IPv4 literal. Omitting
        // `process_name` avoids instantiating `windowsSearcher` + its 64 KiB per-lookup
        // `MAX_LONG_PATH` heap churn and process cache.
        json!({ "action": "sniff" }),
        json!({ "action": "hijack-dns", "protocol": "dns" }),
        // Drop local multicast/broadcast noise before it ever hits the proxy or ISP.
        json!({ "action": "reject", "ip_cidr": ["224.0.0.0/4", "255.255.255.255/32"] }),
        // Reject UDP/443 (QUIC/HTTP3) cleanly so Chromium falls back to TCP/HTTPS
        // immediately instead of stalling on VLESS-Vision/TCP-proxy UDP/443 rejections.
        json!({ "action": "reject", "network": "udp", "port": 443 }),
        // Keep LAN/private ranges and Russian domains + Russian IPv4 allocations
        // (RIPE NCC `RU` slice) on the normal network interface; many Russian sites
        // pull `.com`/`.net` assets from Russian clouds whose IPs foreign VPN exits drop.
        json!({ "outbound": "direct", "ip_is_private": true }),
        json!({ "outbound": "direct", "domain_suffix": ru_domains.clone() }),
        json!({ "outbound": "direct", "ip_cidr": ru_routing::ipv4_cidrs() }),
    ];

    json!({
        // sing-box runs hidden, so route its log to a file for post-mortem
        // diagnosis of TUN/route failures. "warn" avoids per-connection disk
        // writes and string allocations during normal browsing while still
        // recording startup, routing, and handshake errors.
        "log": { "level": "warn", "output": singbox_log, "timestamp": true },
        "dns": {
            // Split TCP DNS: foreign names resolve over TCP through `proxy` so
            // restricted networks cannot hijack UDP/53 and UDP-over-VLESS flakiness
            // is avoided; Russian domains resolve directly via domestic TCP DNS for
            // low latency and Russian GeoDNS answers.
            //
            // `type`/`server` is the post-1.12 DNS server form; the legacy
            // `address: "tcp://…"` shape was removed in sing-box 1.14.
            //
            // Only the user's traffic resolves here. The proxy's own address is
            // already the literal `dial`, so no DNS bootstrap loop can form.
            "servers": [
                {
                    "type": "tcp",
                    "tag": "dns-proxy",
                    "server": ru_routing::PROXY_DNS_PRIMARY,
                    "detour": "proxy"
                },
                {
                    "type": "tcp",
                    "tag": "dns-direct",
                    "server": ru_routing::RU_DNS_PRIMARY,
                    "detour": "direct"
                }
            ],
            "rules": [
                {
                    "domain_suffix": ru_domains,
                    "server": "dns-direct"
                }
            ],
            "final": "dns-proxy",
            "strategy": "ipv4_only"
        },
        "inbounds": [
            tun_inbound(tun),
            {
                // Local SOCKS inbound: the watchdog, the readiness probe and
                // `probe_vpn_transport()` poll it as the "tunnel is up" signal.
                "type": "socks",
                "tag": "socks-in",
                "listen": "127.0.0.1",
                "listen_port": SOCKS_PORT
            }
        ],
        "outbounds": outbounds,
        "route": {
            "auto_detect_interface": true,
            "final": "proxy",
            "rules": rules
        }
    })
}

/// The TUN inbound of the engine's config.
///
/// On the desktop the engine itself owns the device, so the inbound names it, picks its
/// address and installs the routes. On Android `VpnService.Builder` already created the
/// device and owns everything about it (`android_tun::tun_inbound`), and the core is
/// handed the pre-opened descriptor instead of an interface name.
#[cfg(not(target_os = "android"))]
fn tun_inbound(tun: &str) -> serde_json::Value {
    json!({
        "type": "tun",
        "tag": "tun-in",
        "interface_name": TUN_NAME,
        "address": [tun],
        // Keep the TUN MTU conservative: Reality-over-TCP plus TUN
        // overhead can otherwise make page loads stall while large TLS
        // packets are retried.
        "mtu": 1280,
        "auto_route": true,
        "strict_route": true,
        "stack": "system",
        // Cap UDP NAT table for a single desktop (upstream default is 16,384).
        "udp_nat_max": 256
    })
}

/// Android: the device already exists and carries the address `UniDtkVpnService.kt` gave
/// it, so the `/30` the desktop scan picks has nothing to do here.
#[cfg(target_os = "android")]
fn tun_inbound(_tun: &str) -> serde_json::Value {
    android_tun::tun_inbound()
}


// ─── Process management (via elevated helper scheduled tasks) ───

// Bumped by `disconnect`/`shutdown` so an in-flight `bring_up` (which runs
// without holding the runtime mutex) cannot commit `connected=true` after the
// user cancelled, and so a late success cleans up processes it may have
// restarted after the cancel's `perform_stop`. Same class of bug as holding a
// lock across a long wait: concurrent connect/disconnect otherwise race on
// process lifetime vs. cached UI state.
static CONNECT_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Distinguishes one fired stop from the next, so `wait_until_stopped` can't
// mistake an earlier run's done-marker for the one it is waiting on. Paired
// with the pid, which keeps it unique across app restarts too.
#[cfg(not(target_os = "android"))]
static STOP_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Set by a manual disconnect() so an in-flight auto_connect_on_startup retry
// loop stops instead of reconnecting behind the user's back. Deliberately
// process-local, not persisted: the AUTO toggle (VpnSettings::auto_connect)
// is the user's independent "reconnect on next launch" preference and must
// NOT be mutated by ordinary connect/disconnect — see connect()/disconnect().
static MANUAL_DISCONNECT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// Last known connected flag, mirrored from RuntimeInner.connected at every
// transition (connect/disconnect/shutdown and the status() watchdog). Lets
// sibling modules react to VPN state without access to the Tauri-managed
// VpnRuntime — telegram.rs's managed "vless" proxy uses it to hand Telegram
// traffic over to the VPN TUN (TDLib "no proxy") while the VPN is up.
static CONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CONNECTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// One process-lifecycle operation at a time: a connect's bring-up, a disconnect's
// stop, the watchdog's cleanup, a server check and a shutdown. They share the stop
// task's done-marker, and the helper's stop kills every bundled sing-box, so two
// overlapping ones failed each other: a stop during a server check killed the check's
// core, and a disconnect between a connect's epoch check and its start left a tunnel
// up under an "Off" switch. The UI door runs these commands off its thread
// (r[ipc.long-commands-off-thread]), so waiting here holds no other command.
static LIFECYCLE: Mutex<()> = Mutex::new(());

fn lifecycle() -> std::sync::MutexGuard<'static, ()> {
    LIFECYCLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// One subscription fetch at a time. The fetch runs without the runtime lock, so
// `vpn_status` never waits on the network; this keeps two callers that both found an
// empty list from fetching twice.
static FETCH: Mutex<()> = Mutex::new(());

/// True while the wallpaper VPN tunnel is considered up.
pub fn is_connected() -> bool {
    CONNECTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// True while the VPN is actively bringing up or adopting a tunnel.
pub fn is_connecting() -> bool {
    CONNECTING.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(windows)]
fn with_registered_task<T>(
    task_name: &str,
    action: impl FnOnce(&windows::Win32::System::TaskScheduler::IRegisteredTask) -> Result<T, String>,
) -> Result<T, String> {
    use windows::core::{BSTR, VARIANT};
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let should_uninit = if hr == S_OK || hr == S_FALSE {
        true
    } else if hr == RPC_E_CHANGED_MODE {
        false
    } else {
        return Err(format!("CoInitializeEx failed: {hr:?}"));
    };
    // Keep the guard above COM objects so interfaces release before CoUninitialize runs.
    let _com = ComGuard(should_uninit);

    let service: ITaskService =
        unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("CoCreateInstance(TaskScheduler) failed: {e}"))?;
    let empty = VARIANT::default();
    unsafe { service.Connect(&empty, &empty, &empty, &empty) }
        .map_err(|e| format!("ITaskService::Connect failed: {e}"))?;
    let root = BSTR::from("\\");
    let folder = unsafe { service.GetFolder(&root) }
        .map_err(|e| format!("ITaskService::GetFolder(\"\\\\\") failed: {e}"))?;
    let name = BSTR::from(task_name);
    let task = unsafe { folder.GetTask(&name) }
        .map_err(|e| format!("ITaskFolder::GetTask({task_name}) failed: {e}"))?;
    action(&task)
}

#[cfg(windows)]
fn task_start(task_name: &str) -> Result<(), String> {
    use windows::core::VARIANT;
    unidtk_api::log(format!("vpn: task_start {task_name} (COM)"));
    with_registered_task(task_name, |task| {
        let empty = VARIANT::default();
        match unsafe { task.Run(&empty) } {
            Ok(_running) => Ok(()),
            // Positive HRESULT with a null IRunningTask* (e.g. queued task) still maps to an ok code.
            Err(err) if err.code().is_ok() => Ok(()),
            Err(err) => Err(format!("failed to start {task_name}: {err}")),
        }
    })
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn task_start(_task_name: &str) -> Result<(), String> {
    Err("scheduled tasks are only supported on Windows".into())
}

#[cfg(windows)]
fn task_stop(task_name: &str) {
    if let Err(error) = with_registered_task(task_name, |task| {
        unsafe { task.Stop(0) }.map_err(|e| format!("failed to stop {task_name}: {e}"))
    }) {
        unidtk_api::log(format!("vpn: task_stop {task_name} (COM): {error}"));
    }
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn task_stop(_task_name: &str) {}

#[derive(Debug, Clone, Default)]
#[cfg_attr(target_os = "android", allow(dead_code))]
struct AdapterSnapshot {
    friendly_name: String,
    description: String,
    oper_up: bool,
    ipv4_addrs: Vec<std::net::Ipv4Addr>,
    if_index: u32,
    if_type: u32,
    is_loopback: bool,
}

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone, Copy, Default)]
struct DefaultRouteCandidate {
    if_index: u32,
    prefix_len: u8,
    loopback: bool,
    metric: u32,
}

#[cfg(windows)]
fn query_adapters() -> Result<Vec<AdapterSnapshot>, String> {
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buffer: Vec<u64> = Vec::new();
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
            return Err(format!("GetAdaptersAddresses failed: {result}"));
        }
        let mut out = Vec::new();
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
            let mut ipv4_addrs = Vec::new();
            let mut unicast = entry.FirstUnicastAddress;
            while !unicast.is_null() {
                let address = unsafe { &(*unicast).Address };
                if address.iSockaddrLength >= std::mem::size_of::<SOCKADDR_IN>() as i32
                    && !address.lpSockaddr.is_null()
                {
                    let sockaddr = unsafe { &*(address.lpSockaddr as *const SOCKADDR_IN) };
                    if sockaddr.sin_family == AF_INET {
                        let ip = u32::from_be(unsafe { sockaddr.sin_addr.S_un.S_addr });
                        ipv4_addrs.push(std::net::Ipv4Addr::from(ip));
                    }
                }
                unicast = unsafe { (*unicast).Next };
            }
            out.push(AdapterSnapshot {
                friendly_name,
                description,
                oper_up,
                ipv4_addrs,
                if_index,
                if_type,
                is_loopback,
            });
            current = entry.Next;
        }
        return Ok(out);
    }
    Err("GetAdaptersAddresses exceeded retry limit".into())
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn query_adapters() -> Result<Vec<AdapterSnapshot>, String> {
    Ok(Vec::new())
}

/// Android hides the interface table from an app: the only device this module owns is the
/// one `VpnService.Builder` established, and its state is the platform bridge's. Reporting
/// it as an adapter keeps every shared readiness check (`interface_is_connected`,
/// `interface_has_address`, the shutdown "nothing is up" gate) on one code path.
#[cfg(target_os = "android")]
fn query_adapters() -> Result<Vec<AdapterSnapshot>, String> {
    if !android_tun::is_running() {
        return Ok(Vec::new());
    }
    let address = android_tun::TUN_ADDRESS.parse().unwrap_or(std::net::Ipv4Addr::UNSPECIFIED);
    Ok(vec![AdapterSnapshot {
        friendly_name: TUN_NAME.to_string(),
        description: android_tun::CORE_LIB_FILE.to_string(),
        oper_up: true,
        ipv4_addrs: vec![address],
        if_type: android_tun::TUN_IF_TYPE,
        ..AdapterSnapshot::default()
    }])
}

// IANA interface types excluded from physical WAN readiness gating:
// `IF_TYPE_PROP_VIRTUAL` (53, Wintun/Tailscale/Happ) and `IF_TYPE_TUNNEL` (131).
#[cfg(not(target_os = "android"))]
const IF_TYPE_PROP_VIRTUAL: u32 = 53;
#[cfg(not(target_os = "android"))]
const IF_TYPE_TUNNEL: u32 = 131;
// Overlay adapters such as ZeroTier publish a dummy `0.0.0.0/0` route with
// metric >= 9000 (e.g. 9999) even before a physical uplink exists.
#[cfg(not(target_os = "android"))]
const DUMMY_ROUTE_METRIC_THRESHOLD: u32 = 9000;

#[cfg(not(target_os = "android"))]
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

#[cfg(not(target_os = "android"))]
fn has_usable_ipv4_default_route(
    adapters: &[AdapterSnapshot],
    routes: &[DefaultRouteCandidate],
) -> bool {
    let up_ifindices: std::collections::HashSet<u32> = adapters
        .iter()
        .filter(|a| a.oper_up && !a.ipv4_addrs.is_empty() && !is_virtual_or_tunnel_adapter(a))
        .map(|a| a.if_index)
        .collect();
    if up_ifindices.is_empty() {
        return false;
    }
    routes.iter().any(|r| {
        r.prefix_len == 0
            && !r.loopback
            && r.metric < DUMMY_ROUTE_METRIC_THRESHOLD
            && up_ifindices.contains(&r.if_index)
    })
}

#[cfg(windows)]
fn has_ipv4_default_route() -> bool {
    use windows::Win32::Foundation::NO_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpForwardTable2, MIB_IPFORWARD_TABLE2,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    let Ok(adapters) = query_adapters() else {
        return true;
    };
    let mut routes = Vec::new();
    unsafe {
        let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        if GetIpForwardTable2(AF_INET, &mut table) != NO_ERROR || table.is_null() {
            return true;
        }
        let count = (*table).NumEntries as usize;
        let rows = (*table).Table.as_ptr();
        for index in 0..count {
            let row = &*rows.add(index);
            if row.DestinationPrefix.Prefix.si_family == AF_INET {
                routes.push(DefaultRouteCandidate {
                    if_index: row.InterfaceIndex,
                    prefix_len: row.DestinationPrefix.PrefixLength,
                    loopback: row.Loopback.0 != 0,
                    metric: row.Metric,
                });
            }
        }
        FreeMibTable(table.cast());
    }
    has_usable_ipv4_default_route(&adapters, &routes)
}

#[cfg(not(windows))]
fn has_ipv4_default_route() -> bool {
    true
}

fn adapter_matches_connected(adapters: &[AdapterSnapshot], name: &str) -> bool {
    let target = name.to_ascii_lowercase();
    adapters
        .iter()
        .any(|a| a.oper_up && a.friendly_name.to_ascii_lowercase().contains(&target))
}

#[cfg(not(target_os = "android"))]
fn adapter_matches_address(adapters: &[AdapterSnapshot], name: &str, address: &str) -> bool {
    let Ok(want) = address.trim().parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let target = name.to_ascii_lowercase();
    adapters.iter().any(|a| {
        a.friendly_name.to_ascii_lowercase().contains(&target) && a.ipv4_addrs.contains(&want)
    })
}

fn interface_is_connected(name: &str) -> Result<bool, String> {
    let adapters = query_adapters()?;
    Ok(adapter_matches_connected(&adapters, name))
}

// Substring match, not the exact adapter name: Happ's tun2proxy engine uses
// "happ-default-tun", its sing-box engine uses "happ-tun" (mode toggle in the
// Happ UI). A name-exact check here went stale the moment a user switched
// modes — this app's own VPN then saw "Happ not active" and raced sing-box
// against Happ's already-live TUN for the WFP capture. Same substring
// approach as server.ps1's Get-PreferredPublicGatewayRoute.
#[cfg(not(target_os = "android"))]
fn active_happ_tun_present() -> Result<bool, String> {
    interface_is_connected("happ")
}

/// Whether the adapter `name` actually carries `address` (the literal chosen for
/// this connect). A stale adapter from a dead core still reports "connected",
/// and a TUN sing-box failed to address would otherwise read as ready.
#[cfg(not(target_os = "android"))]
fn interface_has_address(name: &str, address: &str) -> bool {
    let Ok(adapters) = query_adapters() else {
        return false;
    };
    adapter_matches_address(&adapters, name, address)
}

#[cfg(not(target_os = "android"))]
#[derive(Clone, Debug, Default)]
struct PidFileSnapshot {
    content: Option<String>,
    modified: Option<std::time::SystemTime>,
}

#[cfg(not(target_os = "android"))]
fn snapshot_pid_file(path: &std::path::Path) -> PidFileSnapshot {
    let content = std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let modified = std::fs::metadata(path).ok().and_then(|meta| meta.modified().ok());
    PidFileSnapshot { content, modified }
}

#[cfg(not(target_os = "android"))]
fn read_fresh_pid(path: &std::path::Path, prev: &PidFileSnapshot) -> Option<u32> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let pid = trimmed.parse::<u32>().ok().filter(|&pid| pid > 0)?;
    let modified = std::fs::metadata(path).ok().and_then(|meta| meta.modified().ok());
    let changed = prev.content.as_deref() != Some(trimmed) || prev.modified != modified;
    changed.then_some(pid)
}

#[cfg(not(target_os = "android"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessState {
    Running,
    Exited(Option<u32>),
    Unknown,
}

#[cfg(windows)]
fn process_state(pid: u32) -> ProcessState {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code: u32 = 0;
                let ok = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                if !ok {
                    ProcessState::Unknown
                } else if code == STILL_ACTIVE.0 as u32 {
                    ProcessState::Running
                } else {
                    ProcessState::Exited(Some(code))
                }
            }
            Err(err) if err.code() == ERROR_INVALID_PARAMETER.to_hresult() => {
                ProcessState::Exited(None)
            }
            Err(_) => ProcessState::Unknown,
        }
    }
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn process_state(_pid: u32) -> ProcessState {
    ProcessState::Unknown
}

/// True if any running VPN core (including a lingering legacy pre-upgrade core) is present.
/// Used on `bring_up` to skip the ~5-6 s elevated stop task on a clean cold boot.
#[cfg(not(target_os = "android"))]
fn any_vpn_core_running() -> bool {
    vpn_core_running(true)
}

/// Android: the engine is a library of this process, so "a core is running" is the
/// platform's own answer (`unidtk_vpn_is_running` of the loaded library).
#[cfg(target_os = "android")]
fn any_vpn_core_running() -> bool {
    android_tun::engine_reports_running()
}

#[cfg(windows)]
fn vpn_core_running(include_legacy: bool) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let target = unidtk_api::paths::VPN_CORE_EXE_NAME;
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            // Err towards cleanup, but never adopt an unknown process.
            return include_legacy;
        };
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found_match = false;
        let mut ok = Process32FirstW(snapshot, &mut entry).is_ok();
        while ok {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case(target)
                || (include_legacy && name.eq_ignore_ascii_case("unidtk-xray-core.exe"))
            {
                found_match = true;
                break;
            }
            ok = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found_match
    }
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn vpn_core_running(_include_legacy: bool) -> bool {
    false
}

#[cfg(not(target_os = "android"))]
fn run_diagnostic_command(label: &str, program: &str, args: &[&str]) {
    match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .no_console()
        .output()
    {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            unidtk_api::log(format!("vpn: diag {label} exit={}", output.status));
            for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
                unidtk_api::log(format!("vpn: diag {label}: {line}"));
            }
            for line in stderr.lines().filter(|line| !line.trim().is_empty()) {
                unidtk_api::log(format!("vpn: diag {label} stderr: {line}"));
            }
        }
        Err(error) => unidtk_api::log(format!("vpn: diag {label} failed: {error}")),
    }
}

#[cfg(not(target_os = "android"))]
fn log_network_snapshot(label: &str) {
    unidtk_api::log(format!("vpn: network snapshot [{label}] start"));
    run_diagnostic_command(
        "interfaces",
        "cmd.exe",
        &["/C", "chcp 65001 >NUL & netsh interface show interface"],
    );
    run_diagnostic_command(
        "routes-v4",
        "cmd.exe",
        &["/C", "chcp 65001 >NUL & route print 0.0.0.0"],
    );
    run_diagnostic_command(
        "socks-port",
        "cmd.exe",
        &["/C", &format!("netstat -ano | findstr :{SOCKS_PORT}")],
    );
    unidtk_api::log(format!("vpn: network snapshot [{label}] end"));
}

/// Android has no shell to ask: the snapshot is the two facts a failed connect is
/// diagnosed by.
#[cfg(target_os = "android")]
fn log_network_snapshot(label: &str) {
    unidtk_api::log(format!(
        "vpn: network snapshot [{label}] engine_running={} socks_open={}",
        android_tun::engine_reports_running(),
        port_is_open(SOCKS_PORT)
    ));
}

static SNAPSHOT_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn spawn_network_snapshot(label: &'static str) {
    if SNAPSHOT_IN_PROGRESS
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        unidtk_api::log(format!("vpn: network snapshot [{label}] skipped (already running)"));
        return;
    }
    std::thread::spawn(move || {
        struct SnapshotGuard;
        impl Drop for SnapshotGuard {
            fn drop(&mut self) {
                SNAPSHOT_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _guard = SnapshotGuard;
        log_network_snapshot(label);
    });
}

fn snapshot_log_offset(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// Reads only bytes appended after `saved_offset` (or from byte 0 if the file was
/// rotated/truncated below `saved_offset`). Returns `Ok(None)` when the file is
/// missing, empty, or unchanged so stale errors from previous days are never dumped.
fn read_log_delta(path: &std::path::Path, saved_offset: u64) -> std::io::Result<Option<String>> {
    use std::io::{ErrorKind, Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    if len == 0 || len == saved_offset {
        return Ok(None);
    }
    let start = if len < saved_offset { 0 } else { saved_offset };
    let text = if len.saturating_sub(start) > TAIL_BYTES {
        drop(file);
        read_tail(path, TAIL_BYTES)?
    } else {
        file.seek(SeekFrom::Start(start))?;
        let mut buffer = Vec::new();
        file.read_to_end(&mut buffer)?;
        String::from_utf8_lossy(&buffer).into_owned()
    };
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

/// Logs only new `singbox.log` lines written since `saved_offset`. Returns `true`
/// if at least one non-empty line was written by this attempt.
fn log_singbox_delta(
    label: &str,
    path: &std::path::Path,
    saved_offset: u64,
    max_lines: usize,
) -> bool {
    match read_log_delta(path, saved_offset) {
        Ok(Some(content)) => {
            let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
            if lines.is_empty() {
                unidtk_api::log(format!(
                    "vpn: no new {label}.log output from this attempt [{}]",
                    path.display()
                ));
                return false;
            }
            let start = lines.len().saturating_sub(max_lines);
            unidtk_api::log(format!(
                "vpn: {label} log new output ({} lines) [{}]",
                lines.len() - start,
                path.display()
            ));
            for line in &lines[start..] {
                unidtk_api::log(format!("vpn: {label} log: {line}"));
            }
            true
        }
        Ok(None) => {
            unidtk_api::log(format!(
                "vpn: no new {label}.log output from this attempt [{}]",
                path.display()
            ));
            false
        }
        Err(error) => {
            unidtk_api::log(format!(
                "vpn: {label} log read failed at {}: {error}",
                path.display()
            ));
            false
        }
    }
}

/// How much of a core's log the tail reads: the whole file reached 15 MB, read into
/// memory after every failed connect for its last 40 lines.
const TAIL_BYTES: u64 = 64 * 1024;

/// The last `bytes` of `path`, from the first whole line in them.
fn read_tail(path: &std::path::Path, bytes: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(bytes)))?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;
    let text = String::from_utf8_lossy(&buffer).into_owned();
    Ok(match (len > bytes, text.split_once('\n')) {
        (true, Some((_, rest))) => rest.to_string(),
        _ => text,
    })
}

// Dials the local sing-box SOCKS port directly instead of relying on the
// system-wide `wallpaper-tun` route. sing-box's TUN captures ALL system
// traffic (`strict_route: true`, by design, to avoid leaks) including a burst
// of Windows' own background connectivity/telemetry DNS queries that fire the
// moment the interface appears — and since sing-box's DNS is deliberately
// tunneled too (see build_singbox_config's dns comment), that burst piles up
// on the same proxy connection our probe would otherwise have to queue
// behind. Real-world effect: probes routed via the TUN consistently took
// ~12s per endpoint instead of the ~4s timeout, so "connected" reported
// "proxy: fail" even though the tunnel was carrying traffic fine. Hitting the
// SOCKS port straight from this process sidesteps that queue entirely — it
// still proves the full sing-box→server→endpoint chain works, just from the
// app's own connection rather than by trusting Windows to have routed one
// into the TUN, and `wallpaper-tun connected` already covers that half.
fn socks_agent(timeout: Duration) -> Result<ureq::Agent, String> {
    let proxy = ureq::Proxy::new(format!("socks5://127.0.0.1:{SOCKS_PORT}"))
        .map_err(|e| format!("proxy setup failed: {e}"))?;
    Ok(ureq::AgentBuilder::new()
        .proxy(proxy)
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .build())
}

/// How long a fresh tunnel gets to carry one request before connect gives up on it.
const PROBE_BUDGET: Duration = Duration::from_secs(10);
/// Minimum window guaranteed to the transport probe once SOCKS is already open,
/// so a slow stop/spawn sequence never starves Wave 1 down to zero.
const PROBE_MIN_WINDOW: Duration = Duration::from_secs(4);

/// One connect's whole bring-up: old core stop (up to 10 s), up to 25 s waiting for
/// the elevated helper to spawn `sing-box`, up to 15 s for the TUN, up to 5 s for
/// SOCKS, plus up to 10 s for the transport probe (65 s total < 75 s `CONNECT_WAIT`).
const CONNECT_BUDGET: Duration = Duration::from_secs(65);

/// Races rounds of endpoints concurrently and returns on the first `Ok(latency_ms)`.
fn probe_endpoints_parallel<F>(
    rounds: &[&[&str]],
    deadline: Instant,
    per_request_cap: Duration,
    between_rounds: Duration,
    probe_one: F,
) -> Result<u32, String>
where
    F: Fn(&str, Duration) -> Result<u32, String> + Send + Sync + 'static,
{
    if rounds.is_empty() {
        return Err("proxy probe failed".into());
    }
    let probe_one = std::sync::Arc::new(probe_one);
    let mut last_error = None;
    for (round_idx, urls) in rounds.iter().cycle().enumerate() {
        if round_idx > 0 && !between_rounds.is_zero() {
            if endpoint_timeout(deadline, Instant::now() + between_rounds).is_none() {
                break;
            }
            std::thread::sleep(between_rounds);
        }
        let Some(timeout) =
            endpoint_timeout(deadline, Instant::now()).map(|left| left.min(per_request_cap))
        else {
            break;
        };
        if urls.is_empty() {
            continue;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        for &url in *urls {
            let tx = tx.clone();
            let probe_one = std::sync::Arc::clone(&probe_one);
            let url = url.to_string();
            std::thread::spawn(move || {
                let res = probe_one(&url, timeout);
                let _ = tx.send(res);
            });
        }
        drop(tx);

        let wave_deadline = (Instant::now() + timeout + Duration::from_millis(150)).min(deadline);
        let mut remaining = urls.len();
        while remaining > 0 {
            let Some(wait) = wave_deadline.checked_duration_since(Instant::now()) else {
                last_error.get_or_insert_with(|| "proxy probe timed out".into());
                break;
            };
            match rx.recv_timeout(wait) {
                Ok(Ok(latency_ms)) => return Ok(latency_ms),
                Ok(Err(err)) => {
                    last_error = Some(err);
                    remaining -= 1;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    last_error.get_or_insert_with(|| "proxy probe timed out".into());
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "proxy probe failed".into()))
}

/// Whether the tunnel carries traffic, raced in parallel rounds until `deadline`.
/// Any HTTP status response (2xx/3xx/4xx/5xx) proves bytes flowed through the tunnel.
fn probe_vpn_transport(deadline: Instant) -> Result<u32, String> {
    const WAVE_1: &[&str] = &[
        "http://1.1.1.1/cdn-cgi/trace",
        "http://cp.cloudflare.com/generate_204",
        "https://1.1.1.1/",
    ];
    const WAVE_2: &[&str] = &[
        "http://www.gstatic.com/generate_204",
        "https://8.8.8.8/",
    ];
    probe_endpoints_parallel(
        &[WAVE_1, WAVE_2],
        deadline,
        Duration::from_secs(3),
        Duration::from_millis(150),
        |url, timeout| {
            let start = Instant::now();
            let agent = socks_agent(timeout)?;
            unidtk_api::log(format!("vpn: probe http {url} start"));
            match agent
                .get(url)
                .timeout(timeout)
                .set("User-Agent", "shell-vpn-probe/1.0")
                .call()
            {
                // Any HTTP status (including the 4xx/5xx Err(Status) arm) means
                // bytes flowed end-to-end through the tunnel.
                Ok(response) => {
                    let status = response.status();
                    unidtk_api::log(format!("vpn: probe http {url} OK status={status}"));
                    Ok(start.elapsed().as_millis().min(u32::MAX as u128) as u32)
                }
                Err(ureq::Error::Status(status, _)) => {
                    unidtk_api::log(format!("vpn: probe http {url} reachable, status={status}"));
                    Ok(start.elapsed().as_millis().min(u32::MAX as u128) as u32)
                }
                Err(error) => {
                    let error = error.to_string();
                    unidtk_api::log(format!("vpn: probe http {url} failed: {error}"));
                    Err(error)
                }
            }
        },
    )
}

// Cloudflare's edge answers this path with `ip=<caller>` (plus timing/colo
// fields) even when hit by IP literal — same DNS-avoidance reasoning as
// probe_vpn_transport(). This is the actual "is the VPN working" signal: the
// value must differ from the pre-connect reading (see log_public_ip) once the
// tunnel is up, since traffic now exits through the VPN server, not the ISP.
fn extract_trace_ip(body: &str) -> Result<String, String> {
    body.lines()
        .find_map(|line| line.strip_prefix("ip="))
        .map(|ip| ip.to_string())
        .ok_or_else(|| "no ip= field in trace response".to_string())
}

/// No proxy up yet (pre-connect) or already torn down (post-disconnect) —
/// goes out over the normal system route.
fn fetch_public_ip_direct() -> Result<String, String> {
    let response = ureq::get("https://1.1.1.1/cdn-cgi/trace")
        .set("User-Agent", "shell-vpn-probe/1.0")
        .timeout(Duration::from_secs(4))
        .call()
        .map_err(|e| format!("trace request failed: {e}"))?;
    extract_trace_ip(&response.into_string().map_err(|e| format!("trace read failed: {e}"))?)
}

/// Proxy is up (post-connect, before disconnect stops it) — same rationale as
/// probe_vpn_transport(): go straight through the local SOCKS port instead of
/// the system-wide TUN route, so this doesn't queue behind Windows' own
/// background DNS traffic and time out even though the tunnel is fine.
fn fetch_public_ip_via_proxy() -> Result<String, String> {
    let agent = socks_agent(Duration::from_secs(4))?;
    let response = agent
        .get("https://1.1.1.1/cdn-cgi/trace")
        .set("User-Agent", "shell-vpn-probe/1.0")
        .call()
        .map_err(|e| format!("trace request failed: {e}"))?;
    extract_trace_ip(&response.into_string().map_err(|e| format!("trace read failed: {e}"))?)
}

fn log_public_ip(label: &str) {
    match fetch_public_ip_direct() {
        Ok(ip) => unidtk_api::log(format!("vpn: public ip [{label}] = {ip}")),
        Err(error) => unidtk_api::log(format!("vpn: public ip [{label}] lookup failed: {error}")),
    }
}

/// Reject a generated config before anything tries to run it. sing-box changes
/// its schema between major versions (e.g. the legacy DNS server form was
/// removed in 1.14), and a rejected config otherwise surfaces only as an
/// opaque "TUN never came up". Cheap: one short-lived `sing-box check`.
#[cfg(not(target_os = "android"))]
fn validate_singbox_config(path: &std::path::Path) -> Result<(), String> {
    let output = Command::new(singbox_exe())
        .args(["check", "-c"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .no_console()
        .output()
        .map_err(|e| format!("sing-box check failed to start: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("unknown error")
        .trim()
        .to_string();
    Err(format!("sing-box rejected the config: {reason}"))
}

#[cfg(windows)]
fn tcp_port_listening_ipv4(port: u16) -> Option<bool> {
    use std::net::Ipv4Addr;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetTcpTable, MIB_TCPROW_LH, MIB_TCPTABLE, MIB_TCP_STATE_LISTEN,
    };

    let mut size: u32 = 4096;
    let mut buffer: Vec<u64> = Vec::new();
    for _ in 0..4 {
        buffer.resize((size as usize).div_ceil(8).max(1), 0);
        let table = buffer.as_mut_ptr().cast::<MIB_TCPTABLE>();
        let status = unsafe { GetTcpTable(Some(table), &mut size, false) };
        if status == ERROR_INSUFFICIENT_BUFFER.0 {
            continue;
        }
        if status != NO_ERROR.0 {
            return None;
        }
        let table_ref = unsafe { &*table };
        let count = table_ref.dwNumEntries as usize;
        let needed = std::mem::size_of::<u32>()
            .saturating_add(count.saturating_mul(std::mem::size_of::<MIB_TCPROW_LH>()));
        if needed > buffer.len() * std::mem::size_of::<u64>() {
            return None;
        }
        let rows = table_ref.table.as_ptr();
        for index in 0..count {
            let row = unsafe { &*rows.add(index) };
            if unsafe { row.Anonymous.State } != MIB_TCP_STATE_LISTEN {
                continue;
            }
            let row_port = u16::from_be((row.dwLocalPort & 0xffff) as u16);
            if row_port != port {
                continue;
            }
            let addr = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            if addr == Ipv4Addr::LOCALHOST || addr == Ipv4Addr::UNSPECIFIED {
                return Some(true);
            }
        }
        return Some(false);
    }
    None
}

fn port_is_open(port: u16) -> bool {
    use std::net::TcpStream;
    // Fast-path closed ports in <0.1 ms via GetTcpTable instead of burning 150 ms
    // per closed loopback connect_timeout during 75 ms polling.
    #[cfg(windows)]
    if matches!(tcp_port_listening_ipv4(port), Some(false)) {
        return false;
    }
    TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(150),
    )
    .is_ok()
}

#[cfg(not(target_os = "android"))]
fn ensure_binaries_present() -> Result<(), String> {
    let singbox = singbox_exe();
    if !singbox.exists() {
        return Err(format!(
            "{} not found at {} (bundled build missing?)",
            unidtk_api::paths::VPN_CORE_EXE_NAME,
            singbox.display()
        ));
    }
    let helper = vpn_helper_exe();
    if !helper.exists() {
        return Err(format!(
            "vpn-helper.exe not found at {} (run `udtk build` to install it)",
            helper.display()
        ));
    }
    Ok(())
}

/// Android has no executable to check: the engine is the bundled `libunidtk_vpn_core.so`
/// next to the app, and loading it is the check.
#[cfg(target_os = "android")]
fn ensure_binaries_present() -> Result<(), String> {
    if android_tun::core_available() {
        return Ok(());
    }
    Err(format!(
        "{} not found in {} (bundled build missing?)",
        android_tun::CORE_LIB_FILE,
        unidtk_api::paths::install_dir().display()
    ))
}

/// Outcome of a successful bring-up: the tunnel carried a request. A tunnel whose probe
/// never got an answer is refused, not reported as connected with a warning (the switch
/// used to say "on" while nothing passed). The `ip_unverified` signal derived from
/// `pre_ip_handle` stays evidence, not a hard gate.
struct BringUpResult {
    latency_ms: Option<u32>,
    /// Started near the top of `bring_up()` (in parallel with stop/start), not
    /// yet joined (`None` when adopting an already-running boot-started core).
    /// `connect_internal()` joins it on its own detached post-commit thread so
    /// egress comparison never delays `connected = true`.
    pre_ip_handle: Option<std::thread::JoinHandle<Result<String, String>>>,
    adopted: bool,
}

/// Fire the elevated stop task (falls back to `schtasks /end` if the helper
/// task can't be started). Does NOT touch runtime state and does NOT wait —
/// callers that need the processes actually gone must follow up with
/// `wait_until_stopped`, handing it the returned nonce.
///
/// `None` means no done-marker will ever appear for this stop (the script
/// wasn't fired, or its request file couldn't be written), so a waiter has
/// nothing to wait on beyond the port/TUN going quiet.
#[cfg(not(target_os = "android"))]
fn perform_stop() -> Option<String> {
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        STOP_NONCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    // Order matters: drop any previous run's marker before the script that
    // writes the new one can start, or a waiter would accept a stale file.
    let _ = std::fs::remove_file(stop_done_path());
    let request = std::fs::write(
        stop_cutoff_path(),
        format!("{nonce}\n{}\n", chrono::Utc::now().to_rfc3339()),
    );
    if let Err(e) = &request {
        // Not fatal: the script falls back to killing every matching core
        // regardless of age, i.e. the old fire-and-forget behaviour.
        unidtk_api::log(format!("vpn: write stop request failed: {e}"));
    }
    // The elevated task runs vpn-helper.exe; without it there is no way to
    // kill the elevated sing-box (this process is unelevated). Fall back to
    // ending the start task itself and let the caller's port/TUN checks decide.
    if !vpn_helper_exe().exists() {
        unidtk_api::log(format!(
            "vpn: {} missing — cannot run the elevated stop (run `shell build`)",
            vpn_helper_exe().display()
        ));
        task_stop(SINGBOX_TASK);
        return None;
    }
    match task_start(VPN_STOP_TASK) {
        Ok(()) => {
            unidtk_api::log(format!("vpn: elevated stop task started (nonce={nonce})"));
            request.ok().map(|()| nonce)
        }
        Err(e) => {
            unidtk_api::log(format!("vpn: elevated stop task failed: {e}"));
            task_stop(SINGBOX_TASK);
            None
        }
    }
}

/// Android: the service owns the device, so asking it to stop is the whole teardown:
/// there is no elevated helper and no done-marker to wait for.
#[cfg(target_os = "android")]
fn perform_stop() -> Option<String> {
    if let Err(error) = android_tun::stop_tunnel() {
        unidtk_api::log(format!("vpn: the platform refused to stop the tunnel: {error}"));
    }
    None
}

/// Has the elevated stop script fired with this nonce finished its kill?
fn stop_marker_seen(nonce: &str) -> bool {
    std::fs::read_to_string(stop_done_path())
        .map(|content| content.trim() == nonce)
        .unwrap_or(false)
}

/// Poll until the stop fired with `stop_nonce` has reported itself done AND
/// neither the local SOCKS port nor the wallpaper TUN interface is present,
/// i.e. the previous run is truly gone. Returns `false`
/// if that hasn't happened by the deadline.
///
/// This closes the stop→start race that made connect flaky: the stop task
/// launches a helper that itself takes ~1–3 s to spawn and kill the
/// core, so checking the port immediately after firing it saw the *old*
/// sing-box still holding 12908 ("port already in use") — or an old, dying TUN
/// adapter reported "connected" and got mistaken for a fresh one.
///
/// The port/TUN checks alone were not enough, because they also pass when
/// there was nothing to stop in the first place — the usual case for the first
/// connect after an app restart. That returned instantly, bring_up() started
/// the cores, and the still-in-flight kill landed on THEM a second later:
/// sing-box was killed between logging its first line and creating the
/// adapter, so connect failed with the opaque "sing-box did not bring up the
/// wallpaper TUN interface" while singbox.log showed no error at all. Hence
/// the done-marker: it is the only signal that the kill is behind us rather
/// than ahead of us.
fn wait_until_stopped(timeout: Duration, stop_nonce: Option<&str>) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let stop_done = stop_nonce.map_or(true, stop_marker_seen);
        let socks_up = port_is_open(SOCKS_PORT);
        let tun_up = interface_is_connected(TUN_NAME).unwrap_or(false);
        if stop_done && !socks_up && !tun_up {
            return true;
        }
        if Instant::now() >= deadline {
            unidtk_api::log(format!(
                "vpn: wait_until_stopped timed out (stop_done={stop_done} socks_up={socks_up} tun_up={tun_up})"
            ));
            return false;
        }
        std::thread::sleep(Duration::from_millis(75));
    }
}

/// Maximum time `try_adopt_running_core` waits for an already-spawned pre-boot
/// `sing-box` to finish initializing Wintun and SOCKS before falling back to a clean restart.
#[cfg(not(target_os = "android"))]
const ADOPT_READY_MAX: Duration = Duration::from_secs(8);
/// Portion of `CONNECT_BUDGET` kept free for fallback stop + spawn + TUN + probe.
#[cfg(not(target_os = "android"))]
const ADOPT_FALLBACK_RESERVE: Duration = Duration::from_secs(45);
#[cfg(not(target_os = "android"))]
const ADOPT_POLL_INTERVAL: Duration = Duration::from_millis(150);
#[cfg(not(target_os = "android"))]
const ADOPT_HAPP_RECHECK: Duration = Duration::from_secs(1);

#[cfg(not(target_os = "android"))]
fn adopt_wait_deadline(now: Instant, deadline: Instant) -> Option<Instant> {
    let reserve_cap = deadline.checked_sub(ADOPT_FALLBACK_RESERVE)?;
    if reserve_cap <= now {
        return None;
    }
    Some(reserve_cap.min(now + ADOPT_READY_MAX))
}

/// Adopts an already-running `sing-box.exe` pre-started at Windows boot when
/// `vpn_boot.json` matches `server.key`, both TUN (`TUN_NAME` with the manifest's
/// literal) and SOCKS become active within the bounded adopt window, and
/// `probe_vpn_transport()` confirms end-to-end connectivity. Returns `None`
/// (invalidating a stale manifest when needed) so the caller falls back cleanly
/// to a stop + fresh start.
#[cfg(not(target_os = "android"))]
fn try_adopt_running_core(
    server: &VpnServer,
    epoch: u64,
    deadline: Instant,
) -> Option<Result<BringUpResult, String>> {
    let manifest_path = vpn_boot_path();
    let Some(manifest) = read_vpn_boot_manifest_at(&manifest_path) else {
        unidtk_api::log("vpn: adopt skipped (vpn_boot.json missing or unreadable)");
        return None;
    };
    if !manifest_matches_server(&manifest, &server.key) {
        unidtk_api::log(format!(
            "vpn: adopt skipped (manifest mismatch: enabled={} manifest_key={:?} wanted_key={:?} tun={:?})",
            manifest.enabled, manifest.server_key, server.key, manifest.tun_literal
        ));
        if !manifest.tun_literal.is_empty() {
            sync_vpn_boot_manifest_at(&manifest_path, manifest.enabled, &server.key, Some(""));
        }
        return None;
    }
    // A provider can reuse a tag after changing transports, or a pre-upgrade boot plan may still
    // sit on disk. Verify the written sing-box outbound matches `server` before adopting.
    let config = singbox_config_path();
    let matches_plan = std::fs::symlink_metadata(&config)
        .is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
        && std::fs::read(&config)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|p| matches_singbox_boot_plan(server, &p));
    if !matches_plan {
        unidtk_api::log("vpn: adopt skipped (missing or mismatched sing-box plan)");
        return None;
    }
    if !vpn_core_running(false) {
        unidtk_api::log("vpn: adopt skipped (sing-box not running)");
        return None;
    }
    match active_happ_tun_present() {
        Ok(true) => {
            return Some(Err(
                "Happ VPN/TUN is active; disconnect Happ before starting wallpaper VPN".into(),
            ));
        }
        Ok(false) => {}
        Err(error) => return Some(Err(error)),
    }

    let wait_started = Instant::now();
    let wait_until = adopt_wait_deadline(wait_started, deadline);
    let mut last_happ_check = wait_started;
    let mut logged_waiting = false;
    loop {
        if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
            unidtk_api::log("vpn: adopt cancelled (epoch changed during readiness wait)");
            return Some(Err("VPN was disconnected while connecting".into()));
        }
        let tun_up = interface_is_connected(TUN_NAME).unwrap_or(false)
            && interface_has_address(TUN_NAME, &manifest.tun_literal);
        let socks_up = port_is_open(SOCKS_PORT);
        if tun_up && socks_up {
            if logged_waiting {
                unidtk_api::log(format!(
                    "vpn: pre-boot sing-box became ready after {}ms (tun={})",
                    wait_started.elapsed().as_millis(),
                    manifest.tun_literal
                ));
            }
            break;
        }
        let now = Instant::now();
        if !vpn_core_running(false) {
            unidtk_api::log(format!(
                "vpn: adopt skipped (pre-boot sing-box exited after {}ms)",
                wait_started.elapsed().as_millis()
            ));
            return None;
        }
        if now.duration_since(last_happ_check) >= ADOPT_HAPP_RECHECK {
            last_happ_check = now;
            match active_happ_tun_present() {
                Ok(true) => {
                    return Some(Err(
                        "Happ VPN/TUN is active; disconnect Happ before starting wallpaper VPN"
                            .into(),
                    ));
                }
                Ok(false) => {}
                Err(error) => return Some(Err(error)),
            }
        }
        let Some(cap) = wait_until.filter(|cap| now < *cap) else {
            unidtk_api::log(format!(
                "vpn: adopt skipped (tun_up={tun_up} socks_up={socks_up} tun={} waited={}ms)",
                manifest.tun_literal,
                wait_started.elapsed().as_millis()
            ));
            return None;
        };
        if !logged_waiting {
            logged_waiting = true;
            unidtk_api::log(format!(
                "vpn: pre-boot sing-box running (tun_up={tun_up} socks_up={socks_up}); waiting up to {}ms for {}",
                cap.saturating_duration_since(now).as_millis(),
                manifest.tun_literal
            ));
        }
        std::thread::sleep(ADOPT_POLL_INTERVAL.min(cap.saturating_duration_since(now)));
    }

    let now = Instant::now();
    let probe_deadline = deadline
        .max(now + PROBE_MIN_WINDOW)
        .min(now + PROBE_BUDGET);
    match probe_vpn_transport(probe_deadline) {
        Ok(latency_ms) => {
            if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                // Superseding caller (`disconnect`, `shutdown`, or `select_server`)
                // owns stopping or replacing the core once we release `lifecycle()`.
                unidtk_api::log("vpn: adopted connect superseded after probe");
                return Some(Err("VPN was disconnected while connecting".into()));
            }
            unidtk_api::log(format!(
                "vpn: adopted boot-started sing-box core (tag={} tun={} latency={}ms)",
                server.tag, manifest.tun_literal, latency_ms
            ));
            Some(Ok(BringUpResult {
                latency_ms: Some(latency_ms),
                pre_ip_handle: None,
                adopted: true,
            }))
        }
        Err(error) => {
            if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                unidtk_api::log("vpn: adopted connect superseded during failed probe");
                return Some(Err("VPN was disconnected while connecting".into()));
            }
            unidtk_api::log(format!(
                "vpn: adopted core probe failed ({error}); invalidating manifest and restarting cleanly"
            ));
            sync_vpn_boot_manifest_at(&manifest_path, manifest.enabled, &server.key, Some(""));
            None
        }
    }
}

#[cfg(not(target_os = "android"))]
fn matches_singbox_boot_plan(server: &VpnServer, cfg: &serde_json::Value) -> bool {
    if cfg.get("engine").is_some() {
        return false;
    }
    let Some(outbound) = cfg.get("outbounds").and_then(|v| v.as_array()).and_then(|a| a.first()) else {
        return false;
    };
    let expected_proto = if server.protocol == "trojan" { "trojan" } else { "vless" };
    if outbound.get("type").and_then(|v| v.as_str()) != Some(expected_proto)
        || outbound.get("server_port").and_then(|v| v.as_u64()) != Some(server.port as u64)
    {
        return false;
    }
    let tls_frag = outbound.pointer("/tls/fragment").and_then(|v| v.as_bool()).unwrap_or(false);
    let tls_rec_frag = outbound.pointer("/tls/record_fragment").and_then(|v| v.as_bool()).unwrap_or(false);
    if tls_frag != server.tls_fragment || tls_rec_frag != server.tls_record_fragment {
        return false;
    }
    let expected_transport = match server.network.as_str() {
        "ws" => Some("ws"),
        "grpc" => Some("grpc"),
        "xhttp" | "splithttp" => Some("xhttp"),
        _ => None,
    };
    outbound.pointer("/transport/type").and_then(|v| v.as_str()) == expected_transport
}

/// Bring the tunnel up for `server`. Runs entirely WITHOUT holding the runtime
/// mutex — the long port/TUN waits and HTTP probe (tens of seconds worst case)
/// must not block `status()`/`select_server()` polling on the same lock.
#[cfg(not(target_os = "android"))]
fn bring_up(
    server: &VpnServer,
    epoch: u64,
    deadline: Instant,
    allow_adopt: bool,
) -> Result<BringUpResult, String> {
    ensure_binaries_present()?;
    let engine_name = "sing-box";
    let engine_exe = singbox_exe();
    let superseded = || CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch;
    // A core this bring-up started is stopped again before it reports anything: the
    // disconnect that superseded it may have run its own stop before the start.
    let abandon = |message: &str| -> String {
        unidtk_api::log(format!("vpn: {message}; stopping the core this connect started"));
        let nonce = perform_stop();
        let _ = wait_until_stopped(Duration::from_secs(5), nonce.as_deref());
        message.to_string()
    };
    unidtk_api::log(format!(
        "vpn: bring_up tag={} engine={} tls_fragment={} allow_adopt={allow_adopt}",
        server.tag, engine_name, server.tls_fragment
    ));
    unidtk_api::log(format!(
        "vpn: core log singbox={} exe={}",
        singbox_log_path().display(),
        engine_exe.display()
    ));

    if allow_adopt {
        if let Some(adopted_result) = try_adopt_running_core(server, epoch, deadline) {
            return adopted_result;
        }
    }

    // Start dial resolution and baseline direct-IP lookup here so both overlap
    // stop/Happ checks (`#538`); IPv4 literals fast-path without spawning a thread.
    let dial_lookup = begin_dial_resolution(&server.host);
    // Baseline reading — whatever this machine's exit IP is right now (ISP or
    // a still-live previous tunnel). Compared against the "post-connect"
    // reading after the probe; result feeds `ip_unverified` (informational).
    // Runs in parallel with stop/start so a slow lookup doesn't delay
    // perform_stop()/restart. Joined after the probe (by then startup has
    // already taken several seconds, so the join is usually free).
    let pre_ip_handle = std::thread::spawn(|| {
        let result = fetch_public_ip_direct();
        match &result {
            Ok(ip) => unidtk_api::log(format!("vpn: public ip [pre-connect] = {ip}")),
            Err(error) => {
                unidtk_api::log(format!("vpn: public ip [pre-connect] lookup failed: {error}"))
            }
        }
        result
    });

    // Start from a clean slate: if a prior core, SOCKS listener, or TUN adapter
    // is present, stop it and wait before starting the new core. On a clean cold
    // boot nothing is running, so skip the ~5-6 s elevated stop round-trip.
    let core_running = any_vpn_core_running();
    let tun_up = interface_is_connected(TUN_NAME).unwrap_or(true);
    let socks_up = port_is_open(SOCKS_PORT);
    let ran_stop = core_running || tun_up || socks_up;
    if ran_stop {
        let stop_nonce = perform_stop();
        let stop_wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(10));
        if !wait_until_stopped(stop_wait, stop_nonce.as_deref()) {
            return Err("previous VPN processes did not shut down in time; try again".into());
        }
        if port_is_open(SOCKS_PORT) {
            return Err(format!(
                "local SOCKS port {SOCKS_PORT} is still in use after stopping; refusing to start"
            ));
        }
    } else {
        unidtk_api::log("vpn: clean state on bring_up (no core/socks/tun); skipping stop task");
    }

    let happ_active = active_happ_tun_present()?;
    unidtk_api::log(format!("vpn: happ-default-tun active={happ_active}"));
    if happ_active {
        return Err("Happ VPN/TUN is active; disconnect Happ before starting wallpaper VPN".into());
    }

    // The proxy's own hostname cannot be resolved through the proxy (`#538`):
    // the lookup ran on a background thread in parallel with stop/Happ checks above.
    // A missed deadline here is a cancellation, not a failure to report.
    if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
        return Err("VPN was disconnected while connecting".into());
    }
    let dial = match finish_dial_resolution(dial_lookup) {
        Ok(ip) => ip,
        Err(first_err) if ran_stop => {
            // If the previous tunnel was dead/blackholed while `dial_lookup` ran in
            // parallel with `perform_stop()`, DNS now has a clean ISP path after
            // `wait_until_stopped()` — retry once before failing.
            unidtk_api::log(format!(
                "vpn: dial resolve failed while stopping prior tunnel ({first_err}); retrying cleanly"
            ));
            if superseded() {
                return Err("VPN was disconnected while connecting".into());
            }
            resolve_ipv4(&server.host)?
        }
        Err(err) => return Err(err),
    };

    // The TUN is chosen now, after the old adapter is gone (its address must not
    // block the candidate) and before the config is written.
    let occupied = occupied_v4_ranges();
    let (tun, tun_literal) = pick_tun_address(&occupied);
    unidtk_api::log(format!("vpn: tun address {tun} ({} held ranges)", occupied.len()));

    let singbox_cfg = build_singbox_config(server, &dial, &tun);
    std::fs::write(
        singbox_config_path(),
        serde_json::to_string_pretty(&singbox_cfg).unwrap_or_default(),
    )
    .map_err(|e| format!("write {engine_name} config failed: {e}"))?;
    // Invalidate `tun_literal` before starting the new core so a failed or
    // cancelled connect never leaves an unverified config eligible for
    // `boot-start` on the next Windows boot. Written with `&tun_literal` only
    // after `probe_vpn_transport()` succeeds.
    sync_vpn_boot_manifest_at(
        &vpn_boot_path(),
        auto_connect_on(),
        &server.key,
        Some(""),
    );
    // Schema validation (`sing-box check`) spawns a full cold copy of the core.
    // Skip it on the happy path; run it in `!tun_ready` only when the spawned core
    // exited prematurely or wrote new log lines.

    // When `perform_stop()` ran (several seconds elapsed since the first check),
    // re-check Happ right before claiming the TUN. Skip on a clean cold start.
    if ran_stop && active_happ_tun_present()? {
        unidtk_api::log("vpn: happ-default-tun became active mid-connect; aborting");
        let _ = perform_stop();
        return Err(
            "Happ VPN/TUN is active; disconnect Happ before starting wallpaper VPN".into(),
        );
    }

    // A disconnect that landed during the stop/validation above already owns the
    // state; starting the core now would fight it (`#538` widened this window).
    if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
        unidtk_api::log("vpn: connect superseded before the core started; aborting");
        return Err("VPN was disconnected while connecting".into());
    }

    let pid_path = vpn_core_pid_path();
    let log_path = singbox_log_path();
    let pid_snapshot = snapshot_pid_file(&pid_path);
    let log_offset = snapshot_log_offset(&log_path);

    if let Err(e) = task_start(SINGBOX_TASK) {
        let _ = perform_stop();
        return Err(e);
    }
    unidtk_api::log("vpn: sing-box task started");

    // Two-phase PID-aware TUN wait (75 ms polling):
    // 1. Wait up to 25 s for vpn-helper to spawn a fresh sing-box PID (while
    //    checking TUN and SOCKS on every tick in case the PID file races).
    // 2. Once a fresh PID is observed, give it a full 15 s TUN bring-up budget,
    //    bailing immediately if that PID exits prematurely or connect is superseded.
    const POLL_INTERVAL: Duration = Duration::from_millis(75);
    const SPAWN_WAIT_BUDGET: Duration = Duration::from_secs(25);
    const TUN_BRINGUP_BUDGET: Duration = Duration::from_secs(15);
    const WAIT_LOG_INTERVAL: Duration = Duration::from_millis(2500);

    let wait_start = Instant::now();
    let spawn_deadline = wait_start + SPAWN_WAIT_BUDGET;
    let mut observed_pid: Option<(u32, Instant)> = None;
    let mut socks_seen_deadline: Option<Instant> = None;
    let mut last_log_at = wait_start;
    let mut tun_ready = false;
    let mut spawned_exited_early = false;
    let mut attempt = 0usize;

    loop {
        attempt += 1;
        if superseded() {
            return Err(abandon("VPN was disconnected while connecting"));
        }
        // The adapter must carry the address chosen for this connect: a leftover
        // `wallpaper-tun` from a dead core answers "connected" too, and the
        // config then could not have set its address.
        if interface_is_connected(TUN_NAME).unwrap_or(false)
            && interface_has_address(TUN_NAME, &tun_literal)
        {
            unidtk_api::log(format!(
                "vpn: {TUN_NAME} connected at {tun_literal} after {attempt} checks ({}ms)",
                wait_start.elapsed().as_millis()
            ));
            tun_ready = true;
            break;
        }
        if observed_pid.is_none() {
            if let Some(pid) = read_fresh_pid(&pid_path, &pid_snapshot) {
                let tun_deadline = Instant::now() + TUN_BRINGUP_BUDGET;
                observed_pid = Some((pid, tun_deadline));
                unidtk_api::log(format!(
                    "vpn: spawned sing-box pid {pid} detected after {}ms; waiting up to {}s for {TUN_NAME} at {tun_literal}",
                    wait_start.elapsed().as_millis(),
                    TUN_BRINGUP_BUDGET.as_secs()
                ));
                last_log_at = Instant::now();
            } else if socks_seen_deadline.is_none() && port_is_open(SOCKS_PORT) {
                socks_seen_deadline = Some(Instant::now() + TUN_BRINGUP_BUDGET);
                unidtk_api::log(format!(
                    "vpn: socks port {SOCKS_PORT} opened before vpn_core.pid; waiting up to {}s for {TUN_NAME}",
                    TUN_BRINGUP_BUDGET.as_secs()
                ));
                last_log_at = Instant::now();
            }
        }
        if let Some((pid, tun_deadline)) = observed_pid {
            if let ProcessState::Exited(code) = process_state(pid) {
                unidtk_api::log(format!(
                    "vpn: spawned sing-box pid {pid} exited prematurely (code={code:?})"
                ));
                spawned_exited_early = true;
                break;
            }
            if Instant::now() >= tun_deadline {
                unidtk_api::log(format!(
                    "vpn: {TUN_NAME} did not come up within {}s after sing-box pid {pid} spawned",
                    TUN_BRINGUP_BUDGET.as_secs()
                ));
                break;
            }
        } else if let Some(socks_tun_deadline) = socks_seen_deadline {
            if Instant::now() >= socks_tun_deadline {
                unidtk_api::log(format!(
                    "vpn: {TUN_NAME} did not come up within {}s after SOCKS port opened",
                    TUN_BRINGUP_BUDGET.as_secs()
                ));
                break;
            }
        } else if Instant::now() >= spawn_deadline {
            unidtk_api::log(format!(
                "vpn: vpn-helper did not spawn sing-box within {}s",
                SPAWN_WAIT_BUDGET.as_secs()
            ));
            break;
        }
        if attempt == 1 || last_log_at.elapsed() >= WAIT_LOG_INTERVAL {
            if let Some((pid, _)) = observed_pid {
                unidtk_api::log(format!(
                    "vpn: waiting for {TUN_NAME} at {tun_literal} (pid={pid}, check {attempt}, elapsed={}ms)",
                    wait_start.elapsed().as_millis()
                ));
            } else {
                unidtk_api::log(format!(
                    "vpn: waiting for sing-box spawn / {TUN_NAME} at {tun_literal} (check {attempt}, elapsed={}ms)",
                    wait_start.elapsed().as_millis()
                ));
            }
            last_log_at = Instant::now();
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if !tun_ready {
        unidtk_api::log("vpn: wallpaper TUN interface never became connected");
        let has_new_log = log_singbox_delta("singbox", &log_path, log_offset, 40);
        spawn_network_snapshot("singbox-failed");
        let schema_err = if spawned_exited_early || has_new_log {
            let err = validate_singbox_config(&singbox_config_path()).err();
            if let Some(ref e) = err {
                unidtk_api::log(format!("vpn: config validation failed: {e}"));
            }
            err
        } else {
            None
        };
        // Happ can come up in the ~5s it took the core to fail, i.e. after our
        // last check above — surface that as the likely cause instead of the
        // generic message, since users otherwise have no way to tell "server
        // is dead" apart from "Happ is fighting you for the TUN".
        let happ_suspect = active_happ_tun_present().unwrap_or(false);
        let stop_nonce = perform_stop();
        let _ = wait_until_stopped(Duration::from_secs(3), stop_nonce.as_deref());
        if let Some(err) = schema_err {
            return Err(err);
        }
        return Err(if happ_suspect {
            format!(
                "{engine_name} could not bring up the wallpaper TUN interface — Happ's VPN/TUN is active \
                 and likely conflicting; fully quit Happ (not just its toggle) and try again"
            )
        } else {
            format!("{engine_name} did not bring up the wallpaper TUN interface (see singbox.log)")
        });
    }
    // SOCKS inbound readiness: the probe below (and the status watchdog) talk
    // to the tunnel through it, so make sure it is up before reporting success.
    const SOCKS_WAIT_BUDGET: Duration = Duration::from_secs(5);
    let socks_start = Instant::now();
    let socks_deadline = socks_start + SOCKS_WAIT_BUDGET;
    let mut socks_last_log = socks_start;
    let mut socks_ready = false;
    let mut socks_attempt = 0usize;
    loop {
        socks_attempt += 1;
        if superseded() {
            return Err(abandon("VPN was disconnected while connecting"));
        }
        if port_is_open(SOCKS_PORT) {
            unidtk_api::log(format!(
                "vpn: socks port {SOCKS_PORT} opened after {socks_attempt} checks ({}ms)",
                socks_start.elapsed().as_millis()
            ));
            socks_ready = true;
            break;
        }
        if let Some((pid, _)) = observed_pid {
            if let ProcessState::Exited(code) = process_state(pid) {
                unidtk_api::log(format!(
                    "vpn: sing-box pid {pid} exited before opening SOCKS port (code={code:?})"
                ));
                break;
            }
        }
        if Instant::now() >= socks_deadline {
            break;
        }
        if socks_attempt == 1 || socks_last_log.elapsed() >= WAIT_LOG_INTERVAL {
            unidtk_api::log(format!(
                "vpn: waiting for socks port {SOCKS_PORT} (check {socks_attempt}, elapsed={}ms)",
                socks_start.elapsed().as_millis()
            ));
            socks_last_log = Instant::now();
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if !socks_ready {
        unidtk_api::log(format!("vpn: {engine_name} socks port never opened"));
        let _ = log_singbox_delta("singbox", &log_path, log_offset, 40);
        let stop_nonce = perform_stop();
        let _ = wait_until_stopped(Duration::from_secs(3), stop_nonce.as_deref());
        return Err(format!(
            "{engine_name} did not open its local SOCKS port in time (see singbox.log)"
        ));
    }

    let now = Instant::now();
    let probe_deadline = deadline
        .max(now + PROBE_MIN_WINDOW)
        .min(now + PROBE_BUDGET);
    let latency_ms = match probe_vpn_transport(probe_deadline) {
        Ok(latency_ms) => {
            unidtk_api::log(format!("vpn: proxy probe OK latency={latency_ms}ms"));
            latency_ms
        }
        Err(error) => {
            unidtk_api::log(format!("vpn: proxy probe failed: {error}"));
            let _ = log_singbox_delta("singbox", &log_path, log_offset, 20);
            return Err(abandon(&format!("the server carries no traffic: {error}")));
        }
    };
    if superseded() {
        return Err(abandon("VPN was disconnected while connecting"));
    }

    // Persist the verified TUN literal only after end-to-end probe success so
    // `boot-start` only pre-launches known-good configs.
    sync_vpn_boot_manifest_at(
        &vpn_boot_path(),
        auto_connect_on(),
        &server.key,
        Some(&tun_literal),
    );

    // Off the hot path, on a detached thread: status()'s watchdog polls the
    // SOCKS port again within ~200ms of connect() committing, so anything
    // slow here (the network snapshot alone was 1-2s of subprocess spawns,
    // and a fresh post-connect IP lookup adds up to another ~4s) was pushing
    // that poll into a window where it saw a false "port closed" and flipped
    // the UI back to disconnected right after a real success. Egress
    // verification (pre vs. post IP) is therefore NOT computed here — it's
    // finished by `connect()` on its own detached thread, after
    // `connected = true` has already been committed and returned to the
    // frontend, so it can never delay that commit. `pre_ip_handle` is handed
    // back via `BringUpResult` for that later thread to join.
    spawn_network_snapshot("connected");

    unidtk_api::log("vpn: bring_up connected OK");
    Ok(BringUpResult {
        latency_ms: Some(latency_ms),
        pre_ip_handle: Some(pre_ip_handle),
        adopted: false,
    })
}

// --- Android: the tunnel the OS owns ---
//
// Everything above brings a desktop tunnel up: an elevated task spawns the engine, the
// engine owns the adapter, and readiness is read off that adapter. Android inverts all of
// it. Only a `VpnService` may create a TUN device, the OS asks the person first, and the
// engine is a library in this process (`android_tun`). What stays identical is the shape:
// a config is built from the same parsed server and the same split-routing rules, the
// tunnel must carry a request before it is reported as connected, and the state is
// published through the same `"vpn"` event.

/// Why the platform last reported the tunnel down (an `android-vpn-state` event with
/// `running: false`). A connect that is still waiting for the engine reads it and stops
/// waiting instead of burning its whole budget.
#[cfg(target_os = "android")]
static ANDROID_REFUSAL: Mutex<Option<String>> = Mutex::new(None);

/// The server a connect asked the platform for. The consent dialog can outlive the command
/// that raised it, so the state subscriber commits this connect when the OS says the tunnel
/// is up, after the command has already returned.
#[cfg(target_os = "android")]
static ANDROID_PENDING: Mutex<Option<String>> = Mutex::new(None);

/// How often a waiting connect asks the platform whether the engine is up yet.
#[cfg(target_os = "android")]
const ANDROID_POLL: Duration = Duration::from_millis(100);

#[cfg(target_os = "android")]
fn clear_android_refusal() {
    *ANDROID_REFUSAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Forget the connect the platform was asked for: after a deliberate disconnect or a
/// refusal, a late "running" event must not resurrect a tunnel nobody wants.
#[cfg(target_os = "android")]
fn clear_android_pending() {
    *ANDROID_PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

#[cfg(target_os = "android")]
fn android_refusal() -> Option<String> {
    ANDROID_REFUSAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

#[cfg(target_os = "android")]
fn remember_android_refusal(reason: String) {
    *ANDROID_REFUSAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason);
}

/// The user-facing meaning of a platform state reason (`UniDtkVpnService.publishState` and
/// `UniDtkBridge.onVpnConsentResult`).
#[cfg(target_os = "android")]
fn android_state_message(reason: &str) -> String {
    match reason {
        "" => "the system did not grant VPN access".into(),
        "consent-missing" => {
            "the system did not grant VPN access: accept the VPN dialog to use the tunnel".into()
        }
        "revoked" => "the system revoked the VPN connection".into(),
        "tun-failed" => "Android could not create the TUN device".into(),
        "core-failed" => "the VPN engine did not start (see the module log)".into(),
        other => format!("the VPN stopped ({other})"),
    }
}

/// Brings the tunnel up through the platform. The long waits live off the UI thread: the
/// UI door runs `vpn_connect` as a `long` command (`r[ipc.long-commands-off-thread]`).
#[cfg(target_os = "android")]
fn bring_up(
    server: &VpnServer,
    epoch: u64,
    deadline: Instant,
    _allow_adopt: bool,
) -> Result<BringUpResult, String> {
    ensure_binaries_present()?;
    let superseded = || CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch;
    // A core this bring-up started is stopped again before it reports anything: the
    // disconnect that superseded it may have run its own stop before the start.
    let abandon = |message: &str| -> String {
        unidtk_api::log(format!("vpn: {message}; stopping the tunnel this connect started"));
        let _ = android_tun::stop_tunnel();
        let _ = wait_until_stopped(Duration::from_secs(5), None);
        message.to_string()
    };
    unidtk_api::log(format!(
        "vpn: bring_up tag={} engine={} (Android VpnService)",
        server.tag,
        android_tun::CORE_LIB_FILE
    ));

    // Baseline egress reading, in parallel with the start: it is evidence for
    // `ip_unverified`, never a gate.
    let pre_ip_handle = std::thread::spawn(|| {
        let result = fetch_public_ip_direct();
        match &result {
            Ok(ip) => unidtk_api::log(format!("vpn: public ip [pre-connect] = {ip}")),
            Err(error) => {
                unidtk_api::log(format!("vpn: public ip [pre-connect] lookup failed: {error}"))
            }
        }
        result
    });

    // A tunnel from a previous session may still be up (the service outlives a dropped
    // UI): stop it, or the new config would be handed to an engine that is already busy.
    // The proxy hostname cannot be resolved through the tunnel it opens, and the
    // teardown below can take seconds: look it up while that runs.
    let dial_lookup = begin_dial_resolution(&server.host);

    if android_tun::is_running() || android_tun::engine_reports_running() {
        unidtk_api::log("vpn: a tunnel is already up; stopping it before this connect");
        let _ = android_tun::stop_tunnel();
        if !wait_until_stopped(Duration::from_secs(10), None) {
            return Err("the previous tunnel did not shut down in time; try again".into());
        }
    }

    let dial = finish_dial_resolution(dial_lookup)?;
    let config = build_singbox_config(server, &dial, android_tun::TUN_ADDRESS_CIDR);
    let body = serde_json::to_string(&config)
        .map_err(|error| format!("serialize the VPN config failed: {error}"))?;
    // Kept for diagnostics only: a wrong config surfaces as the engine's own error text.
    if let Err(error) = std::fs::write(singbox_config_path(), &body) {
        unidtk_api::log(format!("vpn: could not keep the config for diagnosis: {error}"));
    }
    if superseded() {
        return Err("VPN was disconnected while connecting".into());
    }

    *ANDROID_PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(server.key.clone());
    let log_path = singbox_log_path();
    let log_offset = snapshot_log_offset(&log_path);
    clear_android_refusal();
    let consent_pending = match android_tun::start_tunnel(&body) {
        Ok(android_tun::StartOutcome::Started) => false,
        Ok(android_tun::StartOutcome::ConsentRequired) => {
            unidtk_api::log("vpn: the system consent dialog is up; waiting for it to be answered");
            true
        }
        Err(error) => {
            let _ = abandon("the platform refused to start the tunnel");
            return Err(error);
        }
    };

    // The engine answers once its inbounds are up: the socks port opening is the proof
    // that `unidtk_vpn_start` got past `box.Start()`.
    let mut ready = false;
    let mut refusal = None;
    while Instant::now() < deadline {
        if superseded() {
            return Err(abandon("VPN was disconnected while connecting"));
        }
        if let Some(reason) = android_refusal() {
            refusal = Some(reason);
            break;
        }
        if android_tun::engine_reports_running() && port_is_open(SOCKS_PORT) {
            ready = true;
            break;
        }
        std::thread::sleep(ANDROID_POLL);
    }

    if let Some(reason) = refusal {
        unidtk_api::log(format!("vpn: the platform refused the tunnel: {reason}"));
        clear_android_pending();
        return Err(reason);
    }
    if !ready {
        let _ = log_singbox_delta("singbox", &log_path, log_offset, 40);
        if consent_pending {
            // The dialog is still up. The service starts this very config the moment it is
            // answered and `android_tunnel_up` commits it then, so the service is left
            // alone here: stopping it would kill the start this connect just asked for.
            return Err("the system is still waiting for the VPN permission; accept the dialog \
                        and the tunnel will connect by itself"
                .into());
        }
        let _ = android_tun::stop_tunnel();
        return Err("the VPN engine did not come up in time (see the module log)".to_string());
    }
    unidtk_api::log("vpn: the Android engine opened its socks port; probing the tunnel");

    let now = Instant::now();
    let probe_deadline = deadline.max(now + PROBE_MIN_WINDOW).min(now + PROBE_BUDGET);
    let latency_ms = match probe_vpn_transport(probe_deadline) {
        Ok(latency_ms) => {
            unidtk_api::log(format!("vpn: proxy probe OK latency={latency_ms}ms"));
            latency_ms
        }
        Err(error) => {
            unidtk_api::log(format!("vpn: proxy probe failed: {error}"));
            let _ = log_singbox_delta("singbox", &log_path, log_offset, 20);
            return Err(abandon(&format!("the server carries no traffic: {error}")));
        }
    };
    if superseded() {
        return Err(abandon("VPN was disconnected while connecting"));
    }
    spawn_network_snapshot("connected");
    unidtk_api::log("vpn: bring_up connected OK");
    Ok(BringUpResult {
        latency_ms: Some(latency_ms),
        pre_ip_handle: Some(pre_ip_handle),
        adopted: false,
    })
}

/// The OS says the tunnel is up. During a live connect the reserved one owns the commit;
/// after the consent dialog outlived that command, this is the commit.
#[cfg(target_os = "android")]
fn android_tunnel_up(runtime: &VpnRuntime) {
    let inner_handle = Arc::clone(&runtime.inner);
    clear_android_refusal();
    let pending = ANDROID_PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let mut inner = runtime.inner.lock().unwrap();
    if inner.connected || inner.connecting {
        return;
    }
    let Some(key) = pending else { return };
    let revision = inner.servers_revision;
    inner.connected = true;
    inner.connected_revision = revision;
    inner.selected_tag = Some(key.clone());
    inner.proxy_error = None;
    inner.ip_unverified = false;
    inner.last_error = None;
    CONNECTED.store(true, std::sync::atomic::Ordering::SeqCst);
    CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
    MANUAL_DISCONNECT.store(false, std::sync::atomic::Ordering::SeqCst);
    drop(inner);
    publish_vpn_state();
    // Off the emit thread (the service's own main thread): one redb write and one
    // measurement through the live tunnel.
    std::thread::spawn(move || {
        let latency = probe_proxy_get(SOCKS_PORT, SERVER_CHECK_BUDGET).ok();
        if let Ok(settings_store) = store() {
            if let Err(error) = settings_store.remember_connected(revision, key) {
                unidtk_api::log(format!("vpn: could not remember connected server: {error}"));
            }
        }
        if let Ok(mut inner) = inner_handle.lock() {
            if inner.connected {
                inner.proxy_latency_ms = latency;
            }
        }
    });
}

/// The OS says the tunnel is down: refused, revoked, or torn down underneath us.
#[cfg(target_os = "android")]
fn android_tunnel_down(runtime: &VpnRuntime, reason: &str) {
    // Our own teardown is not a refusal: `disconnect()` has already cleared the state.
    if reason != "stop-request" {
        remember_android_refusal(android_state_message(reason));
    }
    let mut inner = runtime.inner.lock().unwrap();
    let was_live = inner.connected || inner.connecting;
    inner.connected = false;
    inner.connecting = false;
    inner.proxy_latency_ms = None;
    inner.proxy_error = None;
    inner.ip_unverified = false;
    if was_live && reason != "stop-request" {
        inner.last_error = Some(android_state_message(reason));
    }
    drop(inner);
    CONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
    CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
    if was_live {
        unidtk_api::log(format!("vpn: the platform reports the tunnel down ({reason})"));
        publish_vpn_state();
    }
}

/// Subscribes to the platform's tunnel state once, from `VpnModule::init`, so consent
/// granted late, a refusal and an OS revoke all reach the UI without polling.
#[cfg(target_os = "android")]
fn subscribe_android_state(runtime: VpnRuntime) {
    unidtk_api::subscribe("android-vpn-state", move |payload| {
        let running = payload
            .get("running")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let reason = payload.get("reason").and_then(|value| value.as_str()).unwrap_or("");
        if running {
            android_tunnel_up(&runtime);
        } else {
            android_tunnel_down(&runtime, reason);
        }
    });
}


// ─── Per-server ping (parallel, unelevated) ───
//
// Testing a server does NOT need the TUN (and therefore no admin): a plain
// sing-box with only SOCKS inbounds is unprivileged, so we spawn a throwaway
// copy directly (no scheduled task), route one HTTP request through each SOCKS
// proxy, measure the round-trip, and kill it. Done for every server in
// parallel so the user can see which servers actually carry traffic and jump
// straight to a live one instead of blindly toggling through dead entries.

#[derive(Clone, Serialize)]
pub struct VpnPingResult {
    pub key: String,
    pub tag: String,
    #[serde(rename = "latencyMs")]
    pub latency_ms: Option<u32>,
    pub ok: bool,
    pub error: Option<String>,
}

#[cfg(not(target_os = "android"))]
fn ping_dir() -> std::path::PathBuf {
    let dir = data_dir().join("ping");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(not(target_os = "android"))]
fn port_is_available(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

#[cfg(not(target_os = "android"))]
fn find_free_port_range(count: usize) -> u16 {
    for base in (24000..50000).step_by(count + 10) {
        let mut all_free = true;
        for p in base..(base + count as u16) {
            if !port_is_available(p) {
                all_free = false;
                break;
            }
        }
        if all_free {
            return base;
        }
    }
    24000
}

/// One throwaway sing-box with N SOCKS inbounds, each routed to its own server
/// outbound via `route.rules` — so every server is dialed through its own
/// inbound and probed in parallel.
#[cfg(not(target_os = "android"))]
fn build_multi_ping_config(
    servers: &[VpnServer],
    start_port: u16,
    dials: &std::collections::HashMap<String, Result<String, String>>,
) -> serde_json::Value {
    let mut inbounds = Vec::new();
    let mut outbounds = Vec::new();
    let mut rules = Vec::new();

    for (i, server) in servers.iter().enumerate() {
        let port = start_port + i as u16;
        let in_tag = format!("in_{i}");
        let out_tag = format!("out_{i}");

        inbounds.push(json!({
            "type": "socks",
            "tag": in_tag,
            "listen": "127.0.0.1",
            "listen_port": port
        }));

        // Same literal as a connect uses: the throwaway config has no DNS block,
        // so a hostname here would be resolved by the system and could disagree
        // with what the real tunnel dials.
        let dial = match dials.get(&server.host) {
            Some(Ok(literal)) => literal.as_str(),
            _ => server.host.as_str(),
        };
        outbounds.push(build_singbox_outbound(server, &out_tag, dial));

        rules.push(json!({
            "inbound": [in_tag],
            "outbound": out_tag
        }));
    }

    outbounds.push(json!({ "type": "direct", "tag": "direct" }));

    json!({
        "log": { "level": "error" },
        "inbounds": inbounds,
        "outbounds": outbounds,
        "route": {
            "rules": rules,
            "final": "direct"
        }
    })
}

/// One server's whole check, every endpoint included. Endpoints used to get 3.5 s to
/// connect plus 3.5 s to read each, six in a row, so a dead server cost ~20 s and the
/// whole check outlived the host's wait (the picker stayed empty).
const SERVER_CHECK_BUDGET: Duration = Duration::from_secs(5);

/// The endpoint request's own share of `budget` left at `now`: none once less than a
/// useful slice remains.
fn endpoint_timeout(deadline: Instant, now: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|left| *left >= Duration::from_millis(200))
}

fn probe_proxy_get(port: u16, budget: Duration) -> Result<u32, String> {
    let proxy = ureq::Proxy::new(format!("socks5://127.0.0.1:{port}"))
        .map_err(|e| format!("proxy config error: {e}"))?;

    // Multiple endpoints to maximize success rate across different server configs.
    // Some servers block certain endpoints, so we try several in sequence, within one
    // budget for the server.
    let endpoints = [
        "http://www.gstatic.com/generate_204",
        "http://cp.cloudflare.com/generate_204",
        "http://connectivitycheck.gstatic.com/generate_204",
        "http://www.msftconnecttest.com/connecttest.txt",
        "http://detectportal.firefox.com/canonical.html",
        "http://captive.apple.com/hotspot-detect.html",
    ];

    let deadline = Instant::now() + budget;
    let mut last_error = String::new();
    for url in endpoints {
        let req_start = Instant::now();
        let Some(timeout) = endpoint_timeout(deadline, req_start) else {
            last_error = format!("no answer within {} s ({last_error})", budget.as_secs());
            break;
        };
        // ureq bounds the SOCKS handshake by the agent's `timeout_connect` (30 s unless
        // set), not by the request's `.timeout()`: an agent per endpoint carries what is
        // left of the budget into the handshake, where a dead server's probe waits.
        let agent = ureq::AgentBuilder::new().proxy(proxy.clone()).timeout_connect(timeout).build();
        match agent
            .get(url)
            .timeout(timeout)
            .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
            .call()
        {
            Ok(resp) => {
                let status = resp.status();
                // Any 2xx/3xx response (including 204) means bytes flowed end-to-end
                if status == 204 || status == 200 || (200..400).contains(&status) {
                    let elapsed = req_start.elapsed().as_millis();
                    return Ok(elapsed.min(u32::MAX as u128) as u32);
                }
                last_error = format!("http {status} from {url}");
            }
            Err(ureq::Error::Status(status, _)) => {
                // Even an error status (4xx/5xx) proves the tunnel works
                if status == 204 || status == 200 || (200..400).contains(&status) {
                    let elapsed = req_start.elapsed().as_millis();
                    return Ok(elapsed.min(u32::MAX as u128) as u32);
                }
                // Server responded with non-2xx/3xx — tunnel works but endpoint blocked
                // Still counts as success since we got a response
                let elapsed = req_start.elapsed().as_millis();
                return Ok(elapsed.min(u32::MAX as u128) as u32);
            }
            Err(e) => {
                last_error = format!("{e} at {url}");
            }
        }
    }

    Err(format!("probe via proxy GET failed: {last_error}"))
}

static PING_IN_PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Puts a child the kernel itself starts (the server check's sing-box) into a job that
/// closes with the kernel: its `Drop` guard does not run when the process is killed or
/// exits, and an orphaned core kept its ports and ~70 MB until the next stop's sweep.
#[cfg(not(target_os = "android"))]
#[cfg(windows)]
fn dies_with_kernel(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    // The job's handle stays open for the life of the process; the OS closes it on exit.
    static JOB: std::sync::OnceLock<Option<isize>> = std::sync::OnceLock::new();
    let job = JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).ok()?;
        let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limit as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .ok()?;
        Some(job.0 as isize)
    });
    if let Some(job) = job {
        if let Err(error) = unsafe { AssignProcessToJobObject(HANDLE(*job as _), HANDLE(child.as_raw_handle())) } {
            unidtk_api::log(format!("vpn: the check's core is not tied to the kernel: {error}"));
        }
    }
}

#[cfg(not(target_os = "android"))]
pub fn ping_all(
    runtime: &VpnRuntime,
    subscription_revision: Option<u64>,
) -> Result<Vec<VpnPingResult>, String> {
    if PING_IN_PROGRESS
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return Err("ping_all is already in progress".into());
    }
    struct PingGuard;
    impl Drop for PingGuard {
        fn drop(&mut self) {
            PING_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _guard = PingGuard;

    let settings_store = store()?;
    let snapshot = settings_store.snapshot(subscription_revision)?;
    ensure_servers(runtime, settings_store, &snapshot)?;
    let (servers, no_servers, revision) = {
        let inner = runtime.inner.lock().unwrap();
        (inner.servers.clone(), inner.no_servers(), snapshot.revision)
    };
    // A stop now would kill this check's sing-box with the tunnel's (the helper sweeps
    // every bundled core), so the check waits its turn with connects and disconnects.
    let _lifecycle = lifecycle();
    if servers.is_empty() {
        return Err(no_servers);
    }
    ensure_binaries_present()?;
    unidtk_api::log(format!("vpn: ping_all start (via proxy GET), {} servers", servers.len()));

    let base_port = find_free_port_range(servers.len());
    let dials = resolve_dials(&servers);
    let cfg = build_multi_ping_config(&servers, base_port, &dials);
    let cfg_path = ping_dir().join(format!("singbox_ping_{base_port}.json"));
    if let Err(e) = std::fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap_or_default()) {
        return Err(format!("write multi ping config failed: {e}"));
    }

    let child = match Command::new(singbox_exe())
        .args(["run", "-c"])
        .arg(&cfg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .no_console()
        .spawn()
    {
        Ok(child) => {
            dies_with_kernel(&child);
            child
        }
        Err(e) => {
            let _ = std::fs::remove_file(&cfg_path);
            return Err(format!("spawn sing-box for ping failed: {e}"));
        }
    };

    // RAII: the temp process and its config must die even if a probe panics.
    struct PingChildGuard {
        child: Option<std::process::Child>,
        cfg_path: std::path::PathBuf,
    }
    impl Drop for PingChildGuard {
        fn drop(&mut self) {
            if let Some(child) = self.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let _ = std::fs::remove_file(&self.cfg_path);
        }
    }
    let mut guard = PingChildGuard {
        child: Some(child),
        cfg_path: cfg_path.clone(),
    };

    // Wait briefly for inbounds to initialize; bail immediately if sing-box exits
    // (e.g., rejected config) and run `check` only on that error path.
    for _ in 0..60 {
        if let Some(child) = guard.child.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                validate_singbox_config(&cfg_path)?;
                return Err("sing-box exited before binding ping inbounds".into());
            }
        }
        let any_open = (0..servers.len()).any(|i| port_is_open(base_port + i as u16));
        if any_open {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let results: Mutex<Vec<Option<VpnPingResult>>> = Mutex::new(vec![None; servers.len()]);

    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let next = AtomicUsize::new(0);
        let concurrency = servers.len().clamp(1, 32);

        unidtk_api::log(format!(
            "vpn: starting parallel probes for {ports} servers (concurrency={concurrency})",
            ports = servers.len()
        ));

        std::thread::scope(|scope| {
            for _ in 0..concurrency {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    if i >= servers.len() {
                        break;
                    }
                    let port = base_port + i as u16;
                    // A server whose name cannot be dialled is not probed: its reason is
                    // the answer, and probing it only burned the budget.
                    let unreachable = match dials.get(&servers[i].host) {
                        Some(Err(reason)) => Some(reason.clone()),
                        _ => None,
                    };
                    let mut r = None;
                    if unreachable.is_none() && port_is_open(port) {
                        if let Ok(latency_ms) = probe_proxy_get(port, SERVER_CHECK_BUDGET) {
                            r = Some(VpnPingResult {
                                key: servers[i].key.clone(), tag: servers[i].tag.clone(),
                                latency_ms: Some(latency_ms),
                                ok: true,
                                error: None,
                            });
                        }
                    }
                    // If proxy probe failed or port was not open, report real failure (no fake TCP ping)
                    if r.is_none() {
                        r = Some(VpnPingResult {
                            key: servers[i].key.clone(), tag: servers[i].tag.clone(),
                            latency_ms: None,
                            ok: false,
                            error: Some(unreachable.unwrap_or_else(|| "Proxy probe failed".to_string())),
                        });
                    }
                    if let Some(ref res) = r {
                        unidtk_api::log(format!(
                            "vpn: ping {} -> ok={} latency={:?}",
                            servers[i].tag, res.ok, res.latency_ms
                        ));
                    }
                    results.lock().unwrap()[i] = r;
                });
            }
        });
    }

    drop(guard);

    let out: Vec<VpnPingResult> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            r.unwrap_or_else(|| VpnPingResult {
                key: servers[i].key.clone(), tag: servers[i].tag.clone(),
                latency_ms: None,
                ok: false,
                error: Some("probe aborted".into()),
            })
        })
        .collect();

    let ok_count = out.iter().filter(|r| r.ok).count();
    let fail_count = out.len() - ok_count;
    unidtk_api::log(format!(
        "vpn: ping_all done — {} ok, {} failed out of {} total",
        ok_count, fail_count, out.len()
    ));
    for r in &out {
        if !r.ok {
            unidtk_api::log(format!(
                "vpn:   FAILED {} — {}",
                r.tag,
                r.error.as_deref().unwrap_or("unknown")
            ));
        }
    }
    settings_store.with_current_subscription(revision, || Ok(out))
}


/// A bounded TCP handshake to a server's own endpoint.
///
/// On Android a second engine cannot be started to measure one server (the platform grants
/// exactly one device, and starting another would tear the live tunnel down), so the honest
/// measurement available for the other rows is reaching the endpoint. It says the server is
/// alive and how far away it is, not that it carries traffic; the connected server is probed
/// through the live SOCKS port instead, which does measure the tunnel.
#[cfg(target_os = "android")]
fn tcp_handshake(dial: &str, port: u16) -> Result<u32, String> {
    use std::net::{IpAddr, SocketAddr, TcpStream};
    let address: IpAddr = dial
        .parse()
        .map_err(|_| format!("'{dial}' is not an address"))?;
    let started = Instant::now();
    TcpStream::connect_timeout(&SocketAddr::new(address, port), SERVER_CHECK_BUDGET)
        .map(|_| started.elapsed().as_millis().min(u32::MAX as u128) as u32)
        .map_err(|error| format!("endpoint unreachable: {error}"))
}

/// The server check on Android. It takes the same guard, the same subscriptions and the
/// same rows as the desktop one; what differs is only how a row is measured.
#[cfg(target_os = "android")]
pub fn ping_all(
    runtime: &VpnRuntime,
    subscription_revision: Option<u64>,
) -> Result<Vec<VpnPingResult>, String> {
    if PING_IN_PROGRESS
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return Err("ping_all is already in progress".into());
    }
    struct PingGuard;
    impl Drop for PingGuard {
        fn drop(&mut self) {
            PING_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _guard = PingGuard;

    let settings_store = store()?;
    let snapshot = settings_store.snapshot(subscription_revision)?;
    ensure_servers(runtime, settings_store, &snapshot)?;
    let (servers, no_servers) = {
        let inner = runtime.inner.lock().unwrap();
        (inner.servers.clone(), inner.no_servers())
    };
    if servers.is_empty() {
        return Err(no_servers);
    }
    // The live tunnel is the only one this platform grants: the server under it is measured
    // through its SOCKS port, every other row by its endpoint.
    let through_tunnel = {
        let inner = runtime.inner.lock().unwrap();
        inner
            .connected
            .then(|| inner.selected_tag.clone())
            .flatten()
            .filter(|_| port_is_open(SOCKS_PORT))
    };
    unidtk_api::log(format!(
        "vpn: ping_all start (Android), {} servers, tunnel_up={}",
        servers.len(),
        through_tunnel.is_some()
    ));

    let dials = resolve_dials(&servers);
    let results: Mutex<Vec<Option<VpnPingResult>>> = Mutex::new(vec![None; servers.len()]);

    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let next = AtomicUsize::new(0);
        let concurrency = servers.len().clamp(1, 32);
        std::thread::scope(|scope| {
            for _ in 0..concurrency {
                scope.spawn(|| loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= servers.len() {
                        break;
                    }
                    let server = &servers[index];
                    let measured = match dials.get(&server.host) {
                        Some(Err(reason)) => Err(reason.clone()),
                        Some(Ok(_)) if through_tunnel.as_deref() == Some(server.key.as_str()) => {
                            probe_proxy_get(SOCKS_PORT, SERVER_CHECK_BUDGET)
                        }
                        Some(Ok(dial)) => tcp_handshake(dial, server.port),
                        None => Err("the server has no address".into()),
                    };
                    let result = match measured {
                        Ok(latency_ms) => VpnPingResult {
                            key: server.key.clone(),
                            tag: server.tag.clone(),
                            latency_ms: Some(latency_ms),
                            ok: true,
                            error: None,
                        },
                        Err(error) => VpnPingResult {
                            key: server.key.clone(),
                            tag: server.tag.clone(),
                            latency_ms: None,
                            ok: false,
                            error: Some(error),
                        },
                    };
                    unidtk_api::log(format!(
                        "vpn: ping {} -> ok={} latency={:?}",
                        server.tag, result.ok, result.latency_ms
                    ));
                    results.lock().unwrap()[index] = Some(result);
                });
            }
        });
    }

    let out: Vec<VpnPingResult> = results
        .into_inner()
        .unwrap()
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            row.unwrap_or_else(|| VpnPingResult {
                key: servers[index].key.clone(),
                tag: servers[index].tag.clone(),
                latency_ms: None,
                ok: false,
                error: Some("probe aborted".into()),
            })
        })
        .collect();
    let ok_count = out.iter().filter(|row| row.ok).count();
    unidtk_api::log(format!(
        "vpn: ping_all done: {ok_count} ok, {} failed out of {}",
        out.len() - ok_count,
        out.len()
    ));
    settings_store.with_current_subscription(snapshot.revision, || Ok(out))
}

// ─── Public API used by Tauri commands ───

/// One subscription in the lists: its provider's words, and a transport failure if it
/// had one. Its servers carry its id in `group`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Group {
    pub id: String,
    pub host: String,
    pub title: Option<String>,
    pub refusal: Option<String>,
    pub comments: Vec<String>,
    /// A transport failure, cut back to the host; the subscription's cached servers, if
    /// any, stay listed.
    pub error: Option<String>,
}

/// The lists as the panel draws them: each subscription with its notes and its servers.
fn groups_view(inner: &RuntimeInner) -> serde_json::Value {
    let groups: Vec<serde_json::Value> = inner
        .groups
        .iter()
        .map(|group| {
            let servers: Vec<ServerView> = inner.servers.iter().filter(|s| s.group == group.id).map(ServerView::from).collect();
            json!({
                "id": group.id, "host": group.host, "title": group.title, "refusal": group.refusal,
                "comments": group.comments, "error": group.error, "servers": servers,
            })
        })
        .collect();
    json!({ "groups": groups, "servers_generation": inner.servers_generation })
}

pub fn list_servers(runtime: &VpnRuntime, subscription_revision: Option<u64>) -> Result<serde_json::Value, String> {
    let settings_store = store()?;
    let snapshot = settings_store.snapshot(subscription_revision)?;
    ensure_servers(runtime, settings_store, &snapshot)?;
    let inner = runtime.inner.lock().unwrap();
    settings_store.with_current_subscription(snapshot.revision, || Ok(groups_view(&inner)))
}

pub fn refresh_servers(runtime: &VpnRuntime) -> Result<serde_json::Value, String> {
    let settings_store = store()?;
    let snapshot = settings_store.snapshot(None)?;
    runtime.inner.lock().unwrap().use_subscription(snapshot.revision);
    fetch_into(runtime, settings_store, &snapshot, true)?;
    Ok(groups_view(&runtime.inner.lock().unwrap()))
}

/// The subscriptions as the settings pane shows them, without fetching: per provider its
/// words, its server count, and the device id this machine sends it (so the person can find
/// this device in the provider's list). No address.
fn groups_status(runtime: &VpnRuntime) -> serde_json::Value {
    let snapshot = store().and_then(|store| store.snapshot(None)).ok();
    let inner = runtime.inner.lock().unwrap();
    let current = snapshot.as_ref().is_some_and(|snapshot| snapshot.revision == inner.servers_revision);
    let groups: Vec<serde_json::Value> = snapshot
        .iter()
        .flat_map(|snapshot| snapshot.subscriptions.iter())
        .map(|sub| {
            let host = subscription::provider_host(&sub.url);
            let group = inner.groups.iter().find(|g| current && g.id == sub.id);
            json!({
                "id": sub.id,
                "host": host,
                "title": group.and_then(|g| g.title.clone()),
                "refusal": group.and_then(|g| g.refusal.clone()),
                "error": group.and_then(|g| g.error.clone()),
                "fetched": group.is_some(),
                "servers": inner.servers.iter().filter(|s| current && s.group == sub.id).count(),
                "device_id": (!subscription::is_resolver_link(&sub.url)).then(|| hwid::id_for(&host)),
            })
        })
        .collect();
    json!({ "subscription_revision": snapshot.as_ref().map(|s| s.revision), "groups": groups })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheResolution {
    Ready { spawn_bg_refresh: bool },
    NeedBlockingFetch,
}

fn try_populate_from_cache(
    runtime: &VpnRuntime,
    settings_store: &SettingsStore,
    snapshot: &Snapshot,
    requested_tag: Option<&str>,
) -> CacheResolution {
    let requested = requested_tag.filter(|t| !t.is_empty());
    let tag_covered = |servers: &[VpnServer]| requested.is_none_or(|t| servers.iter().any(|s| s.key == t));

    {
        let mut inner = runtime.inner.lock().unwrap();
        inner.use_subscription(snapshot.revision);
        if inner.fetched {
            return CacheResolution::Ready { spawn_bg_refresh: false };
        }
        if !inner.servers.is_empty() {
            if tag_covered(&inner.servers) {
                let spawn_bg_refresh = inner.bg_refresh_revision != Some(snapshot.revision);
                if spawn_bg_refresh {
                    inner.bg_refresh_revision = Some(snapshot.revision);
                }
                return CacheResolution::Ready { spawn_bg_refresh };
            }
            return CacheResolution::NeedBlockingFetch;
        }
    }

    if snapshot.subscriptions.is_empty() {
        return CacheResolution::NeedBlockingFetch;
    }

    let mut cached_servers = Vec::new();
    let mut cached_groups = Vec::with_capacity(snapshot.subscriptions.len());
    for sub in &snapshot.subscriptions {
        let cached = settings_store.load_servers_cache(&sub.id);
        if !cached.is_empty() {
            cached_servers.extend(cached);
            cached_groups.push(Group {
                id: sub.id.clone(),
                host: subscription::provider_host(&sub.url),
                ..Group::default()
            });
        }
    }
    if cached_servers.is_empty() {
        return CacheResolution::NeedBlockingFetch;
    }

    let mut inner = runtime.inner.lock().unwrap();
    inner.use_subscription(snapshot.revision);
    if inner.fetched {
        return CacheResolution::Ready { spawn_bg_refresh: false };
    }
    if inner.servers.is_empty() {
        inner.servers_generation = inner.servers_generation.wrapping_add(1);
        inner.servers = cached_servers;
        inner.groups = cached_groups;
        inner.fetched = false;
    }
    if tag_covered(&inner.servers) {
        let spawn_bg_refresh = inner.bg_refresh_revision != Some(snapshot.revision);
        if spawn_bg_refresh {
            inner.bg_refresh_revision = Some(snapshot.revision);
        }
        CacheResolution::Ready { spawn_bg_refresh }
    } else {
        CacheResolution::NeedBlockingFetch
    }
}

fn ensure_servers_with(
    runtime: &VpnRuntime,
    settings_store: &SettingsStore,
    snapshot: &Snapshot,
    requested_tag: Option<&str>,
    spawn_bg_refresh: impl FnOnce(),
    blocking_fetch: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match try_populate_from_cache(runtime, settings_store, snapshot, requested_tag) {
        CacheResolution::Ready {
            spawn_bg_refresh: true,
        } => {
            unidtk_api::log("vpn: using cached servers; refreshing subscription in background");
            spawn_bg_refresh();
            Ok(())
        }
        CacheResolution::Ready {
            spawn_bg_refresh: false,
        } => Ok(()),
        CacheResolution::NeedBlockingFetch => blocking_fetch(),
    }
}

fn ensure_servers_for(
    runtime: &VpnRuntime,
    settings_store: &'static SettingsStore,
    snapshot: &Snapshot,
    requested_tag: Option<&str>,
) -> Result<(), String> {
    ensure_servers_with(
        runtime,
        settings_store,
        snapshot,
        requested_tag,
        || {
            let bg_runtime = runtime.clone();
            let bg_snapshot = snapshot.clone();
            std::thread::spawn(move || {
                if let Err(error) = fetch_into(&bg_runtime, settings_store, &bg_snapshot, false) {
                    unidtk_api::log(format!("vpn: background subscription refresh failed: {error}"));
                }
            });
        },
        || fetch_into(runtime, settings_store, snapshot, false),
    )
}

fn ensure_servers(
    runtime: &VpnRuntime,
    settings_store: &'static SettingsStore,
    snapshot: &Snapshot,
) -> Result<(), String> {
    ensure_servers_for(runtime, settings_store, snapshot, None)
}

/// A subscription's servers with their keys (`<subscription id>/<tag>`): two providers
/// may name a server the same.
fn keyed(servers: Vec<VpnServer>, id: &str) -> Vec<VpnServer> {
    // The picker and latency map use keys rather than array indexes. Two
    // different transports can share a label. Keep the first key stable, and
    // never take a suffix that already belongs to an actual provider label.
    let reserved: std::collections::HashSet<_> = servers.iter().map(|s| s.tag.clone()).collect();
    let mut counts = std::collections::HashMap::<String, usize>::new();
    servers
        .into_iter()
        .map(|mut server| {
            let next = counts.entry(server.tag.clone()).or_default();
            *next += 1;
            if *next > 1 {
                loop {
                    let alternative = format!("{} ({})", server.tag, next);
                    if !reserved.contains(&alternative) {
                        server.tag = alternative;
                        break;
                    }
                    *next += 1;
                }
            }
            server.key = format!("{id}/{}", server.tag);
            server.group = id.to_string();
            server
        })
        .collect()
}

/// Fetches every subscription at once and publishes them for `snapshot`'s revision. The
/// network part and the cache writes hold neither the runtime lock nor the settings lock:
/// a status poll during a 15-second fetch answers at once. A subscription that failed on
/// the way keeps its cached servers and says why; one that answered (servers or not)
/// replaces its cache. `force` fetches even when another caller filled the lists while
/// this one waited for [`FETCH`].
fn fetch_into(runtime: &VpnRuntime, settings_store: &SettingsStore, snapshot: &Snapshot, force: bool) -> Result<(), String> {
    if snapshot.subscriptions.is_empty() {
        return Err("Нет подписок: добавьте ссылку в настройках VPN".into());
    }
    let _fetch = FETCH.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !force {
        let inner = runtime.inner.lock().unwrap();
        if inner.servers_revision == snapshot.revision && inner.fetched {
            return Ok(());
        }
    }
    let answers: Vec<(settings::Subscription, Result<subscription::Fetched, String>)> = std::thread::scope(|scope| {
        let pending: Vec<_> = snapshot
            .subscriptions
            .iter()
            .map(|sub| (sub.clone(), scope.spawn(move || subscription::fetch(&sub.url))))
            .collect();
        pending
            .into_iter()
            .map(|(sub, handle)| (sub, handle.join().unwrap_or_else(|_| Err("subscription fetch panicked".into()))))
            .collect()
    });
    let (mut servers, mut groups, mut skipped, mut answered) = (Vec::new(), Vec::new(), 0, true);
    for (sub, answer) in answers {
        let mut group = Group { id: sub.id.clone(), host: subscription::provider_host(&sub.url), ..Group::default() };
        match answer {
            Ok(subscription::Fetched { servers: fetched, notes, skipped: left_out }) => {
                let fetched = keyed(fetched, &sub.id);
                unidtk_api::log(format!(
                    "vpn: {} fetched {} servers, {} notes, {left_out} entries skipped{}",
                    group.host,
                    fetched.len(),
                    notes.comments.len(),
                    notes.refusal.as_deref().map(|refusal| format!("; provider: {refusal}")).unwrap_or_default()
                ));
                if let Err(error) = settings_store.save_servers_cache(&sub.id, &fetched) {
                    unidtk_api::log(format!("vpn: could not cache the servers of {}: {error}", group.host));
                }
                group.title = notes.title;
                group.refusal = notes.refusal;
                group.comments = notes.comments;
                skipped += left_out;
                servers.extend(fetched);
            }
            // The error is already cut back to the host (`subscription::redact_urls`).
            Err(error) => {
                answered = false;
                unidtk_api::log(format!("vpn: fetch_servers failed: {error}"));
                let cached = settings_store.load_servers_cache(&sub.id);
                if !cached.is_empty() {
                    unidtk_api::log(format!("vpn: using {} cached servers of {}", cached.len(), group.host));
                }
                group.error = Some(error);
                servers.extend(cached);
            }
        }
        groups.push(group);
    }
    settings_store.prune_caches(&snapshot.subscriptions.iter().map(|sub| sub.id.clone()).collect::<Vec<_>>());
    let mut inner = runtime.inner.lock().unwrap();
    // Publication uses the revision the fetch was for, and only while it is still the
    // current one (the guard refuses a fetch a newer list of subscriptions replaced).
    settings_store.with_current_subscription(snapshot.revision, || {
        inner.use_subscription(snapshot.revision);
        let failed = (servers.is_empty() && groups.iter().all(|g| g.error.is_some()))
            .then(|| groups.iter().find_map(|g| g.error.clone()))
            .flatten();
        if failed.is_none() {
            inner.servers_generation = inner.servers_generation.wrapping_add(1);
        }
        inner.servers = servers;
        inner.groups = groups;
        inner.skipped_servers = skipped;
        inner.fetched = answered;
        match failed {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

pub fn status(runtime: &VpnRuntime) -> VpnStatus {
    // Lightweight watchdog: if we think we're connected but the local SOCKS
    // port has closed, sing-box died under us — flip the cached flag so
    // the UI doesn't sit on a stale "On". A `connect_timeout` to localhost is
    // cheap (instant when the port is up; only the dead case costs the 200 ms
    // in `port_is_open`). We deliberately still do NOT shell out to
    // `schtasks`/`netsh` here — that process-spawn was the original source of
    // polling jank.
    let mut inner = runtime.inner.lock().unwrap();
    if inner.connected && !inner.connecting && !port_is_open(SOCKS_PORT) {
        unidtk_api::log("vpn: watchdog detected proxy port closed while connected");
        inner.connected = false;
        CONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
        CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
        inner.proxy_latency_ms = None;
        inner.proxy_error = None;
        inner.ip_unverified = false;
        if inner.last_error.is_none() {
            inner.last_error = Some("VPN stopped unexpectedly (proxy port closed)".into());
        }
        // Drop the lock before publishing: telegram subscribes to the `vpn`
        // event via the contract, and its handler may lock its own mutex.
        drop(inner);
        publish_vpn_state();
        // A core that died can leave its TUN adapter and strict-route filters
        // behind: the UI says Off while the network stays cut. Clean up through
        // the elevated stop, unless a new connect has started in the meantime.
        let runtime_for_cleanup = runtime.clone();
        std::thread::spawn(move || {
            let _lifecycle = lifecycle();
            let busy = {
                let inner = runtime_for_cleanup.inner.lock().unwrap();
                inner.connecting || inner.connected
            };
            if busy {
                return;
            }
            let nonce = perform_stop();
            if !wait_until_stopped(Duration::from_secs(10), nonce.as_deref()) {
                unidtk_api::log("vpn: cleanup after a crashed core did not finish");
            }
        });
        inner = runtime.inner.lock().unwrap();
    }
    // NOTE (proxy health mid-session): this watchdog only checks the local
    // SOCKS port. It does NOT re-run `probe_vpn_transport()` or any commercial-
    // proxy reachability check. `proxy_error` / `proxy_latency_ms` are set once
    // at connect time and stay stale for the rest of the session. A degraded
    // commercial outbound can therefore blackhole non-.ru TUN traffic while
    // the UI still shows connected. Re-probing here is intentionally not done:
    // status() is polled every ~3s from the frontend and a full HTTP probe can
    // take multiple seconds — that would reintroduce UI jank. A future
    // background, rate-limited health probe could refresh `proxy_error`
    // without auto-disconnecting (same surface-don't-kill philosophy as
    // `ip_unverified`).
    let settings = store().and_then(|store| store.snapshot(None)).ok();
    let subscription_revision = settings.as_ref().map(|snapshot| snapshot.revision);
    VpnStatus {
        connected: inner.connected,
        connecting: inner.connecting,
        selected_tag: inner.selected_tag.clone(),
        selected_name: inner
            .selected_tag
            .as_deref()
            .and_then(|key| inner.servers.iter().find(|s| s.key == key))
            .map(|s| s.tag.clone()),
        proxy_latency_ms: inner.proxy_latency_ms,
        proxy_error: inner.proxy_error.clone(),
        ip_unverified: inner.ip_unverified,
        error: inner.last_error.clone(),
        auto_connect: auto_connect_on(),
        subscription_revision,
        servers_generation: inner.servers_generation,
        skipped_servers: if subscription_revision == Some(inner.servers_revision) {
            inner.skipped_servers
        } else {
            0
        },
    }
}

pub fn connect(
    runtime: &VpnRuntime,
    tag: Option<String>,
    subscription_revision: Option<u64>,
) -> Result<(), String> {
    connect_internal(runtime, tag, subscription_revision, false)
}

fn connect_internal(
    runtime: &VpnRuntime,
    tag: Option<String>,
    subscription_revision: Option<u64>,
    allow_adopt: bool,
) -> Result<(), String> {
    // Hold the lock only long enough to reserve the "connecting" state and
    // snapshot the chosen server; the actual bring-up (tens of seconds of
    // port/TUN waits) then runs unlocked so status polling stays responsive.
    // Snapshot CONNECT_EPOCH so we can detect a concurrent disconnect/shutdown
    // that ran while bring_up was unlocked.
    let settings_store = store()?;
    let already_connecting = || -> Result<(), String> {
        unidtk_api::log("vpn: connect ignored: already connecting");
        Err("VPN connection is already in progress".into())
    };
    if runtime.inner.lock().unwrap().connecting {
        return already_connecting();
    }
    // Populate cached servers immediately when available (spawning background refresh)
    // and only block on HTTP if cache is empty or explicit `tag` is absent from cache.
    let snapshot = settings_store.snapshot(subscription_revision)?;
    ensure_servers_for(runtime, settings_store, &snapshot, tag.as_deref())?;
    let (server, epoch) = {
        let mut inner = runtime.inner.lock().unwrap();
        if inner.connecting {
            return already_connecting();
        }
        let Some((server, epoch)) = inner.reserve_connect(settings_store, &snapshot, tag.as_deref())?
        else {
            return Ok(());
        };
        (server, epoch)
    };
    publish_vpn_state();

    // Held to the end: a disconnect or a server check waits for this bring-up (and its
    // cleanup below) instead of running its stop in the middle of it.
    let _lifecycle = lifecycle();
    let result = bring_up(&server, epoch, Instant::now() + CONNECT_BUDGET, allow_adopt);

    let mut inner = runtime.inner.lock().unwrap();
    if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
        // disconnect/shutdown cancelled us. Do not overwrite the winner's
        // state. If nobody else owns the VPN, stop processes we may have
        // brought up after their perform_stop. Re-check idle after dropping
        // the lock only as a best-effort gate: a new connect may have started.
        let should_cleanup = result.is_ok() && !inner.connecting && !inner.connected;
        CONNECTING.store(inner.connecting, std::sync::atomic::Ordering::SeqCst);
        unidtk_api::log(format!(
            "vpn: connect superseded (epoch changed); cleanup={should_cleanup}"
        ));
        drop(inner);
        if should_cleanup {
            let still_idle = {
                let inner = runtime.inner.lock().unwrap();
                !inner.connecting && !inner.connected
            };
            if still_idle {
                let _ = perform_stop();
            }
        }
        return match result {
            Ok(_) => Err("VPN was disconnected while connecting".into()),
            Err(e) => Err(e),
        };
    }
    inner.connecting = false;
    CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
    match result {
        Ok(outcome) => {
            inner.connected = true;
            inner.connected_revision = snapshot.revision;
            CONNECTED.store(true, std::sync::atomic::Ordering::SeqCst);
            inner.selected_tag = Some(server.key.clone());
            inner.proxy_latency_ms = outcome.latency_ms;
            inner.proxy_error = None;
            // ip_unverified stays false (set when connecting was reserved,
            // above) until the detached thread below resolves it — this
            // commit must not wait on any IP lookup.
            inner.last_error = None;
            MANUAL_DISCONNECT.store(false, std::sync::atomic::Ordering::SeqCst);
            let adopted = outcome.adopted;
            drop(inner);
            publish_vpn_state();

            // Keep the remembered tag ordered with the live selection OUTSIDE
            // `runtime.inner` so synchronous redb writes never block UI status()
            // polling; skipped on boot-core adoption because it is already saved.
            if !adopted {
                if let Err(error) =
                    settings_store.remember_connected(snapshot.revision, server.key.clone())
                {
                    unidtk_api::log(format!("vpn: could not remember connected server: {error}"));
                }
            }

            // Finish egress verification off the hot path: join the
            // already-in-flight pre-connect lookup (started near the top of
            // bring_up, so this join is normally instant) and take a fresh
            // post-connect reading, then write ip_unverified back — but only
            // if this connect is still the current one (epoch unchanged), so
            // a fast disconnect/reconnect can't have a stale result clobber a
            // newer connection's state.
            if let Some(pre_ip_handle) = outcome.pre_ip_handle {
                let inner_for_ip = Arc::clone(&runtime.inner);
                std::thread::spawn(move || {
                    let pre_ip = pre_ip_handle
                        .join()
                        .unwrap_or_else(|_| Err("pre-connect IP lookup thread panicked".into()));
                    let post_ip = fetch_public_ip_via_proxy();
                    match &post_ip {
                        Ok(ip) => unidtk_api::log(format!("vpn: public ip [post-connect] = {ip}")),
                        Err(error) => unidtk_api::log(format!(
                            "vpn: public ip [post-connect] lookup failed: {error}"
                        )),
                    }
                    let ip_unverified = match (&pre_ip, &post_ip) {
                        (Ok(pre), Ok(post)) if pre != post => {
                            unidtk_api::log(format!(
                                "vpn: public ip changed pre={pre} post={post} (egress verified)"
                            ));
                            false
                        }
                        (Ok(pre), Ok(post)) => {
                            unidtk_api::log(format!(
                                "vpn: public ip UNCHANGED pre={pre} post={post} (egress not confirmed different)"
                            ));
                            true
                        }
                        (pre, post) => {
                            unidtk_api::log(format!(
                                "vpn: public ip comparison inconclusive pre={pre:?} post={post:?}"
                            ));
                            true
                        }
                    };
                    if CONNECT_EPOCH.load(std::sync::atomic::Ordering::SeqCst) == epoch {
                        inner_for_ip.lock().unwrap().ip_unverified = ip_unverified;
                    }
                });
            }

            Ok(())
        }
        Err(e) => {
            inner.connected = false;
            CONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
            inner.last_error = Some(e.clone());
            // One owner for this failure: the journal line lives here, the panel and the
            // toast show `last_error`/`act.error`; nothing else writes it again.
            unidtk_api::log(format!("vpn: connect failed: {e}"));
            drop(inner);
            publish_vpn_state();
            Err(e)
        }
    }
}

pub fn disconnect(runtime: &VpnRuntime) {
    unidtk_api::log("vpn: disconnect requested");
    // Reset cached state first so the UI flips to Off immediately…
    {
        let mut inner = runtime.inner.lock().unwrap();
        inner.connected = false;
        inner.connecting = false;
        CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
        inner.proxy_latency_ms = None;
        inner.proxy_error = None;
        inner.ip_unverified = false;
        inner.last_error = None;
        // Invalidate any in-flight connect so its post-bring_up commit is a no-op.
        CONNECT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        MANUAL_DISCONNECT.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    CONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
    // Bring the managed Telegram VLESS tunnel back the moment VPN is down.
    publish_vpn_state();
    // Nothing of this connect may outlive it: the platform must not commit a tunnel the
    // user just dropped.
    #[cfg(target_os = "android")]
    clear_android_pending();
    // A connect still bringing its core up sees the new epoch and stops; this stop
    // runs after it, so the core it may have started cannot outlive the switch.
    let _lifecycle = lifecycle();
    // …then actually stop and VERIFY the processes are gone. A silent stop
    // failure would otherwise leave sing-box (and its strict_route WFP
    // filters) alive with the UI showing Off — i.e. "internet broken for no
    // reason". Surface that as an error instead of hiding it.
    let stop_nonce = perform_stop();
    if !wait_until_stopped(Duration::from_secs(10), stop_nonce.as_deref()) {
        unidtk_api::log("vpn: VPN did not stop cleanly; some processes may still be running");
        let mut inner = runtime.inner.lock().unwrap();
        inner.last_error =
            Some("VPN did not stop cleanly; some processes may still be running".into());
    } else {
        // Confirms the exit IP actually reverted to the ISP's — same "is it
        // really working" evidence as the pre/post-connect readings, but for
        // the teardown direction. Backgrounded so a slow request doesn't hold
        // up disconnect() returning to the UI.
        std::thread::spawn(|| log_public_ip("post-disconnect"));
    }
    unidtk_api::log("vpn: disconnect complete");
}

pub fn select_server(runtime: &VpnRuntime, tag: String) -> Result<(), String> {
    let mut inner = runtime.inner.lock().unwrap();
    store()?.update(|settings| settings.last_tag = Some(tag.clone()))?;
    if inner.connected {
        drop(inner);
        connect(runtime, Some(tag), None)
    } else if inner.connecting {
        // Supersede the in-flight connect (including a bounded pre-boot adopt wait)
        // so the user's new server choice is never silently overwritten on commit.
        CONNECT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        inner.connecting = false;
        CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
        inner.selected_tag = Some(tag.clone());
        drop(inner);
        sync_vpn_boot_manifest_at(&vpn_boot_path(), auto_connect_on(), &tag, None);
        publish_vpn_state();
        connect(runtime, Some(tag), None)
    } else {
        inner.selected_tag = Some(tag.clone());
        drop(inner);
        sync_vpn_boot_manifest_at(&vpn_boot_path(), auto_connect_on(), &tag, None);
        Ok(())
    }
}

/// Stop the VPN cores and forget the runtime state. Called on app exit: kill
/// the cores but don't touch auto-connect settings (closing the app is not the
/// same as the user opting out of the VPN). Fire-and-forget; use
/// [`shutdown_and_wait`] when the process is about to die (app quit, Windows
/// session end) and a surviving TUN would black-hole the network.
pub fn shutdown(runtime: &VpnRuntime) {
    let _ = shutdown_and_wait(runtime, Duration::ZERO);
}

/// Same as [`shutdown`], but when `budget` is non-zero also waits until the
/// elevated helper has actually killed sing-box. Ordinary exits pay nothing:
/// when no TUN/SOCKS is up the stop task is not even fired.
pub fn shutdown_and_wait(runtime: &VpnRuntime, budget: Duration) -> bool {
    unidtk_api::log("vpn: shutdown requested");
    let in_flight;
    {
        let mut inner = runtime.inner.lock().unwrap();
        // A connect that is still bringing the cores up has already asked the
        // elevated helper to start sing-box, before the SOCKS port or the TUN exist.
        in_flight = inner.connecting || inner.connected;
        inner.connected = false;
        inner.connecting = false;
        CONNECTING.store(false, std::sync::atomic::Ordering::SeqCst);
        inner.proxy_latency_ms = None;
        inner.proxy_error = None;
        inner.ip_unverified = false;
        CONNECT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    #[cfg(target_os = "android")]
    clear_android_pending();
    CONNECTED.store(false, std::sync::atomic::Ordering::SeqCst);
    publish_vpn_state();

    // Nothing is up: no task round-trip on an ordinary exit (VPN was off).
    let nothing_up = !in_flight
        && !port_is_open(SOCKS_PORT)
        && !interface_is_connected(TUN_NAME).unwrap_or(false);
    if nothing_up {
        return true;
    }

    if budget.is_zero() {
        // The main thread cannot wait for a bring-up in flight; that bring-up sees the
        // new epoch and stops its own core (`bring_up`'s `abandon`).
        let _ = perform_stop();
        return true;
    }
    let start = Instant::now();
    let _lifecycle = loop {
        match LIFECYCLE.try_lock() {
            Ok(guard) => break Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if start.elapsed() < budget / 2 => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::sync::TryLockError::WouldBlock) => break None,
        }
    };
    let stop_nonce = perform_stop();
    let stopped = wait_until_stopped(budget.saturating_sub(start.elapsed()), stop_nonce.as_deref());
    if !stopped {
        unidtk_api::log("vpn: shutdown wait timed out");
    }
    stopped
}

pub fn auto_connect_on_startup(runtime: VpnRuntime) {
    std::thread::spawn(move || {
        let settings = match load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                unidtk_api::log(format!("vpn: auto-connect could not read settings: {error}"));
                return;
            }
        };
        let subscriptions = store().and_then(|store| store.subscriptions()).map(|(_, list)| list).unwrap_or_default();
        unidtk_api::log(format!(
            "vpn: auto-connect settings enabled={} subscriptions={} default={:?} last={:?}",
            auto_connect_on(),
            subscriptions.len(),
            settings.default_tag,
            settings.last_tag
        ));
        if !auto_connect_on() {
            unidtk_api::log("vpn: auto-connect skipped, disabled by last manual disconnect");
            return;
        }
        let Some(first) = subscriptions.first() else {
            unidtk_api::log("vpn: auto-connect aborted, no subscription");
            return;
        };
        // The remembered server is passed as remembered, not requested: when its
        // subscription is gone, the connect falls back to the first server.
        let remembered = settings.last_tag.clone().filter(|t| !t.is_empty()).unwrap_or(settings.default_tag.clone());
        let waited_for = remembered.is_empty().then_some(first).or_else(|| subscription_of(&remembered, &subscriptions)).unwrap_or(first);
        MANUAL_DISCONNECT.store(false, std::sync::atomic::Ordering::SeqCst);
        // Re-checked before each step: the AUTO toggle being switched off
        // (the `auto_connect` setting) or a manual disconnect during an in-flight try must
        // both stop further retries instead of reconnecting behind the user.
        let cancelled = |when: &str| {
            if !auto_connect_on() {
                unidtk_api::log(format!("vpn: auto-connect aborted, disabled {when}"));
                return true;
            }
            if MANUAL_DISCONNECT.load(std::sync::atomic::Ordering::SeqCst) {
                unidtk_api::log(format!("vpn: auto-connect aborted, manual disconnect {when}"));
                return true;
            }
            false
        };
        // At logon the network often comes up after the app: prefer the cached target
        // VPN server's host (avoiding unnecessary DNS wait if it is already an IP literal
        // and checking for an UP non-loopback IPv4 default route instead), falling back
        // to the subscription host only when the cache is empty.
        let cached_servers: Vec<VpnServer> = store()
            .map(|s| {
                subscriptions
                    .iter()
                    .flat_map(|sub| s.load_servers_cache(&sub.id))
                    .collect()
            })
            .unwrap_or_default();
        let host = auto_connect_wait_host(&cached_servers, &remembered, &waited_for.url);
        let is_ip_literal = host.trim().parse::<std::net::IpAddr>().is_ok();
        let waited = Instant::now();
        let mut wait_step = 0usize;
        let mut logged_route_wait = false;
        const NETWORK_WAIT_BACKOFF_MS: [u64; 4] = [300, 500, 1000, 2000];
        loop {
            if any_vpn_core_running() {
                // A pre-boot core is already up: skip waiting on system DNS
                // (which may itself be blackholed if the pre-boot server IP rotated)
                // and let `connect_internal(..., allow_adopt=true)` adopt or recover.
                unidtk_api::log(
                    "vpn: auto-connect found running pre-boot VPN core; skipping DNS wait to adopt or recover",
                );
                break;
            }
            let network_ready = if is_ip_literal {
                Ok(has_ipv4_default_route())
            } else {
                resolve_ipv4(&host).map(|_| true)
            };
            match network_ready {
                Ok(true) => break,
                Ok(false) => {
                    if !logged_route_wait {
                        unidtk_api::log(format!(
                            "vpn: auto-connect waiting for IPv4 default route before connecting to {host}"
                        ));
                        logged_route_wait = true;
                    }
                }
                Err(error) => {
                    if waited.elapsed() >= AUTO_CONNECT_NETWORK_WAIT {
                        unidtk_api::log(format!(
                            "vpn: auto-connect: no network after {} s ({error}); trying anyway",
                            waited.elapsed().as_secs()
                        ));
                        break;
                    }
                }
            }
            if is_ip_literal && waited.elapsed() >= AUTO_CONNECT_NETWORK_WAIT {
                unidtk_api::log(format!(
                    "vpn: auto-connect: no IPv4 default route after {} s; trying anyway",
                    waited.elapsed().as_secs()
                ));
                break;
            }
            if cancelled("while waiting for the network") {
                return;
            }
            let pause = Duration::from_millis(
                NETWORK_WAIT_BACKOFF_MS[wait_step.min(NETWORK_WAIT_BACKOFF_MS.len() - 1)],
            );
            wait_step += 1;
            std::thread::sleep(pause);
        }
        let pauses = [1, 3, 8];
        for attempt in 1..=pauses.len() + 1 {
            if cancelled("during attempts") {
                return;
            }
            unidtk_api::log(format!("vpn: auto-connect attempt {attempt} -> {remembered:?}"));
            match connect_internal(&runtime, None, None, attempt == 1) {
                Ok(()) => {
                    unidtk_api::log("vpn: auto-connect succeeded");
                    return;
                }
                Err(e) if attempt <= pauses.len() => {
                    unidtk_api::log(format!("vpn: auto-connect attempt {attempt} failed: {e}"));
                    std::thread::sleep(Duration::from_secs(pauses[attempt - 1]));
                }
                Err(e) => {
                    unidtk_api::log(format!("vpn: auto-connect final failure: {e}"));
                    return;
                }
            }
        }
    });
}

/// How long auto-connect at logon waits for the network before its first attempt.
const AUTO_CONNECT_NETWORK_WAIT: Duration = Duration::from_secs(90);

fn auto_connect_wait_host(
    cached_servers: &[VpnServer],
    remembered: &str,
    fallback_sub_url: &str,
) -> String {
    let remembered_opt = (!remembered.is_empty()).then_some(remembered);
    if let Ok((server, _)) = pick_server(cached_servers, None, remembered_opt) {
        if !server.host.trim().is_empty() {
            return server.host;
        }
    }
    subscription_host(fallback_sub_url)
}

/// The host part of a subscription URL: what must resolve before a connect can work.
fn subscription_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    host_port.split(':').next().unwrap_or_default().to_string()
}

/// VPN module: it owns the runtime, and its commands read it from here.
pub struct VpnModule {
    runtime: VpnRuntime,
    /// Set when initialized by `udtk doctor` dry-run so `shutdown()`/`suspend()`
    /// never invoke `UniDTKVpnStop` against the live running tunnel.
    diagnostic: std::sync::atomic::AtomicBool,
}

impl VpnModule {
    pub fn new() -> Self {
        Self {
            runtime: VpnRuntime::default(),
            diagnostic: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[cfg(not(target_os = "android"))]
pub static VPN_DEPENDENCIES: &[unidtk_api::manifest::ModuleDependency] = &[
    unidtk_api::manifest::ModuleDependency {
        id: "vpn:sing-box",
        description: "Sing-Box TUN/SOCKS routing core executable",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::Executable {
            file_name: unidtk_api::paths::VPN_CORE_EXE_NAME,
            probe_args: Some(&["version"]),
        },
    },
    unidtk_api::manifest::ModuleDependency {
        id: "vpn:helper",
        description: "Elevated native GUI-subsystem helper bridge",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::Executable {
            file_name: "vpn-helper.exe",
            probe_args: None,
        },
    },
    unidtk_api::manifest::ModuleDependency {
        id: "vpn:task:singbox",
        description: "Windows Task Scheduler elevated sing-box runner",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::WindowsTask {
            task_name: "UniDTKSingbox",
            require_elevated: true,
        },
    },
    unidtk_api::manifest::ModuleDependency {
        id: "vpn:task:vpnstop",
        description: "Windows Task Scheduler elevated VPN terminator",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::WindowsTask {
            task_name: "UniDTKVpnStop",
            require_elevated: true,
        },
    },
];

/// Android: the engine is one bundled shared library, and the OS owns the tunnel, so there
/// is no executable, no elevated helper and no scheduler task to declare.
#[cfg(target_os = "android")]
pub static VPN_DEPENDENCIES: &[unidtk_api::manifest::ModuleDependency] = &[
    unidtk_api::manifest::ModuleDependency {
        id: "vpn:core",
        description: "Bundled sing-box TUN/SOCKS core shared library",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::DynamicLibrary {
            file_name: android_tun::CORE_LIB_FILE,
            companions: &[],
            min_bytes: 1_000_000,
        },
    },
];

pub fn create_module() -> Box<dyn unidtk_api::Module> {
    Box::new(VpnModule::new())
}

impl unidtk_api::Module for VpnModule {
    fn id(&self) -> &'static str {
        "vpn"
    }

    fn dependencies(&self) -> &'static [unidtk_api::manifest::ModuleDependency] {
        VPN_DEPENDENCIES
    }

    fn init(&self, ctx: unidtk_api::ModuleContext) -> Result<(), String> {
        // The service calls back into this module for every start and stop it performs:
        // the hooks must exist before any tunnel can be asked for (`android_tun`).
        #[cfg(target_os = "android")]
        android_tun::register_hooks();
        if ctx.is_diagnostic() {
            self.diagnostic
                .store(true, std::sync::atomic::Ordering::Release);
            // In diagnostics mode, read only the in-memory settings, without side effects
            settings::read_record(ctx.db().as_ref())?;
            return Ok(());
        }

        settings::bind(ctx.db());
        // Before the switched-off gate, so a disabled module's setting moves too.
        match ctx.settings() {
            Ok(declared) => {
                if let Ok(store) = store() {
                    store.declare(declared.clone());
                    migrate_settings(store, declared.as_ref());
                }
                let _ = DECLARED.set(declared);
            }
            Err(error) => unidtk_api::log(format!("vpn: {error}")),
        }
        if !ctx.enabled() {
            sync_vpn_boot_manifest_at(&vpn_boot_path(), false, "", None);
            publish_vpn_state();
            unidtk_api::log("vpn: disabled — auto-connect not started");
            return Ok(());
        }
        let boot_server_key = load_settings()
            .ok()
            .map(|settings| remembered_server_key_from(&settings))
            .unwrap_or_default();
        sync_vpn_boot_manifest_at(&vpn_boot_path(), auto_connect_on(), &boot_server_key, None);
        publish_vpn_state();
        // A consent dialog answered after the connect command returned, a refusal and an
        // OS revoke all arrive as `android-vpn-state`: the panel follows them instead of
        // polling the service.
        #[cfg(target_os = "android")]
        subscribe_android_state(self.runtime.clone());
        auto_connect_on_startup(self.runtime.clone());
        Ok(())
    }

    fn commands(&self) -> &'static [unidtk_api::commands::CommandSpec] {
        Self::COMMANDS
    }

    fn dispatch(&self, cmd: &str, args: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
        self.dispatch_command(cmd, args)
    }

    /// The connection state, not a log of transitions.
    fn state_events(&self) -> &'static [&'static str] {
        &["vpn"]
    }

    fn settings(&self) -> &'static [SettingSpec] {
        DECLARED_SETTINGS
    }

    /// Every subscription row is a link this module can fetch (an app's link is stored as
    /// the address it carries), and none twice.
    fn check_setting(&self, key: &str, _old: &serde_json::Value, new: serde_json::Value) -> Result<serde_json::Value, String> {
        match key {
            "subscriptions" => {
                let mut kept: Vec<String> = Vec::new();
                for (index, row) in new.as_array().into_iter().flatten().enumerate() {
                    let url = subscription::normalize_link(row.as_str().unwrap_or_default())
                        .map_err(|reason| format!("Подписка {}: {reason}", index + 1))?;
                    if url.is_empty() {
                        continue;
                    }
                    if kept.contains(&url) {
                        return Err(format!("Подписка {}: такая уже есть", index + 1));
                    }
                    kept.push(url);
                }
                Ok(json!(kept))
            }
            _ => Ok(new),
        }
    }

    /// Keeps `vpn_boot.json` and the `"vpn"` event stream synced with `auto_connect`,
    /// and tears down any live tunnel whose subscription was removed.
    fn setting_changed(&self, key: &str, _version: u64) {
        if key == "auto_connect" {
            let server_key = {
                let inner = self.runtime.inner.lock().unwrap();
                inner.selected_tag.clone()
            }
            .or_else(|| load_settings().ok().map(|s| remembered_server_key_from(&s)))
            .unwrap_or_default();
            sync_vpn_boot_manifest_at(&vpn_boot_path(), auto_connect_on(), &server_key, None);
            publish_vpn_state();
            return;
        }
        if key != "subscriptions" {
            return;
        }
        let ids: Vec<String> = store().and_then(|store| store.subscriptions()).map(|(_, list)| list.into_iter().map(|s| s.id).collect()).unwrap_or_default();
        let orphaned = {
            let inner = self.runtime.inner.lock().unwrap();
            (inner.connected || inner.connecting)
                && inner.selected_tag.as_deref().is_some_and(|key| !ids.iter().any(|id| key.starts_with(&format!("{id}/"))))
        };
        if orphaned {
            unidtk_api::log("vpn: the live server's subscription was removed; disconnecting");
            disconnect(&self.runtime);
        }
    }

    /// A non-zero budget waits for the elevated helper to confirm that sing-box
    /// is gone: the exit paths off the main thread (`quit_app`, session end) pass
    /// one, because a surviving TUN black-holes the network after the next boot.
    fn shutdown(&self, budget: std::time::Duration) -> Result<(), String> {
        if self.diagnostic.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        shutdown_and_wait(&self.runtime, budget);
        Ok(())
    }

    /// Switched off by the user: the cores stop, nobody waits for the helper.
    fn suspend(&self) -> Result<(), String> {
        if self.diagnostic.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        shutdown(&self.runtime);
        Ok(())
    }
}

#[cfg(test)]
mod subscription_tests {
    use super::{
        build_singbox_config, build_singbox_outbound, decode_subscription, endpoint_timeout,
        parse_subscription, parse_vless_line, pick_server, pick_tun_address, probe_proxy_get,
        read_tail, resolve_ipv4, subscription_host, VpnServer,
    };
    use base64::Engine;
    use std::time::{Duration, Instant};

    #[test]
    fn the_dial_address_is_a_literal_and_the_name_stays_the_domain() {
        // #538: a config whose outbound server is the hostname asks sing-box to
        // resolve it through the proxy's own DNS detour, which sing-box refuses
        // ("DNS resolution loop detected"). The literal is dialed; the domain
        // stays in server_name and in the ws Host header.
        let server = parse_vless_line(
            "vless://id@ess.example:443?security=reality&sni=ess.example&pbk=k&sid=s#ess",
        )
        .unwrap();
        let outbound = build_singbox_outbound(&server, "proxy", "64.188.82.140");
        assert_eq!(outbound["server"], "64.188.82.140");
        assert_eq!(outbound["tls"]["server_name"], "ess.example");
        assert!(parse_vless_line("vless://id@ess.example:443?security=tls#ess").is_some());
    }

    #[test]
    fn a_tls_link_without_an_sni_names_the_host() {
        let server = parse_vless_line("vless://id@h.example:443?security=tls&type=ws#ws").unwrap();
        let outbound = build_singbox_outbound(&server, "proxy", "10.9.8.7");
        assert_eq!(outbound["tls"]["server_name"], "h.example");
        assert_eq!(outbound["transport"]["headers"]["Host"], "h.example");
    }

    #[test]
    fn an_ip_host_needs_no_lookup_and_a_bad_name_reports_itself() {
        assert_eq!(resolve_ipv4("158.160.199.68").unwrap(), "158.160.199.68");
        assert_eq!(resolve_ipv4(" 1.1.1.1 ").unwrap(), "1.1.1.1");
        let error = resolve_ipv4("no-such-host.invalid").unwrap_err();
        assert!(error.contains("no-such-host.invalid"), "{error}");
    }

    #[test]
    fn the_tun_skips_a_held_range_and_never_overlaps_it() {
        // Happ's adapter holds exactly 172.19.0.1/30 — the address the config used
        // to hardcode. The picker has to move on, and the address it returns must
        // not land inside any held range.
        let occupied = [(super::parse_v4("172.19.0.0").unwrap(), 30), (super::parse_v4("192.168.31.0").unwrap(), 24)];
        let (address, literal) = pick_tun_address(&occupied);
        assert_ne!(literal, "172.19.0.1", "the held /30 must not be chosen");
        let chosen = (super::parse_v4(&literal).unwrap(), 30);
        assert!(
            !occupied.iter().any(|held| super::ranges_overlap(chosen, *held)),
            "{address} overlaps a held range"
        );
        assert_eq!(address, format!("{literal}/30"));
        // Nothing held: the address every earlier connect used stays.
        assert_eq!(pick_tun_address(&[]).1, "172.19.0.1");
    }

    #[test]
    fn the_machines_own_adapters_never_overlap_the_chosen_tun() {
        // Environment-tolerant by design: on any machine, whatever adapters and
        // routes exist right now, the chosen /30 must be outside every range the
        // machine reports. On this machine Happ holds 172.19.0.1/30, which is the
        // address the config used to hardcode (`#538`).
        let occupied = super::occupied_v4_ranges();
        assert!(!occupied.is_empty(), "every machine has at least the reserved ranges");
        let (address, literal) = pick_tun_address(&occupied);
        assert!(literal.ends_with(|c: char| c.is_ascii_digit()), "{literal}");
        let chosen = (super::parse_v4(&literal).unwrap(), 30);
        assert!(
            !occupied.iter().any(|held| super::ranges_overlap(chosen, *held)),
            "{address} overlaps a range this machine holds: {occupied:?}"
        );
        println!("tun={address} held={} ranges", occupied.len());
    }

    #[test]
    fn the_built_config_dials_the_literal_and_uses_the_chosen_tun() {
        let server = parse_vless_line(
            "vless://id@ess.example:443?security=reality&sni=ess.example&pbk=k&sid=s#ess",
        )
        .unwrap();
        let config = build_singbox_config(&server, "64.188.82.140", "172.31.0.1/30");
        let outbounds = config["outbounds"].as_array().unwrap();
        assert_eq!(outbounds[0]["server"], "64.188.82.140");
        assert_eq!(outbounds[0]["tls"]["server_name"], "ess.example");
        let tun = &config["inbounds"][0];
        assert_eq!(tun["type"], "tun");
        assert_eq!(tun["address"][0], "172.31.0.1/30");
        // The user's own traffic still resolves through the tunnel.
        assert_eq!(config["dns"]["servers"][0]["detour"], "proxy");
        // No `process_name` rule: Windows WFP (`strict_route`) + NIC bind (`auto_detect_interface`)
        // already exempt the core without enabling `windowsSearcher` + 64 KiB/lookup heap churn.
        let rules = config["route"]["rules"].as_array().unwrap();
        assert!(
            rules.iter().all(|rule| rule.get("process_name").is_none()),
            "unexpected process_name rule: {rules:?}"
        );
        assert_eq!(rules[0]["action"], "sniff");
        assert_eq!(tun["stack"], "system");
        assert_eq!(tun["udp_nat_max"], 256);
        assert_eq!(config["log"]["level"], "warn");
    }

    #[test]
    fn singbox_config_splits_tcp_dns_rejects_quic_and_bypasses_private_and_ru_ips() {
        let server = parse_vless_line(
            "vless://id@ess.example:443?security=reality&sni=ess.example&pbk=k&sid=s&flow=xtls-rprx-vision#ess",
        )
        .unwrap();
        let config = build_singbox_config(&server, "64.188.82.140", "172.31.0.1/30");

        // Split TCP DNS: proxy primary + fallback, direct domestic for RU domains, IPv4-only.
        let dns_servers = config["dns"]["servers"].as_array().unwrap();
        assert!(dns_servers.iter().any(|s| s["tag"] == "dns-proxy" && s["type"] == "tcp" && s["detour"] == "proxy"));
        assert!(dns_servers.iter().any(|s| s["tag"] == "dns-direct" && s["type"] == "tcp" && s["detour"] == "direct"));
        assert_eq!(config["dns"]["final"], "dns-proxy");
        assert_eq!(config["dns"]["strategy"], "ipv4_only");
        let dns_rules = config["dns"]["rules"].as_array().unwrap();
        assert!(dns_rules.iter().any(|r| {
            r["server"] == "dns-direct"
                && r["domain_suffix"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == ".ru") && a.iter().any(|v| v == "vk.com"))
        }));

        // Route rules: sniff -> hijack-dns -> reject UDP/443 -> private direct -> RU domains & RU IPv4 CIDRs direct.
        let rules = config["route"]["rules"].as_array().unwrap();
        assert_eq!(rules[0]["action"], "sniff");
        assert_eq!(rules[1]["action"], "hijack-dns");
        assert!(rules.iter().any(|r| {
            r["action"] == "reject" && r["network"] == "udp" && r["port"] == 443
        }));
        assert!(rules.iter().any(|r| r["outbound"] == "direct" && r["ip_is_private"] == true));
        assert!(rules.iter().any(|r| {
            r["outbound"] == "direct"
                && r["domain_suffix"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == ".ru") && a.iter().any(|v| v == "flocktory.com"))
        }));
        assert!(rules.iter().any(|r| {
            r["outbound"] == "direct"
                && r["ip_cidr"]
                    .as_array()
                    .is_some_and(|a| a.len() >= 5_000)
        }));
    }

    #[test]
    fn resolve_dials_fast_paths_ipv4_literals_and_singbox_boot_plan_rejects_legacy_xray() {
        let mut s = server("ip-frag");
        s.host = "31.77.122.6".into();
        s.tls_fragment = true;
        let dials = super::resolve_dials(&[s.clone()]);
        assert_eq!(dials.get("31.77.122.6").and_then(|r| r.as_ref().ok()).map(String::as_str), Some("31.77.122.6"));

        let legacy_plan = serde_json::json!({"engine": "unidtk-xray-v2", "outbounds": []});
        assert!(!super::matches_singbox_boot_plan(&s, &legacy_plan));

        let valid_cfg = super::build_singbox_config(&s, "31.77.122.6", "172.19.0.1/30");
        assert!(super::matches_singbox_boot_plan(&s, &valid_cfg));
        assert_eq!(valid_cfg["outbounds"][0]["tls"]["fragment"], true);
        assert_eq!(valid_cfg["outbounds"][0]["tls"]["fragment_fallback_delay"], "500ms");
    }

    #[test]
    fn native_adapter_matchers_check_oper_status_name_and_ipv4() {
        let adapters = vec![
            super::AdapterSnapshot {
                friendly_name: "wallpaper-tun".into(),
                oper_up: true,
                ipv4_addrs: vec!["172.19.0.1".parse().unwrap()],
                ..Default::default()
            },
            super::AdapterSnapshot {
                friendly_name: "happ-default-tun".into(),
                oper_up: false,
                ipv4_addrs: vec!["172.19.0.5".parse().unwrap()],
                ..Default::default()
            },
            super::AdapterSnapshot {
                friendly_name: "Happ-TUN".into(),
                oper_up: true,
                ipv4_addrs: vec!["172.20.0.1".parse().unwrap()],
                ..Default::default()
            },
        ];
        assert!(super::adapter_matches_connected(&adapters, "wallpaper-tun"));
        assert!(super::adapter_matches_connected(&adapters, "happ"));
        assert!(!super::adapter_matches_connected(&adapters[..2], "happ"));
        assert!(!super::adapter_matches_connected(&adapters, "missing-tun"));
        assert!(super::adapter_matches_address(&adapters, "wallpaper-tun", "172.19.0.1"));
        assert!(!super::adapter_matches_address(&adapters, "wallpaper-tun", "172.19.0.5"));
        assert!(!super::adapter_matches_address(&adapters, "wallpaper-tun", "not-an-ip"));
    }

    #[test]
    fn plain_text_subscription_is_taken_as_is() {
        let body = "vless://a@h:1#x\ntrojan://b@h:2#y\n";
        assert_eq!(decode_subscription(body).unwrap(), body.trim());
    }

    #[test]
    fn base64_subscription_is_decoded() {
        let body = base64::engine::general_purpose::STANDARD.encode("vless://a@h:1#x");
        assert_eq!(decode_subscription(&body).unwrap(), "vless://a@h:1#x");
    }

    fn server(tag: &str) -> VpnServer {
        let mut server = parse_vless_line(&format!("vless://id@{tag}.example:443?security=tls&sni={tag}.example#{tag}")).unwrap();
        server.key = tag.to_string();
        server
    }

    #[test]
    fn a_subscription_counts_what_it_cannot_use() {
        let body = "vless://id@a.example:443#a\nss://abcdef@b.example:1#b\n\n# comment\n\
                    vmess://xyz\ntrojan://pw@c.example:443#c\nvless://broken";
        let (servers, skipped) = parse_subscription(body);
        assert_eq!(servers.iter().map(|s| s.tag.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(skipped, 3); // ss://, vmess://, and the vless link that does not parse
    }

    #[test]
    fn a_requested_tag_that_is_gone_is_an_error_not_another_server() {
        let servers = [server("a"), server("b")];
        assert!(pick_server(&servers, Some("gone"), Some("a")).is_err());
        let (picked, fell_back) = pick_server(&servers, Some("b"), Some("a")).unwrap();
        assert_eq!((picked.tag.as_str(), fell_back), ("b", false));
    }

    #[test]
    fn a_remembered_tag_that_is_gone_falls_back_and_says_so() {
        let servers = [server("a"), server("b")];
        let (picked, fell_back) = pick_server(&servers, None, Some("gone")).unwrap();
        assert_eq!((picked.tag.as_str(), fell_back), ("a", true));
        let (picked, fell_back) = pick_server(&servers, None, Some("b")).unwrap();
        assert_eq!((picked.tag.as_str(), fell_back), ("b", false));
        assert!(pick_server(&[], None, Some("a")).is_err());
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode_subscription("<html>not a subscription</html>").is_err());
    }

    #[test]
    fn auto_connect_waits_for_the_subscription_host() {
        assert_eq!(subscription_host("https://bot.example.ru/sub/abc?x=1"), "bot.example.ru");
        assert_eq!(subscription_host("https://user:pw@host.example:8443/p"), "host.example");
        assert_eq!(subscription_host("host.example/p"), "host.example");
    }

    // A dead server's check used to cost six endpoints of 3.5 s + 3.5 s each; the whole
    // check now shares one budget per server.
    #[test]
    fn an_endpoint_gets_only_what_is_left_of_the_budget() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        assert_eq!(endpoint_timeout(deadline, now), Some(Duration::from_secs(5)));
        assert_eq!(endpoint_timeout(deadline, now + Duration::from_millis(4900)), None);
        assert_eq!(endpoint_timeout(deadline, now + Duration::from_secs(6)), None);
    }

    // Live, 2026-11-26: France answered the check after 15.0 s with a 5 s budget. The
    // budget was the request's `.timeout()`, which ureq applies after the connection; the
    // SOCKS handshake through sing-box waits on the agent's `timeout_connect` (30 s by
    // default), so a dead server held its probe until sing-box gave up dialling it.
    #[test]
    fn a_proxy_that_never_answers_costs_only_the_budget() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Accept and hold every connection without a byte of the SOCKS greeting.
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        let start = Instant::now();
        assert!(probe_proxy_get(port, Duration::from_millis(800)).is_err());
        assert!(start.elapsed() < Duration::from_secs(3), "the probe took {:?}", start.elapsed());
    }

    #[test]
    fn a_name_that_does_not_resolve_is_not_called_ipv6_only() {
        let error = resolve_ipv4("no-such-host.invalid").unwrap_err();
        assert!(!error.contains("IPv6"), "{error}");
    }

    #[test]
    fn the_log_tail_reads_only_the_end_and_starts_on_a_whole_line() {
        let path = std::env::temp_dir().join(format!("unidtk-tail-{}.log", std::process::id()));
        let body: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &body).unwrap();
        let tail = read_tail(&path, 100).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(tail.len() <= 100, "{}", tail.len());
        assert!(tail.starts_with("line "), "{tail:?}");
        assert!(tail.ends_with("line 1999\n"), "{tail:?}");
    }

    #[test]
    fn dial_resolution_fast_paths_ipv4_literals_without_spawning() {
        assert_eq!(
            super::resolve_ipv4_literal("158.160.199.68").as_deref(),
            Some("158.160.199.68")
        );
        assert_eq!(
            super::resolve_ipv4_literal(" 1.1.1.1 ").as_deref(),
            Some("1.1.1.1")
        );
        assert_eq!(super::resolve_ipv4_literal("vpn.example.com"), None);
        assert_eq!(super::resolve_ipv4_literal("2001:db8::1"), None);
        assert_eq!(super::resolve_ipv4_literal(""), None);

        let lookup = super::begin_dial_resolution(" 10.20.30.40 ");
        assert!(matches!(lookup, super::DialLookup::Immediate(Ok(_))));
        assert_eq!(super::finish_dial_resolution(lookup).unwrap(), "10.20.30.40");
    }

    #[test]
    fn auto_connect_route_matcher_requires_up_non_loopback_ipv4_default_route() {
        let loopback = super::AdapterSnapshot {
            friendly_name: "Loopback Pseudo-Interface 1".into(),
            oper_up: true,
            ipv4_addrs: vec!["127.0.0.1".parse().unwrap()],
            if_index: 1,
            if_type: 24,
            is_loopback: true,
            ..Default::default()
        };
        let down_wifi = super::AdapterSnapshot {
            friendly_name: "Wi-Fi".into(),
            description: "Intel(R) Wi-Fi 6 AX201 160MHz".into(),
            oper_up: false,
            ipv4_addrs: vec!["192.168.1.50".parse().unwrap()],
            if_index: 9,
            if_type: 71,
            is_loopback: false,
        };
        let tun = super::AdapterSnapshot {
            friendly_name: "wallpaper-tun".into(),
            description: "Wintun Userspace Tunnel".into(),
            oper_up: true,
            ipv4_addrs: vec!["172.19.0.1".parse().unwrap()],
            if_index: 42,
            if_type: 53,
            is_loopback: false,
        };
        let zerotier = super::AdapterSnapshot {
            friendly_name: "ZeroTier One [154a350c86e8863b]".into(),
            description: "ZeroTier Virtual Port".into(),
            oper_up: true,
            ipv4_addrs: vec!["25.10.20.30".parse().unwrap()],
            if_index: 27,
            if_type: 6,
            is_loopback: false,
        };
        let tailscale = super::AdapterSnapshot {
            friendly_name: "Tailscale".into(),
            description: "Tailscale Tunnel".into(),
            oper_up: true,
            ipv4_addrs: vec!["100.64.0.1".parse().unwrap()],
            if_index: 8,
            if_type: 53,
            is_loopback: false,
        };
        let happ = super::AdapterSnapshot {
            friendly_name: "happ-xray".into(),
            description: "Happ Tunnel".into(),
            oper_up: true,
            ipv4_addrs: vec!["172.20.0.1".parse().unwrap()],
            if_index: 71,
            if_type: 53,
            is_loopback: false,
        };
        let tunnel_iftype = super::AdapterSnapshot {
            friendly_name: "Corporate VPN".into(),
            description: "IKEv2 Tunnel".into(),
            oper_up: true,
            ipv4_addrs: vec!["10.99.0.2".parse().unwrap()],
            if_index: 77,
            if_type: 131,
            is_loopback: false,
        };
        let eth = super::AdapterSnapshot {
            friendly_name: "Ethernet".into(),
            description: "USB2.0 Ethernet Adapter".into(),
            oper_up: true,
            ipv4_addrs: vec!["192.168.1.10".parse().unwrap()],
            if_index: 11,
            if_type: 6,
            is_loopback: false,
        };
        let wifi = super::AdapterSnapshot {
            friendly_name: "Беспроводная сеть".into(),
            description: "Intel(R) Wi-Fi 6 AX201 160MHz".into(),
            oper_up: true,
            ipv4_addrs: vec!["192.168.1.50".parse().unwrap()],
            if_index: 9,
            if_type: 71,
            is_loopback: false,
        };
        let default_on_eth = super::DefaultRouteCandidate {
            if_index: 11,
            prefix_len: 0,
            loopback: false,
            metric: 25,
        };
        let default_on_wifi = super::DefaultRouteCandidate {
            if_index: 9,
            prefix_len: 0,
            loopback: false,
            metric: 50,
        };
        let default_on_loopback = super::DefaultRouteCandidate {
            if_index: 1,
            prefix_len: 0,
            loopback: true,
            metric: 0,
        };
        let zerotier_dummy_default = super::DefaultRouteCandidate {
            if_index: 27,
            prefix_len: 0,
            loopback: false,
            metric: 9999,
        };
        let zerotier_low_metric_default = super::DefaultRouteCandidate {
            if_index: 27,
            prefix_len: 0,
            loopback: false,
            metric: 50,
        };
        let tailscale_default = super::DefaultRouteCandidate {
            if_index: 8,
            prefix_len: 0,
            loopback: false,
            metric: 5,
        };
        let happ_default = super::DefaultRouteCandidate {
            if_index: 71,
            prefix_len: 0,
            loopback: false,
            metric: 0,
        };
        let tunnel_default = super::DefaultRouteCandidate {
            if_index: 77,
            prefix_len: 0,
            loopback: false,
            metric: 10,
        };
        let high_metric_on_eth = super::DefaultRouteCandidate {
            if_index: 11,
            prefix_len: 0,
            loopback: false,
            metric: 9999,
        };
        let subnet_on_eth = super::DefaultRouteCandidate {
            if_index: 11,
            prefix_len: 24,
            loopback: false,
            metric: 10,
        };

        // Loopback, down Wi-Fi, wallpaper-tun, ZeroTier (both metric 9999 and 50),
        // Tailscale, Happ, and IF_TYPE_TUNNEL adapters alone must not skip the wait.
        assert!(!super::has_usable_ipv4_default_route(
            &[
                loopback.clone(),
                down_wifi.clone(),
                tun.clone(),
                zerotier.clone(),
                tailscale.clone(),
                happ.clone(),
                tunnel_iftype.clone(),
            ],
            &[
                default_on_loopback,
                zerotier_dummy_default,
                zerotier_low_metric_default,
                tailscale_default,
                happ_default,
                tunnel_default,
                default_on_eth,
            ]
        ));
        // Even a real NIC must not pass with only a subnet route or a dummy metric >= 9000 route.
        assert!(!super::has_usable_ipv4_default_route(
            &[eth.clone()],
            &[subnet_on_eth, high_metric_on_eth, default_on_loopback]
        ));
        // Real Ethernet or Wi-Fi default route passes cleanly alongside overlay tunnels.
        assert!(super::has_usable_ipv4_default_route(
            &[loopback.clone(), down_wifi, tun, zerotier.clone(), tailscale, happ, eth],
            &[subnet_on_eth, zerotier_dummy_default, default_on_eth]
        ));
        assert!(super::has_usable_ipv4_default_route(
            &[loopback, zerotier, wifi],
            &[zerotier_dummy_default, default_on_wifi]
        ));
    }

    #[test]
    fn singbox_log_delta_reads_only_new_bytes_and_handles_rotation() {
        struct TempFile(std::path::PathBuf);
        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path = TempFile(
            std::env::temp_dir().join(format!("unidtk-singbox-delta-{}.log", std::process::id())),
        );
        let _ = std::fs::remove_file(&path.0);

        // Missing file -> None.
        assert_eq!(super::read_log_delta(&path.0, 0).unwrap(), None);

        // Unchanged file -> None (stale lines from yesterday are never re-logged).
        let old = "yesterday error line\n";
        std::fs::write(&path.0, old).unwrap();
        let saved = super::snapshot_log_offset(&path.0);
        assert_eq!(saved, old.len() as u64);
        assert_eq!(super::read_log_delta(&path.0, saved).unwrap(), None);

        // Appended lines -> only the newly added bytes.
        let mut content = old.to_string();
        content.push_str("fresh error 1\nfresh error 2\n");
        std::fs::write(&path.0, &content).unwrap();
        assert_eq!(
            super::read_log_delta(&path.0, saved).unwrap().as_deref(),
            Some("fresh error 1\nfresh error 2\n")
        );

        // Rotated/truncated file (smaller than saved offset) -> reads from byte 0.
        let rotated = "rotated new attempt\n";
        std::fs::write(&path.0, rotated).unwrap();
        assert_eq!(
            super::read_log_delta(&path.0, saved + 500).unwrap().as_deref(),
            Some(rotated)
        );
    }

    #[test]
    fn parallel_probe_returns_first_winner_and_falls_back_to_second_wave() {
        let wave1 = ["http://slow.local", "http://fail.local", "http://fast.local"];
        let wave2 = ["http://wave2.local"];
        let start = Instant::now();
        let res = super::probe_endpoints_parallel(
            &[&wave1, &wave2],
            start + Duration::from_secs(3),
            Duration::from_secs(2),
            Duration::from_millis(50),
            |url, _timeout| match url {
                "http://slow.local" => {
                    std::thread::sleep(Duration::from_millis(1200));
                    Ok(1200)
                }
                "http://fail.local" => Err("reset".into()),
                "http://fast.local" => {
                    std::thread::sleep(Duration::from_millis(15));
                    Ok(15)
                }
                _ => Err("unexpected".into()),
            },
        );
        assert_eq!(res.unwrap(), 15);
        assert!(
            start.elapsed() < Duration::from_millis(400),
            "winner waited for slow sibling: {:?}",
            start.elapsed()
        );

        // Wave 1 all fail -> pauses and falls back to Wave 2.
        let seen_wave2 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_wave2_probe = std::sync::Arc::clone(&seen_wave2);
        let res2 = super::probe_endpoints_parallel(
            &[&wave1, &wave2],
            Instant::now() + Duration::from_secs(2),
            Duration::from_millis(400),
            Duration::from_millis(20),
            move |url, _timeout| {
                if url == "http://wave2.local" {
                    seen_wave2_probe.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(22)
                } else {
                    Err("wave1 down".into())
                }
            },
        );
        assert_eq!(res2.unwrap(), 22);
        assert!(seen_wave2.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn parallel_probe_accepts_loopback_http_status_while_sibling_hangs() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let hang_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hang_port = hang_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in hang_listener.incoming().flatten() {
                held.push(stream);
                std::thread::sleep(Duration::from_secs(3));
            }
        });

        let ok_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = ok_listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            }
        });

        let hang_url = format!("http://127.0.0.1:{hang_port}/");
        let ok_url = format!("http://127.0.0.1:{ok_port}/status");
        let urls = [hang_url.as_str(), ok_url.as_str()];
        let start = Instant::now();
        let latency = super::probe_endpoints_parallel(
            &[&urls],
            start + Duration::from_secs(4),
            Duration::from_secs(2),
            Duration::from_millis(50),
            |url, timeout| {
                let req_start = Instant::now();
                let agent = ureq::AgentBuilder::new()
                    .timeout_connect(timeout)
                    .timeout_read(timeout)
                    .build();
                match agent.get(url).timeout(timeout).call() {
                    Ok(_) | Err(ureq::Error::Status(_, _)) => {
                        Ok(req_start.elapsed().as_millis().min(u32::MAX as u128) as u32)
                    }
                    Err(err) => Err(err.to_string()),
                }
            },
        )
        .unwrap();
        assert!(latency < 1000, "unexpectedly slow loopback win: {latency}ms");
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "parallel loopback race waited on hanging socket: {:?}",
            start.elapsed()
        );
    }
}

#[cfg(test)]
mod settings_contract_tests {
    use std::sync::Arc;

    use serde_json::json;
    use unidtk_api::settings::{InMemorySettings, ModuleSettings};
    use unidtk_api::{InMemoryModuleDb, ModuleDb};

    use super::settings::SettingsStore;
    use super::{migrate_settings, DECLARED_SETTINGS};

    // The one-subscription record moves into the contract once, its app link unwrapped,
    // and the remembered server becomes a key of that subscription.
    #[test]
    fn the_old_record_moves_into_the_contract_once() {
        let db = Arc::new(InMemoryModuleDb::new());
        db.kv_set(
            "settings",
            br#"{"subscription_url":"happ://add/https://x.example/T+k","auto_connect":true,"last_tag":"Estonia"}"#,
        )
        .unwrap();
        let store = SettingsStore::new(db.clone(), std::env::temp_dir().join("unidtk-vpn-migrate-none"));
        let declared = Arc::new(InMemorySettings::new(DECLARED_SETTINGS));
        store.declare(declared.clone());
        migrate_settings(&store, declared.as_ref());
        assert_eq!(declared.get("subscriptions").unwrap().value, json!(["https://x.example/T+k"]));
        assert_eq!(declared.get("auto_connect").unwrap().value, json!(true));
        let (_, subscriptions) = store.subscriptions().unwrap();
        let key = store.read().unwrap().last_tag.unwrap();
        assert_eq!(key, format!("{}/Estonia", subscriptions[0].id));

        // Again: nothing moves twice, the key stays a key.
        declared.set("auto_connect", json!(false), None).unwrap();
        migrate_settings(&store, declared.as_ref());
        assert_eq!(declared.get("auto_connect").unwrap().value, json!(false));
        assert_eq!(declared.get("subscriptions").unwrap().version, 1);
        assert_eq!(store.read().unwrap().last_tag.unwrap(), key);
    }

    #[test]
    fn the_module_checks_its_subscriptions() {
        let module = super::create_module();
        let checked = module
            .check_setting("subscriptions", &json!([]), json!(["happ://add/https://a.example/s", "https://b.example/s"]))
            .unwrap();
        assert_eq!(checked, json!(["https://a.example/s", "https://b.example/s"]));
        assert!(module.check_setting("subscriptions", &json!([]), json!(["https://a.example/s", "https://a.example/s"])).unwrap_err().contains("уже есть"));
        assert!(module.check_setting("subscriptions", &json!([]), json!(["happ://crypt4/x"])).unwrap_err().starts_with("Подписка 1:"));
    }

    #[test]
    fn ensure_servers_uses_cache_first_and_spawns_single_background_refresh() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let db = Arc::new(InMemoryModuleDb::new());
        let store = SettingsStore::new(db, std::env::temp_dir().join("unidtk-vpn-cache-first-none"));
        let declared = Arc::new(InMemorySettings::new(DECLARED_SETTINGS));
        store.declare(declared.clone());
        declared
            .set("subscriptions", json!(["https://sub.example/token"]), None)
            .unwrap();
        let snapshot = store.snapshot(None).unwrap();
        let sub_id = snapshot.subscriptions[0].id.clone();

        // Empty cache -> must block on network fetch.
        let runtime_empty = super::VpnRuntime::default();
        let bg_spawns = AtomicUsize::new(0);
        let blocking_fetches = AtomicUsize::new(0);
        super::ensure_servers_with(
            &runtime_empty,
            &store,
            &snapshot,
            None,
            || {
                bg_spawns.fetch_add(1, Ordering::SeqCst);
            },
            || {
                blocking_fetches.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(bg_spawns.load(Ordering::SeqCst), 0);
        assert_eq!(blocking_fetches.load(Ordering::SeqCst), 1);

        // Populate disk cache for the subscription.
        let mut s1 = super::parse_vless_line("vless://id@de1.example:443#Germany").unwrap();
        s1.key = format!("{sub_id}/Germany");
        s1.group = sub_id.clone();
        let mut s2 = super::parse_vless_line("vless://id@64.188.82.140:443#DirectIP").unwrap();
        s2.key = format!("{sub_id}/DirectIP");
        s2.group = sub_id.clone();
        store.save_servers_cache(&sub_id, &[s1, s2]).unwrap();

        // Cache hit -> returns immediately without blocking fetch, publishes with fetched=false,
        // and spawns exactly one background refresh.
        let runtime = super::VpnRuntime::default();
        bg_spawns.store(0, Ordering::SeqCst);
        blocking_fetches.store(0, Ordering::SeqCst);
        super::ensure_servers_with(
            &runtime,
            &store,
            &snapshot,
            None,
            || {
                bg_spawns.fetch_add(1, Ordering::SeqCst);
            },
            || {
                blocking_fetches.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(bg_spawns.load(Ordering::SeqCst), 1);
        assert_eq!(blocking_fetches.load(Ordering::SeqCst), 0);
        {
            let inner = runtime.inner.lock().unwrap();
            assert!(!inner.fetched);
            assert_eq!(inner.servers.len(), 2);
            assert_eq!(inner.groups.len(), 1);
        }

        // Second call while still stale (`fetched=false`) -> covered by cache, no second bg spawn.
        super::ensure_servers_with(
            &runtime,
            &store,
            &snapshot,
            Some(&format!("{sub_id}/Germany")),
            || {
                bg_spawns.fetch_add(1, Ordering::SeqCst);
            },
            || {
                blocking_fetches.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(bg_spawns.load(Ordering::SeqCst), 1);
        assert_eq!(blocking_fetches.load(Ordering::SeqCst), 0);

        // Explicit tag missing from stale cache -> blocks on network fetch so a newly added
        // server can still be discovered.
        super::ensure_servers_with(
            &runtime,
            &store,
            &snapshot,
            Some(&format!("{sub_id}/BrandNew")),
            || {
                bg_spawns.fetch_add(1, Ordering::SeqCst);
            },
            || {
                blocking_fetches.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(blocking_fetches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn auto_connect_wait_host_prefers_cached_server_over_subscription() {
        let mut s1 = super::parse_vless_line("vless://id@edge1.example:443#Edge1").unwrap();
        s1.key = "sub1/Edge1".into();
        let mut s2 = super::parse_vless_line("vless://id@64.188.82.140:443#Edge2").unwrap();
        s2.key = "sub1/Edge2".into();
        let cached = vec![s1, s2];

        assert_eq!(
            super::auto_connect_wait_host(&cached, "sub1/Edge2", "https://zestful.bond/sub"),
            "64.188.82.140"
        );
        assert_eq!(
            super::auto_connect_wait_host(&cached, "sub1/Gone", "https://zestful.bond/sub"),
            "edge1.example"
        );
        assert_eq!(
            super::auto_connect_wait_host(&[], "sub1/Edge2", "https://zestful.bond/sub"),
            "zestful.bond"
        );
    }

    #[test]
    fn vpn_boot_manifest_sync_matching_and_invalidation() {
        let dir = std::env::temp_dir().join(format!(
            "unidtk-vpn-boot-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("vpn_boot.json");

        super::sync_vpn_boot_manifest_at(&path, true, "sub1/alpha", Some("172.19.0.1"));
        let manifest = super::read_vpn_boot_manifest_at(&path).unwrap();
        assert!(super::manifest_matches_server(&manifest, "sub1/alpha"));
        assert!(!super::manifest_matches_server(&manifest, "sub1/beta"));

        // Toggling auto_connect off disables matching without wiping server/tun;
        // toggling back on preserves the still-matching singbox config metadata.
        super::sync_vpn_boot_manifest_at(&path, false, "sub1/alpha", None);
        let disabled = super::read_vpn_boot_manifest_at(&path).unwrap();
        assert!(!disabled.enabled);
        assert!(!super::manifest_matches_server(&disabled, "sub1/alpha"));
        assert_eq!(disabled.tun_literal, "172.19.0.1");

        super::sync_vpn_boot_manifest_at(&path, true, "sub1/alpha", None);
        let re_enabled = super::read_vpn_boot_manifest_at(&path).unwrap();
        assert!(super::manifest_matches_server(&re_enabled, "sub1/alpha"));

        // Switching selected server clears tun_literal so boot-start refuses a
        // stale singbox_config.json written for the old server.
        super::sync_vpn_boot_manifest_at(&path, true, "sub1/beta", None);
        let switched = super::read_vpn_boot_manifest_at(&path).unwrap();
        assert_eq!(switched.server_key, "sub1/beta");
        assert!(switched.tun_literal.is_empty());
        assert!(!super::manifest_matches_server(&switched, "sub1/beta"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopt_wait_deadline_caps_and_reserves_fallback() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        // Full CONNECT_BUDGET (65s): capped at ADOPT_READY_MAX (8s).
        let full = super::adopt_wait_deadline(now, now + Duration::from_secs(65)).unwrap();
        assert_eq!(full.duration_since(now), super::ADOPT_READY_MAX);

        // Tight budget (49s): trimmed to 4s so 45s remain for fallback restart.
        let tight = super::adopt_wait_deadline(now, now + Duration::from_secs(49)).unwrap();
        assert_eq!(tight.duration_since(now), Duration::from_secs(4));

        // Exhausted budget (<= 45s): no wait, fall back immediately.
        assert!(super::adopt_wait_deadline(now, now + Duration::from_secs(45)).is_none());
        assert!(super::adopt_wait_deadline(now, now + Duration::from_secs(20)).is_none());
    }

    #[test]
    fn diagnostic_module_shutdown_and_suspend_are_noops() {
        use std::time::Duration;
        use unidtk_api::Module as _;
        let db = std::sync::Arc::new(unidtk_api::InMemoryModuleDb::new());
        let ctx = unidtk_api::ModuleContext::new_diagnostic("vpn", db);
        let module = super::VpnModule::new();
        module.init(ctx).expect("diagnostic init");
        assert!(module.diagnostic.load(std::sync::atomic::Ordering::Acquire));
        module.suspend().expect("diagnostic suspend noop");
        module
            .shutdown(Duration::from_secs(1))
            .expect("diagnostic shutdown noop");
    }
}
