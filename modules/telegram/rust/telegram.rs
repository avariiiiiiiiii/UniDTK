mod extras;
mod interaction;
// The Win32 worker host (pipes, JobObjects, CreateProcess) is Windows-only.
#[cfg(windows)]
mod worker_host;
#[cfg(windows)]
pub use worker_host::run_worker_stdio;

/// Honest refusal while TDLib (arm64) for Android waits for Stage 5 of the
/// porting plan. Returned by every non-`telegram_status` command.
#[cfg(not(windows))]
const TELEGRAM_STAGE5_ERROR: &str = "Telegram Android support is scheduled for Stage 5";

#[cfg(not(windows))]
const TELEGRAM_STAGE5_STATUS_MESSAGE: &str =
    "Telegram on Android (TDLib arm64) is scheduled for Stage 5";

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use unidtk_api::settings::{ModuleSettings, SettingKind, SettingSpec};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError}, Arc, Condvar, Mutex, OnceLock,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
// Only the Windows TDLib FFI marshals C strings.
#[cfg(windows)]
use std::ffi::{c_void, CStr, CString};

/// Skip re-attempting `TdJson::load` for this long after a failure (status is
/// polled every ~750ms while unauthorized; without a cooldown that storms
/// LoadLibrary + log lines indefinitely).
const TD_LOAD_FAILURE_COOLDOWN: Duration = Duration::from_secs(20);

/// Overall wall-clock budget for the `loadChats` round loop in `chats()`.
const CHATS_LOAD_DEADLINE: Duration = Duration::from_secs(10);

/// Per-batch TDLib timeout for `loadChats` / `getChats` in `chats()`.
const CHATS_LOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

/// Maximum number of top chats persisted in redb for instant cold-boot display.
const CHAT_CACHE_LIMIT: usize = 50;

/// Coalesce burst `updateNewChat` / `updateChat*` events into fewer UI reloads.
const CHAT_UPDATE_COALESCE: Duration = Duration::from_millis(150);
const CHAT_UPDATE_MAX_HOLD: Duration = Duration::from_millis(450);
const CHAT_CACHE_SAVE_INTERVAL: Duration = Duration::from_secs(2);

/// Cap in-memory history per chat (oldest→newest Vec; drop from the front).
const MAX_CACHED_MESSAGES_PER_CHAT: usize = 100;

/// Treat in-flight `downloadFile` entries older than this as stale so a lost
/// `updateFile` (TDLib error, client restart, etc.) cannot block retries forever.
const DOWNLOAD_STALE_SECS: u64 = 30;

/// The stuck-connection heal ignores the first two minutes after the client
/// starts: a cold MTProto handshake through a slow proxy can legitimately
/// take tens of seconds, and resetting it mid-handshake makes things worse.
const PROXY_HEAL_GRACE: Duration = Duration::from_secs(120);

/// Backoff steps (seconds) between stuck-connection proxy re-applications.
const PROXY_HEAL_BACKOFF_SECS: [u64; 3] = [30, 120, 300];

/// Budget for one `getChatPinnedMessage` / pinned-filter search. The pinned
/// message usually sits outside the local history window (old "chat rules"
/// posts), so TDLib performs a server round-trip; through a slow proxy that
/// legitimately outlives the previous 2.5s budget, and folding the timeout
/// into "no pinned message" is what hid pin bars in group chats.
const CHAT_PINNED_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Minimum spacing between `get_chat_pinned_message` failure log lines per
/// chat: the frontend retries the request on every render, so without a
/// throttle a dead transport floods the journal with identical lines.
const CHAT_PINNED_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(300);

static TELEGRAM_DB: OnceLock<Arc<dyn unidtk_api::ModuleDb>> = OnceLock::new();

/// `@extra` of the fire-and-forget getMe / getUser requests whose reply sets
/// our own user id. Far above the request counter (`alloc_extra` counts from 1),
/// so no reply to an ordinary request can ever carry it.
const EXTRA_MY_USER: u64 = 1 << 50;

/// `@extra` tag space for fire-and-forget metadata fetches whose direct reply
/// object carries no peer id of its own (basicGroupFullInfo / supergroupFullInfo):
/// the group id travels in the low 60 bits, the kind in bits 60-61. Waiter
/// extras from `alloc_extra` are small counters, so the spaces never collide.
const EXTRA_META_FULL: u64 = 1 << 62;
const EXTRA_META_KIND_BASIC: u64 = 1 << 60;
const EXTRA_META_KIND_SUPER: u64 = 2 << 60;
const EXTRA_META_KIND_MASK: u64 = 3 << 60;
const EXTRA_META_ID_MASK: u64 = (1 << 60) - 1;

/// Tag a fire-and-forget full-info request so its direct reply can be
/// attributed to the right group in `handle_update`.
fn meta_full_extra(kind: u64, group_id: i64) -> u64 {
    EXTRA_META_FULL | kind | ((group_id as u64) & EXTRA_META_ID_MASK)
}

/// Decode the tag of a direct full-info reply; `None` for ordinary extras.
fn decode_meta_full_extra(value: &Value) -> Option<(u64, i64)> {
    let raw = value.get("@extra")?;
    let extra = raw
        .as_u64()
        .or_else(|| raw.as_i64().map(|v| v as u64))?;
    if extra & EXTRA_META_FULL == 0 {
        return None;
    }
    Some((
        extra & EXTRA_META_KIND_MASK,
        (extra & EXTRA_META_ID_MASK) as i64,
    ))
}

const DEFAULT_TELEGRAM_API_ID: &str = "38708022";
const DEFAULT_TELEGRAM_API_HASH: &str = "0d82dab78dc08e1393ee1e609c49b41d";

#[cfg(windows)]
use windows::{
    core::{PCSTR, PCWSTR},
    Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
    },
};

#[cfg(windows)]
extern "system" {
    fn FreeLibrary(hLibModule: windows::Win32::Foundation::HMODULE) -> i32;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramAccount {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub avatar_path: Option<String>,
    #[serde(default)]
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramStatus {
    pub mode: String,
    pub authorized: bool,
    pub auth_state: String,
    pub auth_hint: String,
    pub active_account_id: String,
    pub accounts: Vec<TelegramAccount>,
    /// TDLib connection state, canonical: "ready" | "connecting" |
    /// "connecting_to_proxy" | "updating" | "waiting_for_network" | …
    #[serde(default)]
    pub connection_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub my_user_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TelegramChat {
    pub id: String,
    pub title: String,
    pub initials: String,
    pub favorite: bool,
    pub order: i64,
    pub unread: u32,
    pub kind: String,
    pub preview: String,
    pub time: String,
    pub muted: bool,
    pub photo_file_id: Option<i32>,
    pub photo_path: Option<String>,
    /// Id of `last_message` when known — used as a mark-read fallback when the
    /// in-memory history window is empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<String>,
    pub user_id: Option<String>,
    pub status: Option<String>,
    pub is_forum: Option<bool>,
    pub member_count: Option<i32>,
    /// Online members right now (updateChatOnlineMemberCount); groups only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online_member_count: Option<i32>,
    pub linked_community_id: Option<String>,
    pub has_subchats: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_read_outbox_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_inbox_message_id: Option<String>,
    #[serde(default)]
    pub has_protected_content: bool,
    #[serde(default)]
    pub is_marked_unread: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramEntity {
    pub kind: String,
    pub offset: i32,
    pub length: i32,
    pub url: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramReactionItem {
    pub reaction_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_emoji_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_emoji_path: Option<String>,
    pub count: u32,
    pub is_chosen: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramMessage {
    pub id: String,
    pub from: String,
    /// Channel post signature, when Telegram provides an author label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_signature: Option<String>,
    pub text: String,
    pub entities: Option<Vec<TelegramEntity>>,
    pub time: String,
    pub reactions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reaction_items: Option<Vec<TelegramReactionItem>>,
    pub attachment: Option<String>,
    pub attachment_kind: Option<String>,
    pub attachment_file_id: Option<i32>,
    pub attachment_local_path: Option<String>,
    pub attachment_width: Option<i32>,
    pub attachment_height: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_duration: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_performer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_waveform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_file_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_local_path: Option<String>,
    pub sticker: Option<String>,
    pub reply_to_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_sender: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to_text: Option<String>,
    pub reply_markup: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i64>,
    /// TDLib album identifier shared by messages sent together.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_album_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_edited: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sending_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub views: Option<i64>,
    pub can_be_saved: bool,
    pub can_retry: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramSendRequest {
    pub chat_id: String,
    pub text: String,
    /// Optional TDLib text entities built by the frontend. Today only
    /// `mentionName` (user picked from the @ autocomplete who has no public
    /// username) is translated; anything else is dropped.
    pub entities: Option<Vec<Value>>,
    pub reply_to_message_id: Option<String>,
    pub reply_quote: Option<String>,
    pub reply_quote_position: Option<usize>,
    #[serde(alias = "threadId", alias = "topicId")]
    pub message_thread_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramMember {
    pub user_id: String,
    pub name: String,
    pub username: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramSendAttachmentRequest {
    pub chat_id: String,
    pub path: String,
    pub caption: Option<String>,
    pub reply_to_message_id: Option<String>,
    pub reply_quote: Option<String>,
    pub reply_quote_position: Option<usize>,
    #[serde(alias = "threadId", alias = "topicId")]
    pub message_thread_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramArchiveRequest {
    pub chat_id: String,
    pub archived: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramEditMessageRequest {
    pub chat_id: String,
    pub message_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramDeleteMessagesRequest {
    pub chat_id: String,
    pub message_ids: Vec<String>,
    /// Delete for every participant. Absent means for me only: the destructive
    /// choice has to be asked for.
    #[serde(default)]
    pub revoke: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramReactionRequest {
    pub chat_id: String,
    pub message_id: String,
    #[serde(default)]
    pub emoji: Option<String>,
    #[serde(default)]
    pub custom_emoji_id: Option<String>,
    #[serde(default)]
    pub reaction_type: Option<String>,
    #[serde(default)]
    pub remove: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramPinMessageRequest {
    pub chat_id: String,
    pub message_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramForwardMessagesRequest {
    pub to_chat_id: String,
    pub from_chat_id: String,
    pub message_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramDeleteChatHistoryRequest {
    pub chat_id: String,
    #[serde(default)]
    pub remove_from_chat_list: bool,
    #[serde(default)]
    pub revoke: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramCallbackQueryRequest {
    pub chat_id: String,
    pub message_id: String,
    pub data: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramForumTopicsRequest {
    pub chat_id: String,
    pub query: Option<String>,
    pub cursor: Option<ForumTopicsCursor>,
    #[serde(default)]
    pub linked_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForumTopicsCursor {
    pub date: i64,
    pub message_id: i64,
    pub topic_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramMuteRequest {
    pub chat_id: String,
    pub muted: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramPinChatRequest {
    pub chat_id: String,
    pub pinned: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramMarkUnreadRequest {
    pub chat_id: String,
    pub unread: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramChatActionRequest {
    pub chat_id: String,
    #[serde(alias = "threadId", alias = "topicId")]
    pub message_thread_id: Option<i64>,
    pub action: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramSearchMessagesRequest {
    pub chat_id: String,
    pub query: String,
    #[serde(alias = "threadId", alias = "topicId")]
    pub message_thread_id: Option<i64>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramAuthCode {
    pub code: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramPhone {
    pub phone_number: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramPassword {
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramEmail {
    pub email_address: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramEmailCode {
    pub code: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramRegistration {
    pub first_name: String,
    pub last_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TelegramConfig {
    pub api_id: String,
    pub api_hash: String,
    pub tdjson_path: String,
    pub proxy_type: Option<String>,
    pub proxy_host: Option<String>,
    pub proxy_port: Option<u16>,
    pub proxy_username: Option<String>,
    pub proxy_password: Option<String>,
    #[serde(default)]
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub accounts: Vec<TelegramAccount>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not", skip_deserializing)]
    pub api_hash_configured: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramDebugInfo {
    pub mode: String,
    pub authorized: bool,
    pub auth_state: String,
    pub auth_hint: String,
    pub config_path: String,
    pub config_exists: bool,
    pub tdjson_path: String,
    pub tdjson_exists: bool,
    pub api_id_configured: bool,
    pub api_hash_configured: bool,
    pub proxy_configured: bool,
    pub tdlib_data_dir: String,
}

#[derive(Clone)]
pub struct TelegramRuntime {
    inner: Arc<Mutex<TelegramInner>>,
}

/// Process-wide handle for background chat-cache flushing and lifecycle shutdown/suspend.
static TELEGRAM_RUNTIME_INNER: OnceLock<Arc<Mutex<TelegramInner>>> = OnceLock::new();
/// The user switched the module off; unlike `SHUTTING_DOWN` this one comes back.
static SUSPENDED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TelegramChatFolder {
    pub id: i32,
    pub title: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub unread: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TelegramFoldersSnapshot {
    pub folders: Vec<TelegramChatFolder>,
    #[serde(default)]
    pub main_chat_list_position: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedChatsSnapshot {
    account_id: String,
    chats: Vec<TelegramChat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedFoldersSnapshot {
    account_id: String,
    folders: Vec<TelegramChatFolder>,
    #[serde(default)]
    main_chat_list_position: usize,
}

fn chat_cache_key(account_id: &str) -> String {
    format!("chat_cache_v1:{account_id}")
}

fn folders_cache_key(account_id: &str) -> String {
    format!("folders_cache_v1:{account_id}")
}

fn save_cached_folders(account_id: &str, snap: &TelegramFoldersSnapshot) {
    let Some(db) = TELEGRAM_DB.get() else { return };
    if account_id.is_empty() {
        return;
    }
    let stored = CachedFoldersSnapshot {
        account_id: account_id.to_string(),
        folders: snap.folders.clone(),
        main_chat_list_position: snap.main_chat_list_position,
    };
    if let Ok(bytes) = serde_json::to_vec(&stored) {
        if let Err(error) = db.kv_set(&folders_cache_key(account_id), &bytes) {
            unidtk_api::log(format!("telegram: saving folders cache failed: {error}"));
        }
    }
}

fn clear_cached_folders(account_id: &str) {
    let Some(db) = TELEGRAM_DB.get() else { return };
    if account_id.is_empty() {
        return;
    }
    let stored = CachedFoldersSnapshot {
        account_id: account_id.to_string(),
        folders: Vec::new(),
        main_chat_list_position: 0,
    };
    if let Ok(bytes) = serde_json::to_vec(&stored) {
        let _ = db.kv_set(&folders_cache_key(account_id), &bytes);
    }
}

fn load_cached_folders_for(account_id: &str) -> Option<TelegramFoldersSnapshot> {
    let db = TELEGRAM_DB.get()?;
    let Ok(Some(bytes)) = db.kv_get(&folders_cache_key(account_id)) else {
        return None;
    };
    let Ok(stored) = serde_json::from_slice::<CachedFoldersSnapshot>(&bytes) else {
        return None;
    };
    if stored.account_id != account_id {
        return None;
    }
    Some(TelegramFoldersSnapshot {
        folders: stored.folders,
        main_chat_list_position: stored.main_chat_list_position,
    })
}

fn save_cached_chats(account_id: &str, mut chats: Vec<TelegramChat>) {
    let Some(db) = TELEGRAM_DB.get() else { return };
    if account_id.is_empty() {
        return;
    }
    chats = sorted_chats(chats);
    chats.truncate(CHAT_CACHE_LIMIT);
    let snap = CachedChatsSnapshot {
        account_id: account_id.to_string(),
        chats,
    };
    if let Ok(bytes) = serde_json::to_vec(&snap) {
        if let Err(error) = db.kv_set(&chat_cache_key(account_id), &bytes) {
            unidtk_api::log(format!("telegram: saving chat cache failed: {error}"));
        }
    }
}

fn clear_cached_chats(account_id: &str) {
    let Some(db) = TELEGRAM_DB.get() else { return };
    if account_id.is_empty() {
        return;
    }
    let snap = CachedChatsSnapshot {
        account_id: account_id.to_string(),
        chats: Vec::new(),
    };
    if let Ok(bytes) = serde_json::to_vec(&snap) {
        let _ = db.kv_set(&chat_cache_key(account_id), &bytes);
    }
}

static CACHE_RESTORE_GATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

fn cache_restore_gate() -> &'static (Mutex<bool>, Condvar) {
    CACHE_RESTORE_GATE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn mark_cache_restored() {
    let (lock, cvar) = cache_restore_gate();
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    *done = true;
    cvar.notify_all();
}

fn wait_for_cache_restore(budget: Duration) {
    let (lock, cvar) = cache_restore_gate();
    let deadline = Instant::now() + budget;
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let (next, _) = cvar.wait_timeout(done, rem).unwrap_or_else(|e| e.into_inner());
        done = next;
    }
}

/// Inserts cached top-50 chats from `redb` without running `Path::exists()` under `inner.lock()`.
/// Returns `(account_id, account_epoch, avatar_paths)` so missing local files can be pruned
/// asynchronously on a background thread without blocking cold startup (`tdlib/` may hold GBs).
fn restore_cached_chats_core(
    inner: &Arc<Mutex<TelegramInner>>,
    replace_existing: bool,
) -> Option<(String, u64, Vec<(String, String)>)> {
    let db = TELEGRAM_DB.get()?;
    let (account_id, account_epoch) = {
        let g = inner.lock().unwrap();
        (g.active_account_id.clone(), g.account_epoch)
    };
    if let Some(cached_folders) = load_cached_folders_for(&account_id) {
        let mut g = inner.lock().unwrap();
        if g.active_account_id == account_id
            && g.account_epoch == account_epoch
            && (replace_existing || g.folders.is_empty())
        {
            g.folders = cached_folders.folders;
            g.main_chat_list_position = cached_folders.main_chat_list_position;
        }
    }
    let Ok(Some(bytes)) = db.kv_get(&chat_cache_key(&account_id)) else {
        return None;
    };
    let Ok(snap) = serde_json::from_slice::<CachedChatsSnapshot>(&bytes) else {
        return None;
    };
    if snap.account_id != account_id || snap.chats.is_empty() {
        return None;
    }
    let mut avatar_paths: Vec<(String, String)> = Vec::new();
    let restored = {
        let mut g = inner.lock().unwrap();
        if g.active_account_id != account_id
            || g.account_epoch != account_epoch
            || (!replace_existing && !g.chats.is_empty())
        {
            return None;
        }
        if replace_existing {
            g.chats.clear();
            g.cached_only_ids.clear();
            g.chat_titles_by_id.clear();
        }
        let mut count = 0usize;
        for chat in snap.chats.into_iter().take(CHAT_CACHE_LIMIT) {
            if let Some(ref p) = chat.photo_path {
                avatar_paths.push((chat.id.clone(), p.clone()));
            }
            if let Ok(id) = chat.id.parse::<i64>() {
                g.chat_titles_by_id.insert(id, chat.title.clone());
            }
            g.cached_only_ids.insert(chat.id.clone());
            g.chats.insert(chat.id.clone(), chat);
            count += 1;
        }
        if count > 0 {
            g.chats_cached_account = Some(account_id.clone());
        }
        count
    };
    if restored > 0 {
        unidtk_api::log(format!("telegram: restored {restored} cached chat(s) from redb"));
        Some((account_id, account_epoch, avatar_paths))
    } else {
        None
    }
}

fn prune_missing_cached_avatars(
    inner: &Arc<Mutex<TelegramInner>>,
    account_id: String,
    account_epoch: u64,
    avatar_paths: Vec<(String, String)>,
) {
    if avatar_paths.is_empty() {
        return;
    }
    // Check filesystem completely OUTSIDE `inner.lock()` (cold NTFS MFT on large tdlib dirs).
    let missing: Vec<String> = avatar_paths
        .into_iter()
        .filter(|(_, p)| !std::path::Path::new(p).exists())
        .map(|(chat_id, _)| chat_id)
        .collect();
    if missing.is_empty() {
        return;
    }
    let mut cleared = 0usize;
    {
        let mut g = inner.lock().unwrap();
        if g.active_account_id != account_id || g.account_epoch != account_epoch {
            return;
        }
        for chat_id in missing {
            if !g.cached_only_ids.contains(&chat_id) {
                continue;
            }
            if let Some(chat) = g.chats.get_mut(&chat_id) {
                if chat.photo_path.is_some() {
                    chat.photo_path = None;
                    cleared += 1;
                }
            }
        }
    }
    if cleared > 0 {
        unidtk_api::emit("telegram-chat-update", json!({ "source": "cache-prune" }));
    }
}

fn restore_cached_chats(inner: &Arc<Mutex<TelegramInner>>) {
    if let Some((account_id, epoch, paths)) = restore_cached_chats_core(inner, false) {
        let inner_bg = Arc::clone(inner);
        let _ = std::thread::Builder::new()
            .name("tg-avatar-check".into())
            .spawn(move || prune_missing_cached_avatars(&inner_bg, account_id, epoch, paths));
    }
    mark_cache_restored();
}

fn restore_cached_chats_async(inner: Arc<Mutex<TelegramInner>>) {
    let inner_bg = Arc::clone(&inner);
    if std::thread::Builder::new()
        .name("tg-cache-restore".into())
        .spawn(move || {
            let outcome = restore_cached_chats_core(&inner_bg, false);
            mark_cache_restored();
            if let Some((account_id, epoch, paths)) = outcome {
                unidtk_api::emit("telegram-chat-update", json!({ "source": "cache" }));
                prune_missing_cached_avatars(&inner_bg, account_id, epoch, paths);
            }
        })
        .is_err()
    {
        restore_cached_chats(&inner);
    }
}

pub(crate) fn reload_cached_chats_into_host(inner: &Arc<Mutex<TelegramInner>>) {
    let config = load_config();
    let active = config.active_account_id.unwrap_or_else(|| "default".into());
    {
        let mut g = inner.lock().unwrap();
        if g.active_account_id != active {
            g.active_account_id = active;
            g.account_epoch = g.account_epoch.wrapping_add(1);
        }
    }
    if let Some((account_id, epoch, paths)) = restore_cached_chats_core(inner, true) {
        let inner_bg = Arc::clone(inner);
        let _ = std::thread::Builder::new()
            .name("tg-avatar-check".into())
            .spawn(move || prune_missing_cached_avatars(&inner_bg, account_id, epoch, paths));
    }
    mark_cache_restored();
}

#[derive(Default)]
struct ChatUpdateBatch {
    dirty: bool,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    last_cache_save: Option<Instant>,
    worker_started: bool,
}

static CHAT_UPDATE_BATCH: OnceLock<(Mutex<ChatUpdateBatch>, Condvar)> = OnceLock::new();

fn chat_update_batch_pair() -> &'static (Mutex<ChatUpdateBatch>, Condvar) {
    CHAT_UPDATE_BATCH.get_or_init(|| (Mutex::new(ChatUpdateBatch::default()), Condvar::new()))
}

fn schedule_chat_update_emit(inner: &Arc<Mutex<TelegramInner>>) {
    let _ = TELEGRAM_RUNTIME_INNER.set(Arc::clone(inner));
    let (lock, cvar) = chat_update_batch_pair();
    let should_spawn = {
        let mut b = lock.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        b.dirty = true;
        b.first_at.get_or_insert(now);
        b.last_at = Some(now);
        if b.worker_started {
            false
        } else {
            b.worker_started = true;
            true
        }
    };
    cvar.notify_all();
    if should_spawn {
        if std::thread::Builder::new()
            .name("unidtk-tg-chat-emit".into())
            .spawn(chat_update_emit_worker)
            .is_err()
        {
            let mut b = lock.lock().unwrap_or_else(|e| e.into_inner());
            b.worker_started = false;
        }
    }
}

fn chat_update_emit_worker() {
    let (lock, cvar) = chat_update_batch_pair();
    loop {
        let save_cache = {
            let mut b = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !b.dirty && !SHUTTING_DOWN.load(Ordering::SeqCst) {
                b = cvar.wait(b).unwrap_or_else(|e| e.into_inner());
            }
            if SHUTTING_DOWN.load(Ordering::SeqCst) {
                break;
            }
            loop {
                let now = Instant::now();
                let quiet_at = b.last_at.unwrap_or(now) + CHAT_UPDATE_COALESCE;
                let cap_at = b.first_at.unwrap_or(now) + CHAT_UPDATE_MAX_HOLD;
                let target = quiet_at.min(cap_at);
                if now >= target || SHUTTING_DOWN.load(Ordering::SeqCst) {
                    break;
                }
                let (next, _) = cvar.wait_timeout(b, target.saturating_duration_since(now)).unwrap_or_else(|e| e.into_inner());
                b = next;
            }
            if SHUTTING_DOWN.load(Ordering::SeqCst) {
                break;
            }
            b.dirty = false;
            b.first_at = None;
            b.last_at = None;
            let should_save = b
                .last_cache_save
                .map_or(true, |t| t.elapsed() >= CHAT_CACHE_SAVE_INTERVAL);
            if should_save {
                b.last_cache_save = Some(Instant::now());
            }
            should_save
        };
        unidtk_api::emit("telegram-chat-update", Value::Null);
        if save_cache {
            if let Some(inner) = TELEGRAM_RUNTIME_INNER.get() {
                let snap = {
                    let mut g = inner.lock().unwrap();
                    // Never persist a partially reconciled cache snapshot while unconfirmed
                    // `cached_only_ids` remain, so stale/foreign chats cannot re-poison redb.
                    if g.authorized
                        && g.chats_cache_dirty
                        && !g.chats.is_empty()
                        && g.cached_only_ids.is_empty()
                    {
                        g.chats_cache_dirty = false;
                        Some((g.active_account_id.clone(), g.chats.values().cloned().collect::<Vec<_>>()))
                    } else {
                        None
                    }
                };
                if let Some((account_id, chats)) = snap {
                    save_cached_chats(&account_id, chats);
                }
            }
        }
    }
}

fn is_waiting_user_auth(auth_state: &str) -> bool {
    matches!(
        auth_state,
        "WaitPhoneNumber"
            | "WaitCode"
            | "WaitPassword"
            | "WaitEmailAddress"
            | "WaitEmailCode"
            | "WaitRegistration"
            | "WaitOtherDeviceConfirmation"
            | "missing_config"
    )
}

pub(crate) fn is_config_tdlib_ready(config: &TelegramConfig) -> bool {
    let api_id = std::env::var("TELEGRAM_API_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.api_id.clone())
        .parse::<i32>()
        .ok();
    let api_hash = std::env::var("TELEGRAM_API_HASH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.api_hash.clone());
    api_id.is_some() && !api_hash.trim().is_empty()
}

fn configured_tdlib_ready() -> bool {
    is_config_tdlib_ready(&load_config())
}

static TD_PRESTART_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn prestart_tdlib_async(inner: Arc<Mutex<TelegramInner>>) {
    if SUSPENDED.load(Ordering::SeqCst)
        || SHUTTING_DOWN.load(Ordering::SeqCst)
        || !configured_tdlib_ready()
    {
        return;
    }
    if inner.lock().unwrap().td.is_some() {
        return;
    }
    if TD_PRESTART_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    if std::thread::Builder::new()
        .name("unidtk-tg-start".into())
        .spawn(move || {
            let res = ensure_started(&inner);
            TD_PRESTART_IN_FLIGHT.store(false, Ordering::Release);
            let status = match res {
                Ok(status) => status,
                Err(error) => {
                    let mut g = inner.lock().unwrap();
                    g.remember_error(error);
                    g.status()
                }
            };
            if let Ok(payload) = serde_json::to_value(&status) {
                unidtk_api::emit("telegram-status-update", payload);
            }
        })
        .is_err()
    {
        TD_PRESTART_IN_FLIGHT.store(false, Ordering::Release);
    }
}

impl TelegramRuntime {
    fn from_config(config: &TelegramConfig) -> Self {
        let inner = Arc::new(Mutex::new(TelegramInner::mock_with_config(config)));
        let _ = TELEGRAM_RUNTIME_INNER.set(Arc::clone(&inner));
        Self { inner }
    }
}

impl Default for TelegramRuntime {
    fn default() -> Self {
        Self::from_config(&load_config())
    }
}

pub(crate) struct TelegramInner {
    mode: String,
    authorized: bool,
    auth_state: String,
    auth_hint: String,
    td: Option<Arc<TdJson>>,
    /// Instant of the last failed `TdJson::load` attempt; used to backoff
    /// retries while the frontend polls `status()` every ~750ms.
    last_td_load_failure: Option<Instant>,
    chats: HashMap<String, TelegramChat>,
    /// Chats currently in TDLib's Archive list. This is kept separate from Main
    /// so list updates can move a chat without losing its message/topic state.
    archived_chats: HashMap<String, TelegramChat>,
    /// Scope maintained from TDLib chat & supergroup updates.
    supergroup_chats: HashMap<i64, String>,
    group_forums: HashMap<i64, bool>,
    group_links: HashMap<i64, (Option<i64>, Option<i64>)>,
    /// Ordered explicit chat IDs from updateCommunityFullInfo.
    community_members: HashMap<i64, Vec<i64>>,
    /// User's real Telegram chat folders from TDLib `updateChatFolders`, in Telegram order.
    folders: Vec<TelegramChatFolder>,
    /// 0-based index where Telegram's "All Chats" tab sits among `folders`.
    main_chat_list_position: usize,
    /// folder_id -> unread unmuted chat count from `updateUnreadChatCount`.
    folder_unread: HashMap<i32, u32>,
    /// folder_id -> (chat_id -> (order, is_pinned)) from `chatListFolder` positions.
    folder_positions: HashMap<i32, HashMap<String, (i64, bool)>>,
    /// Folder ids whose `loadChats(chatListFolder)` already reached TDLib 404.
    folder_chats_exhausted: HashSet<i32>,
    /// Message history cache. Keyed by `chat_id` for the main chat and by
    /// `chat_id::<thread_id>` for forum topic threads so topic history never
    /// mixes with the general chat (see `cache_key_for`).
    messages: HashMap<String, Vec<TelegramMessage>>,
    /// user_id → display name ("first_name last_name", trimmed).
    users: HashMap<i64, String>,
    /// user_id → status string ("online", "recently", "last_week", "last_month", "was_online:<ts>").
    user_statuses: HashMap<i64, String>,
    /// basic_group_id → member_count, from updateBasicGroup / getBasicGroup(FullInfo).
    /// TDLib never puts member_count on the chat object itself.
    basic_group_members: HashMap<i64, i32>,
    /// supergroup_id → member_count, from updateSupergroup(FullInfo) / getSupergroup(FullInfo).
    supergroup_members: HashMap<i64, i32>,
    /// chat_id → online member count, from updateChatOnlineMemberCount.
    chat_online_counts: HashMap<String, i32>,
    /// chat_id → basic_group_id, recorded when the chat is parsed.
    chat_basic_group_ids: HashMap<String, i64>,
    /// chat_id → supergroup_id (reverse of `supergroup_chats`, for enrichment).
    chat_supergroup_ids: HashMap<String, i64>,
    /// basic_group_id → chat_id (mirror of `supergroup_chats` for basic groups).
    basic_group_chats: HashMap<i64, String>,
    /// chat_id → title (secondary to `chats`; used for channel senders).
    chat_titles_by_id: HashMap<i64, String>,
    chats_exhausted: bool,
    archive_chats_exhausted: bool,
    next_extra: u64,
    /// File ids with an in-flight async `downloadFile` (synchronous: false),
    /// mapped to when the request was queued. Prevents duplicate TDLib requests
    /// from chat-parse + frontend retries; entries older than
    /// [`DOWNLOAD_STALE_SECS`] are treated as stale and allow a fresh request.
    downloading_files: HashMap<i32, Instant>,
    /// `file_id` → (`chat_id`, `message_id`) for message-attachment downloads
    /// kicked off via `download_file`, so `handle_file_update` can emit
    /// `telegram-attachment-ready` without relying solely on a full messages scan.
    attachment_file_owners: HashMap<i32, (String, String, Option<i64>)>,
    /// @extra → oneshot sender for in-flight `td_request` waiters.
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    /// Last TDLib connection state, canonical: "ready" | "connecting" |
    /// "connecting_to_proxy" | "updating" | "waiting_for_network".
    /// Fed by `updateConnectionState`; used to surface network trouble and to
    /// re-apply the proxy when the connection gets stuck connecting.
    connection_state: String,
    /// When the connection last entered a connecting state — used to detect a
    /// stuck connection and re-apply the configured proxy (see
    /// `on_connection_state_changed`).
    connecting_since: Option<Instant>,
    /// id of the TDLib proxy record created for the current client (from the
    /// `addedProxy` reply). Reset whenever the client is recreated or the
    /// account changes — stale ids answer `Unknown proxy identifier`.
    active_proxy_id: Option<i32>,
    /// Endpoint identity of `active_proxy_id`; `enableProxy` is only allowed
    /// while it matches the configured endpoint.
    active_proxy_key: Option<String>,
    /// `@extra`/kind/sent-at of the in-flight proxy command, so its reply can
    /// be correlated on the receiver thread without ever blocking it.
    proxy_cmd_extra: Option<u64>,
    proxy_cmd_kind: Option<&'static str>,
    proxy_cmd_sent_at: Option<Instant>,
    /// Stuck-connection heal bookkeeping (see `on_connection_state_changed`).
    proxy_heal_attempt: u32,
    proxy_heal_next_at: Option<Instant>,
    /// When the TDLib client was created; gates the heal grace period.
    client_started_at: Option<Instant>,
    /// Chat currently opened via TDLib `openChat` (required for read receipts
    /// and live updates to sync to Telegram servers / other devices).
    open_chat_id: Option<String>,
    active_account_id: String,
    my_user_id: Option<i64>,
    /// custom_emoji_id (string) -> local path to thumbnail / sticker image file
    custom_emojis: HashMap<String, String>,
    /// file_id (i32) -> list of custom_emoji_ids waiting for this download to finish
    custom_emoji_file_waiters: HashMap<i32, Vec<String>>,
    /// custom_emoji_id -> Instant when download was requested (debounce in-flight requests)
    custom_emojis_in_flight: HashMap<String, Instant>,
    /// @extra -> list of custom_emoji_ids requested in this batch
    custom_emoji_requests: HashMap<u64, Vec<String>>,
    /// chat_id → Instant of the last throttled pin-request error log line.
    pinned_error_log_at: HashMap<String, Instant>,
    /// Set to stop the dedicated TDLib receiver thread.
    receiver_shutdown: Arc<AtomicBool>,
    receiver_handle: Option<JoinHandle<()>>,
    /// Account id whose `redb` cached top chats are currently loaded in `chats`.
    chats_cached_account: Option<String>,
    /// Chat ids restored from `redb` cache that have not yet been confirmed by TDLib.
    cached_only_ids: HashSet<String>,
    /// Set whenever `chats` changes so the coalescer flushes a top-50 snapshot to `redb`.
    chats_cache_dirty: bool,
    /// Pending coalesced `telegram-chat-update` signal produced while handling an update.
    pending_chat_emit: bool,
    /// Monotonic counter bumped on every account switch/add to guard async cache pruning against ABA races.
    account_epoch: u64,
}

impl TelegramInner {
    #[allow(dead_code)]
    fn mock() -> Self {
        Self::mock_with_config(&load_config())
    }

    fn mock_with_config(config: &TelegramConfig) -> Self {
        let active_account_id = config
            .active_account_id
            .clone()
            .unwrap_or_else(|| "default".into());
        Self {
            mode: "mock".into(),
            authorized: false,
            auth_state: "mock".into(),
            auth_hint:
                "TDLib is not started. Set TDJSON_PATH, TELEGRAM_API_ID and TELEGRAM_API_HASH."
                    .into(),
            td: None,
            last_td_load_failure: None,
            chats: HashMap::new(),
            archived_chats: HashMap::new(),
            supergroup_chats: HashMap::new(),
            group_forums: HashMap::new(),
            group_links: HashMap::new(),
            community_members: HashMap::new(),
            folders: Vec::new(),
            main_chat_list_position: 0,
            folder_unread: HashMap::new(),
            folder_positions: HashMap::new(),
            folder_chats_exhausted: HashSet::new(),
            messages: HashMap::new(),
            users: HashMap::new(),
            user_statuses: HashMap::new(),
            basic_group_members: HashMap::new(),
            supergroup_members: HashMap::new(),
            chat_online_counts: HashMap::new(),
            chat_basic_group_ids: HashMap::new(),
            chat_supergroup_ids: HashMap::new(),
            basic_group_chats: HashMap::new(),
            chat_titles_by_id: HashMap::new(),
            chats_exhausted: false,
            archive_chats_exhausted: false,
            next_extra: 1,
            downloading_files: HashMap::new(),
            attachment_file_owners: HashMap::new(),
            pending: Arc::new(Mutex::new(HashMap::new())),
            connection_state: "initializing".into(),
            connecting_since: None,
            active_proxy_id: None,
            active_proxy_key: None,
            proxy_cmd_extra: None,
            proxy_cmd_kind: None,
            proxy_cmd_sent_at: None,
            proxy_heal_attempt: 0,
            proxy_heal_next_at: None,
            client_started_at: None,
            open_chat_id: None,
            active_account_id,
            my_user_id: None,
            custom_emojis: HashMap::new(),
            custom_emoji_file_waiters: HashMap::new(),
            custom_emojis_in_flight: HashMap::new(),
            custom_emoji_requests: HashMap::new(),
            pinned_error_log_at: HashMap::new(),
            receiver_shutdown: Arc::new(AtomicBool::new(false)),
            receiver_handle: None,
            chats_cached_account: None,
            cached_only_ids: HashSet::new(),
            chats_cache_dirty: false,
            pending_chat_emit: false,
            account_epoch: 0,
        }
    }

    /// True if a non-stale download is already in flight for `file_id`.
    fn download_in_flight(&self, file_id: i32) -> bool {
        match self.downloading_files.get(&file_id) {
            Some(started) => started.elapsed() < Duration::from_secs(DOWNLOAD_STALE_SECS),
            None => false,
        }
    }

    fn emit(&self, event: &str, payload: impl Serialize + Clone) {
        // Through the contract rather than straight to Tauri: the kernel's emitter feeds
        // both doors, so these events reach the WebSocket client too. One helper covers
        // every Telegram event.
        unidtk_api::emit(
            event,
            serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null),
        );
    }

    fn folders_snapshot(&self) -> TelegramFoldersSnapshot {
        let folders = self
            .folders
            .iter()
            .map(|f| {
                let mut item = f.clone();
                if let Some(&u) = self.folder_unread.get(&f.id) {
                    item.unread = u;
                }
                item
            })
            .collect();
        TelegramFoldersSnapshot {
            folders,
            main_chat_list_position: self.main_chat_list_position,
        }
    }

    fn clear_folder_runtime_state(&mut self, clear_list: bool) {
        self.folder_positions.clear();
        self.folder_chats_exhausted.clear();
        self.folder_unread.clear();
        if clear_list {
            self.folders.clear();
            self.main_chat_list_position = 0;
            self.supergroup_chats.clear();
            self.group_forums.clear();
            self.group_links.clear();
            self.community_members.clear();
        }
    }

    fn record_single_folder_position(&mut self, chat_id: &str, position: &Value) {
        let Some(list) = position.get("list") else { return };
        if list.get("@type").and_then(Value::as_str) != Some("chatListFolder") {
            return;
        }
        let Some(folder_id) = list.get("chat_folder_id").and_then(Value::as_i64).map(|v| v as i32) else {
            return;
        };
        let order = json_i64(position.get("order")).unwrap_or(0);
        if order == 0 {
            if let Some(map) = self.folder_positions.get_mut(&folder_id) {
                map.remove(chat_id);
            }
        } else {
            let pinned = position.get("is_pinned").and_then(Value::as_bool).unwrap_or(false);
            self.folder_positions
                .entry(folder_id)
                .or_default()
                .insert(chat_id.to_string(), (order, pinned));
        }
    }

    fn record_folder_positions(&mut self, chat_id: &str, positions: &[Value]) {
        for pos in positions {
            self.record_single_folder_position(chat_id, pos);
        }
    }

    fn status(&self) -> TelegramStatus {
        let mut config = load_config();
        for acc in &mut config.accounts {
            acc.is_active = acc.id == self.active_account_id;
        }
        TelegramStatus {
            mode: self.mode.clone(),
            authorized: self.authorized,
            auth_state: self.auth_state.clone(),
            auth_hint: self.auth_hint.clone(),
            active_account_id: self.active_account_id.clone(),
            accounts: config.accounts,
            connection_state: self.connection_state.clone(),
            my_user_id: self.my_user_id.map(|id| id.to_string()),
        }
    }

    fn remember_error(&mut self, error: impl Into<String>) {
        let error = error.into();
        self.mode = "tdlib".into();
        self.authorized = false;
        self.auth_state = "error".into();
        self.auth_hint = error.clone();
        unidtk_api::log(format!("telegram: {error}"));
    }

    /// Inform TDLib the user opened `chat_id`. Closes any previously open chat.
    /// TDLib docs: openChat/closeChat + viewMessages are required for read
    /// receipts to reach Telegram servers (and therefore other devices).
    fn open_chat(&mut self, chat_id: &str) {
        let cid = parse_chat_id(chat_id);
        if cid == 0 {
            return;
        }
        if self.open_chat_id.as_deref() == Some(chat_id) {
            return;
        }
        if let Some(prev) = self.open_chat_id.take() {
            if let Err(error) = self.send(json!({
                "@type": "closeChat",
                "chat_id": parse_chat_id(&prev)
            })) {
                unidtk_api::log(format!("telegram: closeChat({prev}) failed: {error}"));
            }
        }
        if let Err(error) = self.send(json!({
            "@type": "openChat",
            "chat_id": cid
        })) {
            unidtk_api::log(format!("telegram: openChat({chat_id}) failed: {error}"));
            return;
        }
        self.open_chat_id = Some(chat_id.to_string());
        // Refresh presence / member counts for the opened chat; the replies
        // arrive as direct objects in handle_update.
        self.fetch_chat_metadata(chat_id);
    }

    fn close_chat(&mut self, chat_id: Option<&str>) {
        let Some(open) = self.open_chat_id.clone() else {
            return;
        };
        if let Some(want) = chat_id {
            if open != want {
                return;
            }
        }
        if let Err(error) = self.send(json!({
            "@type": "closeChat",
            "chat_id": parse_chat_id(&open)
        })) {
            unidtk_api::log(format!("telegram: closeChat({open}) failed: {error}"));
        }
        self.open_chat_id = None;
        // Drop closed chat history from RAM; TDLib's SQLite message DB serves it back quickly if reopened.
        let thread_prefix = format!("{open}::");
        self.messages
            .retain(|key, _| key != &open && !key.starts_with(&thread_prefix));
        if self.messages.capacity() > 16 && self.messages.len() <= 4 {
            self.messages.shrink_to_fit();
        }
    }

    /// Mark inbox messages as read and push the receipt to Telegram servers.
    /// Uses `openChat` + `viewMessages(source=chatHistory, force_read=true)`.
    fn mark_messages_read(&mut self, chat_id: &str, messages: &[TelegramMessage]) {
        let cid = parse_chat_id(chat_id);
        if cid == 0 {
            return;
        }

        // Collect valid server/local message ids from our cache. Prefer the
        // highest id (viewMessages marks everything up to max_id as read).
        let mut message_ids: Vec<i64> = messages
            .iter()
            .filter_map(|message| message.id.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .collect();
        message_ids.sort_unstable();
        message_ids.dedup();

        // If the cache is empty/stale, still try the chat's last_message id so
        // "Mark as read" / open-chat without a history load still syncs.
        if let Some(last_id) = self
            .chats
            .get(chat_id)
            .and_then(|chat| chat.last_message_id.as_ref())
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
        {
            if !message_ids.contains(&last_id) {
                message_ids.push(last_id);
                message_ids.sort_unstable();
            }
        }

        if message_ids.is_empty() {
            unidtk_api::log(format!(
                "telegram: mark_read skipped for {chat_id}: no message ids"
            ));
            return;
        }

        // Keep only the newest few ids — enough for max_id / force_read, avoids
        // huge vectors when the per-chat cache holds hundreds of messages.
        let view_ids: Vec<i64> = if message_ids.len() > 20 {
            message_ids[message_ids.len() - 20..].to_vec()
        } else {
            message_ids
        };

        // Open the chat first so TDLib treats the view as chat-history source
        // even if `source` is guessed; force_read still covers closed chats.
        self.open_chat(chat_id);

        if let Err(error) = self.send(json!({
            "@type": "viewMessages",
            "chat_id": cid,
            "message_ids": view_ids,
            "source": { "@type": "messageSourceChatHistory" },
            "force_read": true
        })) {
            unidtk_api::log(format!(
                "telegram: viewMessages({chat_id}) failed: {error}"
            ));
        }

        // Clear the manual "marked as unread" flag if the user had set it.
        if let Err(error) = self.send(json!({
            "@type": "toggleChatIsMarkedAsUnread",
            "chat_id": cid,
            "is_marked_as_unread": false
        })) {
            unidtk_api::log(format!(
                "telegram: toggleChatIsMarkedAsUnread({chat_id}) failed: {error}"
            ));
        }
    }

    /// Insert a just-sent message if updateNewMessage has not already stored it.
    fn store_sent_message(
        &mut self,
        chat_id: String,
        message: TelegramMessage,
    ) -> TelegramMessage {
        let list = self.messages.entry(chat_id).or_default();
        if !message.id.is_empty() && list.iter().any(|existing| existing.id == message.id) {
            return message;
        }
        list.push(message.clone());
        trim_messages_to_cap(list, MAX_CACHED_MESSAGES_PER_CHAT);
        message
    }

    /// Drop in-flight proxy-command bookkeeping (reply arrived or client died).
    fn clear_proxy_cmd(&mut self) {
        self.proxy_cmd_extra = None;
        self.proxy_cmd_kind = None;
        self.proxy_cmd_sent_at = None;
    }

    /// True when `value` is the reply to the currently tracked proxy command.
    fn is_proxy_cmd_reply(&self, value: &Value) -> bool {
        let extra = value
            .get("@extra")
            .and_then(|e| e.as_u64().or_else(|| e.as_i64().map(|v| v as u64)));
        matches!((extra, self.proxy_cmd_extra), (Some(a), Some(b)) if a == b)
    }

    /// Forget everything that belongs to the previous TDLib client.
    fn reset_proxy_client_state(&mut self) {
        self.active_proxy_id = None;
        self.active_proxy_key = None;
        self.clear_proxy_cmd();
        self.connecting_since = None;
        self.proxy_heal_attempt = 0;
        self.proxy_heal_next_at = None;
        self.client_started_at = None;
    }

    /// Fire-and-forget proxy command with `@extra` correlation. Never waits:
    /// `apply_proxy_config` runs both on the receiver thread and under the
    /// inner mutex, so a synchronous `td_request` here would self-deadlock.
    fn send_proxy_cmd(&mut self, kind: &'static str, mut request: Value) -> Result<(), String> {
        if self.proxy_cmd_extra.is_some() {
            let fresh = self
                .proxy_cmd_sent_at
                .map(|t| t.elapsed() < Duration::from_secs(10))
                .unwrap_or(false);
            if fresh {
                // One proxy command is already in flight; its reply decides the
                // next step. Dropping the duplicate avoids add/enable churn.
                return Ok(());
            }
            self.clear_proxy_cmd();
        }
        let extra = self.alloc_extra();
        request["@extra"] = json!(extra);
        self.proxy_cmd_extra = Some(extra);
        self.proxy_cmd_kind = Some(kind);
        self.proxy_cmd_sent_at = Some(Instant::now());
        if let Err(error) = self.send(request) {
            self.clear_proxy_cmd();
            return Err(error);
        }
        Ok(())
    }

    /// `disableProxy` is safe to repeat and needs no correlation.
    fn send_disable_proxy(&mut self) -> Result<(), String> {
        self.send(json!({"@type": "disableProxy"}))
    }

    /// Prefer enabling the known proxy record (no new entry, no churn); add (or
    /// re-add) it when there is no matching record. TDLib `addProxy` is
    /// idempotent for an identical endpoint — it returns the same id.
    fn enable_or_add_proxy(
        &mut self,
        server: &str,
        port: u16,
        kind: Value,
        key: String,
    ) -> Result<(), String> {
        if let (Some(id), Some(active_key)) =
            (self.active_proxy_id, self.active_proxy_key.as_deref())
        {
            if active_key == key {
                return self
                    .send_proxy_cmd("enableProxy", json!({"@type": "enableProxy", "proxy_id": id}));
            }
        }
        self.send_proxy_cmd("addProxy", add_proxy_request(server, port, kind, true))
    }

    /// Apply the effective proxy mode (`none`, `socks5`, or `http`) to TDLib.
    fn apply_proxy_config(&mut self, config: &TelegramConfig) -> Result<(), String> {
        let proxy_type = normalize_proxy_type(config.proxy_type.as_deref());
        if proxy_type == "none" {
            unidtk_api::log("telegram: proxy mode none → disableProxy");
            return self.send_disable_proxy();
        }

        let host = config
            .proxy_host
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
        let Some(port) = config.proxy_port else {
            return Ok(());
        };
        if host.is_empty() || port == 0 {
            return Ok(());
        }

        let username = config.proxy_username.as_deref().unwrap_or("").to_string();
        let password = config.proxy_password.as_deref().unwrap_or("").to_string();
        let (kind, key) = match proxy_type.as_str() {
            "http" => (
                http_proxy_type(&username, &password),
                proxy_endpoint_key("http", &username, &host, port),
            ),
            "socks5" | "socks" => (
                socks5_proxy_type(&username, &password),
                proxy_endpoint_key("socks5", &username, &host, port),
            ),
            _ => return Ok(()),
        };
        self.enable_or_add_proxy(&host, port, kind, key)
    }

    fn send(&mut self, mut request: Value) -> Result<(), String> {
        if request.get("@extra").is_none() {
            request["@extra"] = json!(self.alloc_extra());
        }
        let td = self
            .td
            .as_ref()
            .ok_or_else(|| "TDLib is not loaded".to_string())?;
        td.send(&request.to_string())
    }

    fn handle_update(&mut self, value: Value) {
        match value.get("@type").and_then(Value::as_str) {
            Some("updateAuthorizationState") => self.handle_auth(value.get("authorization_state")),
            // Connection health: TDLib reports Ready / Connecting /
            // ConnectingToProxy / Updating / WaitingForNetwork. The state is
            // normalized and surfaced to the UI so messages stop silently
            // hanging; a stuck Connecting triggers the proxy heal (with backoff).
            Some("updateConnectionState") => {
                let raw = value
                    .get("state")
                    .and_then(|s| s.get("@type"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let state = normalize_connection_state(raw);
                let previous = self.connection_state.clone();
                self.connection_state = state.to_string();
                unidtk_api::log(format!(
                    "telegram: connection state {} -> {}",
                    previous, state
                ));
                self.emit("telegram-connection-state", json!({ "state": state }));
                self.on_connection_state_changed(state);
            }
            // Only these update types actually change chat-list data (title,
            // last message, unread count, order, mute state). TDLib emits many
            // other update types continuously even at rest (presence pings,
            // connection state, options, file progress, ...); emitting
            // "telegram-chat-update" for those too forced the frontend to
            // rebuild the whole widget roughly once a second, which reset the
            // avatar cache (unscrollable list, composer losing focus) and
            // fought the message scroll position on every open chat.
            Some("updateNewChat")
            | Some("updateChatTitle")
            | Some("updateChatLastMessage")
            | Some("updateChatReadInbox")
            | Some("updateChatHasProtectedContent")
            | Some("updateChatPosition")
            | Some("updateChatNotificationSettings")
            | Some("updateChatViewAsTopics") => {
                self.handle_chat_update(value);
                self.pending_chat_emit = true;
            }
            Some("updateForumTopicInfo") | Some("updateForumTopic") => {
                let info = value.get("info").unwrap_or(&value);
                let chat_id = info.get("chat_id").map(td_id_to_string);
                if let (Some(chat), Some(topic)) = (chat_id, json_i64(info.get("forum_topic_id"))) {
                    if self.open_chat_id.as_deref() == Some(chat.as_str()) && topic > 0 {
                        self.emit("telegram-topic-update", json!({
                            "accountId": self.active_account_id, "chatId":chat, "topicId":topic,
                            "name":info.get("name"), "closed":info.get("is_closed"),
                            "hidden":info.get("is_hidden"), "pinned":value.get("is_pinned")
                        }));
                    }
                }
            }
            Some("updateChatPermissions") => {
                if let Some(chat) = value.get("chat_id").map(td_id_to_string) {
                    if self.open_chat_id.as_deref() == Some(chat.as_str()) {
                        self.emit("telegram-access-update", json!({
                            "accountId":self.active_account_id, "chatId":chat
                        }));
                    }
                }
            }
            Some("updateCommunityFullInfo") => {
                if let Some((id, members)) = community_full_update(&value) {
                    if self.community_members.get(&id) != Some(&members) {
                        self.community_members.insert(id, members);
                        self.pending_chat_emit = true;
                    }
                }
            }
            Some("updateSupergroup") => {
                self.handle_supergroup(&value["supergroup"]);
            }
            Some("updateSupergroupFullInfo") => {
                if let Some(group_id) = json_i64(value.get("supergroup_id")) {
                    self.handle_supergroup_full_info(group_id, &value["supergroup_full_info"]);
                }
            }
            Some("updateBasicGroup") => {
                self.handle_basic_group(&value["basic_group"]);
            }
            Some("updateBasicGroupFullInfo") => {
                if let Some(group_id) = json_i64(value.get("basic_group_id")) {
                    self.handle_basic_group_full_info(group_id, &value["basic_group_full_info"]);
                }
            }
            Some("updateChatOnlineMemberCount") => {
                let chat_id = value.get("chat_id").map(td_id_to_string).unwrap_or_default();
                let online = json_i64(value.get("online_member_count")).unwrap_or(-1) as i32;
                if !chat_id.is_empty() && online >= 0 {
                    self.handle_chat_online_count(&chat_id, online);
                }
            }
            // Direct replies to the fire-and-forget metadata fetches of
            // `fetch_chat_metadata`: no `@extra` waiter is registered, so the
            // receiver thread routes them here. basicGroup/supergroup carry
            // their own id; the full-info objects get it from the tagged
            // `@extra` (see `meta_full_extra`).
            Some("basicGroup") => {
                self.handle_basic_group(&value);
            }
            Some("supergroup") => {
                self.handle_supergroup(&value);
            }
            Some("basicGroupFullInfo") => {
                if let Some((EXTRA_META_KIND_BASIC, group_id)) = decode_meta_full_extra(&value) {
                    self.handle_basic_group_full_info(group_id, &value);
                }
            }
            Some("supergroupFullInfo") => {
                if let Some((EXTRA_META_KIND_SUPER, group_id)) = decode_meta_full_extra(&value) {
                    self.handle_supergroup_full_info(group_id, &value);
                }
            }
            Some("updateChatReadOutbox") => {
                if let Some(chat_id) = value.get("chat_id").map(td_id_to_string) {
                    let read_id = value
                        .get("last_read_outbox_message_id")
                        .map(td_id_to_string)
                        .filter(|id| !id.is_empty() && id != "0");
                    if let Some(chat) = self
                        .chats
                        .get_mut(&chat_id)
                        .or_else(|| self.archived_chats.get_mut(&chat_id))
                    {
                        chat.last_read_outbox_message_id = read_id.clone();
                    }
                    if let Some(last_read) = read_id {
                        self.emit(
                            "telegram-chat-read-outbox",
                            json!({ "chatId": chat_id, "lastReadOutboxMessageId": last_read }),
                        );
                    }
                }
            }
            Some("updateChatIsMarkedAsUnread") => {
                if let Some(chat_id) = value.get("chat_id").map(td_id_to_string) {
                    let marked = value
                        .get("is_marked_as_unread")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some(chat) = self
                        .chats
                        .get_mut(&chat_id)
                        .or_else(|| self.archived_chats.get_mut(&chat_id))
                    {
                        chat.is_marked_unread = marked;
                    }
                    self.chats_cache_dirty = true;
                    self.pending_chat_emit = true;
                }
            }
            Some("updateChatAction") => {
                if let Some(chat_id) = value.get("chat_id").map(td_id_to_string) {
                    let action = value
                        .get("action")
                        .map(extras::parse_chat_action)
                        .unwrap_or("cancel");
                    let sender_uid = value.pointer("/sender_id/user_id").and_then(Value::as_i64);
                    if sender_uid.is_some() && sender_uid == self.my_user_id {
                        return;
                    }
                    let sender_name = sender_uid
                        .and_then(|uid| self.users.get(&uid).cloned())
                        .unwrap_or_default();
                    self.emit(
                        "telegram-chat-action",
                        json!({ "chatId": chat_id, "senderName": sender_name, "action": action }),
                    );
                }
            }
            Some("updateChatFolders") => {
                let parsed = parse_chat_folders_update(&value);
                let live_ids: HashSet<i32> = parsed.folders.iter().map(|f| f.id).collect();
                self.folders = parsed.folders;
                self.main_chat_list_position = parsed.main_chat_list_position;
                self.folder_positions.retain(|id, _| live_ids.contains(id));
                self.folder_chats_exhausted.retain(|id| live_ids.contains(id));
                self.folder_unread.retain(|id, _| live_ids.contains(id));
                let snap = self.folders_snapshot();
                save_cached_folders(&self.active_account_id, &snap);
                unidtk_api::log(format!(
                    "telegram: received {} chat folder(s) from TDLib (main_pos={})",
                    snap.folders.len(),
                    snap.main_chat_list_position
                ));
                self.emit("telegram-folders-update", snap);
            }
            Some("updateUnreadChatCount") => {
                if value.pointer("/chat_list/@type").and_then(Value::as_str) == Some("chatListFolder") {
                    if let Some(fid) = value
                        .pointer("/chat_list/chat_folder_id")
                        .and_then(Value::as_i64)
                        .map(|v| v as i32)
                    {
                        let unread = value
                            .get("unread_unmuted_count")
                            .or_else(|| value.get("unread_count"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u32;
                        let prev = self.folder_unread.insert(fid, unread);
                        if prev != Some(unread) && !self.folders.is_empty() {
                            self.emit("telegram-folders-update", self.folders_snapshot());
                        }
                    }
                }
            }
            Some("updateChatAddedToList") | Some("updateChatRemovedFromList") => {
                self.handle_chat_list_update(value);
                self.pending_chat_emit = true;
            }
            Some("updateNewMessage") => {
                if let Some(message) = value.get("message") {
                    if let Some(chat_id) = message.get("chat_id").map(td_id_to_string) {
                        let mut parsed = self.parse_message(message);
                        if parsed.forward_from.is_none() {
                            parsed.forward_from = extras::parse_forward_origin(message, &self.users, &self.chats);
                        }
                        let thread_id = forum_thread_for_update(
                            message,
                            self.chats.get(&chat_id).or_else(|| self.archived_chats.get(&chat_id)),
                        );
                        let cache_key = cache_key_for(&chat_id, thread_id);
                        // Outgoing send already stored the same id from the
                        // sendMessage response — skip to avoid transient duplicates.
                        let already = parsed.from == "me"
                            && !parsed.id.is_empty()
                            && self
                                .messages
                                .get(&cache_key)
                                .map(|list| list.iter().any(|m| m.id == parsed.id))
                                .unwrap_or(false);
                        if !already {
                            let list = self.messages.entry(cache_key).or_default();
                            list.push(parsed.clone());
                            trim_messages_to_cap(list, MAX_CACHED_MESSAGES_PER_CHAT);
                            if thread_id.is_some() {
                                if let Some(all) = self.messages.get_mut(&cache_key_for(&chat_id, None)) {
                                    if !all.iter().any(|message| message.id == parsed.id) {
                                        all.push(parsed.clone());
                                        trim_messages_to_cap(all, MAX_CACHED_MESSAGES_PER_CHAT);
                                    }
                                }
                            }
                            if !parsed.id.is_empty() {
                                if let Some(chat) = self
                                    .chats
                                    .get_mut(&chat_id)
                                    .or_else(|| self.archived_chats.get_mut(&chat_id))
                                {
                                    chat.last_message_id = Some(parsed.id.clone());
                                }
                            }
                            self.emit(
                                "telegram-message-new",
                                json!({ "chatId": chat_id, "threadId": thread_id, "message": parsed }),
                            );
                        }
                    }
                }
            }
            Some("updateMessageContent") => {
                // Message body edited (text/caption/entities). new_content has the
                // same shape as message.content (e.g. messageText / messagePhoto).
                let chat_id = value.get("chat_id").map(td_id_to_string).unwrap_or_default();
                let message_id = value
                    .get("message_id")
                    .map(td_id_to_string)
                    .unwrap_or_default();
                if let Some(new_content) = value.get("new_content") {
                    if !chat_id.is_empty() && !message_id.is_empty() {
                        let keys = message_cache_keys_for_chat(&self.messages, &chat_id);
                        let mut updates = Vec::new();
                        for (key, thread_id) in keys {
                            let updated = self
                                .messages
                                .get_mut(&key)
                                .and_then(|list| list.iter_mut().find(|m| m.id == message_id))
                                .map(|msg| {
                                    // message_text / parse_entities expect { "content": ... }.
                                    let wrapper = json!({ "content": new_content });
                                    msg.text = message_text(&wrapper);
                                    msg.entities = parse_entities(&wrapper);
                                    msg.is_edited = Some(true);
                                    msg.clone()
                                });
                            if let Some(updated) = updated {
                                updates.push((thread_id, updated));
                            }
                        }
                        for (thread_id, updated) in updates {
                            self.emit(
                                "telegram-message-edited",
                                json!({
                                    "chatId": chat_id,
                                    "threadId": thread_id,
                                    "messageId": message_id,
                                    "message": updated
                                }),
                            );
                        }
                    }
                }
            }
            Some("updateDeleteMessages") => {
                let chat_id = value.get("chat_id").map(td_id_to_string).unwrap_or_default();
                let message_ids: Vec<String> = value
                    .get("message_ids")
                    .and_then(Value::as_array)
                    .map(|ids| ids.iter().map(td_id_to_string).collect())
                    .unwrap_or_default();
                if !chat_id.is_empty() && !message_ids.is_empty() {
                    let keys = message_cache_keys_for_chat(&self.messages, &chat_id);
                    let mut changed_threads = Vec::new();
                    for (key, thread_id) in keys {
                        if let Some(list) = self.messages.get_mut(&key) {
                            let old_len = list.len();
                            list.retain(|m| !message_ids.iter().any(|id| id == &m.id));
                            if list.len() != old_len {
                                changed_threads.push(thread_id);
                            }
                        }
                    }
                    for thread_id in changed_threads {
                        self.emit(
                            "telegram-message-deleted",
                            json!({
                                "chatId": chat_id,
                                "threadId": thread_id,
                                "messageIds": message_ids
                            }),
                        );
                    }
                }
            }
            Some("updateMessageSendSucceeded") => {
                // Replaces the temp/optimistic id from sendMessage with the final one.
                if let Some(message) = value.get("message") {
                    let chat_id = message.get("chat_id").map(td_id_to_string).unwrap_or_default();
                    let old_message_id = value
                        .get("old_message_id")
                        .map(td_id_to_string)
                        .unwrap_or_default();
                    if !chat_id.is_empty() && !old_message_id.is_empty() {
                        let mut parsed = self.parse_message(message);
                        if parsed.forward_from.is_none() {
                            parsed.forward_from = extras::parse_forward_origin(message, &self.users, &self.chats);
                        }
                        let mut replaced_thread = None;
                        let keys = message_cache_keys_for_chat(&self.messages, &chat_id);
                        for (key, thread_id) in keys {
                            let replaced = self
                                .messages
                                .get_mut(&key)
                                .and_then(|list| {
                                    list.iter()
                                        .position(|m| m.id == old_message_id)
                                        .map(|idx| list[idx] = parsed.clone())
                                })
                                .is_some();
                            if replaced {
                                replaced_thread = Some(thread_id);
                                break;
                            }
                        }
                        let replaced = replaced_thread.is_some();
                        // No match → already replaced / deduped via updateNewMessage race.
                        if replaced {
                            let thread_id = replaced_thread.flatten().or_else(|| {
                                forum_thread_for_update(
                                    message,
                                    self.chats.get(&chat_id).or_else(|| self.archived_chats.get(&chat_id)),
                                )
                            });
                            self.emit(
                                "telegram-message-sent",
                                json!({
                                    "chatId": chat_id,
                                    "threadId": thread_id,
                                    "oldMessageId": old_message_id,
                                    "message": parsed
                                }),
                            );
                        }
                    }
                }
            }
            Some("updateMessageSendFailed") => {
                // The failed object can carry a different ID from the old
                // local echo. Preserve the authoritative failed state and ID.
                if let Some(message) = value.get("message") {
                    let chat_id = message.get("chat_id").map(td_id_to_string).unwrap_or_default();
                    let thread_id = forum_thread_for_update(
                        message,
                        self.chats.get(&chat_id).or_else(|| self.archived_chats.get(&chat_id)),
                    );
                    let old_message_id = value
                        .get("old_message_id")
                        .map(td_id_to_string)
                        .unwrap_or_default();
                    let error_message = value
                        .get("error")
                        .and_then(|err| err.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("send failed")
                        .to_string();
                    if !chat_id.is_empty() && !old_message_id.is_empty() {
                        let failed = self.parse_message(message);
                        if !failed.id.is_empty() {
                            let key = cache_key_for(&chat_id, thread_id);
                            let rows = self.messages.entry(key).or_default();
                            rows.retain(|row| row.id != old_message_id && row.id != failed.id);
                            let existing = std::mem::take(rows);
                            *rows = merge_messages(existing, vec![failed.clone()]);
                            trim_messages_to_cap(rows, MAX_CACHED_MESSAGES_PER_CHAT);
                            self.emit(
                                "telegram-message-send-failed",
                                json!({
                                    "chatId": chat_id, "threadId": thread_id,
                                    "oldMessageId": old_message_id, "message": failed, "error": error_message,
                                }),
                            );
                        }
                    }
                }
            }
            Some("updateMessageInteractionInfo") => {
                // Reactions / views changed after the message was already stored.
                let chat_id = value.get("chat_id").map(td_id_to_string).unwrap_or_default();
                let message_id = value
                    .get("message_id")
                    .map(td_id_to_string)
                    .unwrap_or_default();
                if !chat_id.is_empty() && !message_id.is_empty() {
                    let (reactions, reaction_items, missing) = parse_reactions_full(
                        value.get("interaction_info"),
                        &self.custom_emojis,
                    );
                    if !missing.is_empty() {
                        self.request_custom_emojis(&missing);
                    }
                    let keys = message_cache_keys_for_chat(&self.messages, &chat_id);
                    let mut updated_threads = Vec::new();
                    for (key, thread_id) in keys {
                        let found = self
                            .messages
                            .get_mut(&key)
                            .and_then(|list| list.iter_mut().find(|m| m.id == message_id))
                            .map(|msg| {
                                msg.reactions = reactions.clone();
                                msg.reaction_items = reaction_items.clone();
                            })
                            .is_some();
                        if found {
                            updated_threads.push(thread_id);
                        }
                    }
                    for thread_id in updated_threads {
                        self.emit(
                            "telegram-message-reactions",
                            json!({
                                "chatId": chat_id,
                                "threadId": thread_id,
                                "messageId": message_id,
                                "reactions": reactions,
                                "reactionItems": reaction_items,
                            }),
                        );
                    }
                }
            }
            Some("updateMessageIsPinned") => {
                let chat_id = value.get("chat_id").map(td_id_to_string).unwrap_or_default();
                let message_id = value
                    .get("message_id")
                    .map(td_id_to_string)
                    .unwrap_or_default();
                let is_pinned = value
                    .get("is_pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !chat_id.is_empty() && !message_id.is_empty() {
                    let keys = message_cache_keys_for_chat(&self.messages, &chat_id);
                    for (key, _thread_id) in keys {
                        if let Some(list) = self.messages.get_mut(&key) {
                            for m in list.iter_mut() {
                                if m.id == message_id {
                                    m.is_pinned = Some(is_pinned);
                                }
                            }
                        }
                    }
                    self.emit(
                        "telegram-message-pinned",
                        json!({
                            "chatId": chat_id,
                            "messageId": message_id,
                            "isPinned": is_pinned
                        }),
                    );
                }
            }
            Some("updateOption") => {
                let name = value.get("name").and_then(Value::as_str).unwrap_or("");
                if name == "my_id" {
                    if let Some(opt_val) = value.get("value") {
                        if let Some(int_val) = opt_val.get("value").and_then(Value::as_i64) {
                            self.my_user_id = Some(int_val);
                        } else if let Some(str_val) = opt_val.get("value").and_then(Value::as_str) {
                            self.my_user_id = str_val.parse::<i64>().ok();
                        }
                    }
                    if let Some(uid) = self.my_user_id {
                        let _ = self.send(json!({
                            "@type": "getUser",
                            "user_id": uid,
                            "@extra": EXTRA_MY_USER
                        }));
                    }
                }
            }
            Some("updateUser") => {
                if let Some(user) = value.get("user") {
                    self.cache_user(user);
                    self.update_account_with_user(user);
                }
            }
            Some("updateUserStatus") => {
                let user_id = value.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                if user_id != 0 {
                    if let Some(status_obj) = value.get("status") {
                        let status = parse_user_status(status_obj);
                        self.user_statuses.insert(user_id, status.clone());
                        self.apply_user_status_to_chats(user_id, &status);
                        self.emit(
                            "telegram-user-status",
                            json!({
                                "userId": user_id.to_string(),
                                "status": status
                            }),
                        );
                    }
                }
            }
            // Direct getUser response (fire-and-forget send has no waiter).
            Some("user") => {
                let extra = value.get("@extra").and_then(|e| e.as_u64().or_else(|| e.as_i64().map(|v| v as u64)));
                if extra == Some(EXTRA_MY_USER) {
                    if let Some(uid) = value.get("id").and_then(Value::as_i64) {
                        self.my_user_id = Some(uid);
                    }
                }
                self.cache_user(&value);
                self.update_account_with_user(&value);
            }
            Some("updateFile") => {
                if let Some(file) = value.get("file") {
                    self.handle_file_update(file);
                }
            }
            Some("stickers") => {
                self.handle_custom_emoji_stickers(&value);
            }
            // Reply to a tracked `addProxy` command: remember the record id so
            // later reconnect heals can re-enable it in place.
            Some("addedProxy") => {
                if self.is_proxy_cmd_reply(&value) {
                    if let Some((id, key)) = parse_added_proxy(&value) {
                        let is_enabled = value
                            .get("is_enabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        self.active_proxy_id = Some(id);
                        self.active_proxy_key = Some(key.clone());
                        unidtk_api::log(format!(
                            "telegram: proxy enabled id={id} {key} (is_enabled={is_enabled})"
                        ));
                    } else {
                        unidtk_api::log("telegram: addProxy reply without a usable proxy record");
                    }
                    self.clear_proxy_cmd();
                }
            }
            // `enableProxy` answers `ok`; nothing to store, just clear the guard.
            Some("ok") => {
                if self.is_proxy_cmd_reply(&value) {
                    if let Some(kind) = self.proxy_cmd_kind {
                        unidtk_api::log(format!("telegram: {kind} ok"));
                    }
                    self.clear_proxy_cmd();
                }
            }
            Some("error") => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("TDLib error")
                    .to_string();
                if self.is_proxy_cmd_reply(&value) {
                    // Proxy command failed: log it in context instead of
                    // clobbering the authorization hint.
                    let kind = self.proxy_cmd_kind.unwrap_or("proxy command");
                    unidtk_api::log(format!("telegram: {kind} failed: {message}"));
                    if message.contains("Unknown proxy identifier") {
                        // Stale id (client recreated / account switched): forget
                        // it and re-add the proxy from the current config.
                        self.active_proxy_id = None;
                        self.active_proxy_key = None;
                        self.clear_proxy_cmd();
                        let config = load_config();
                        if let Err(error) = self.apply_proxy_config(&config) {
                            unidtk_api::log(format!("telegram: proxy re-add failed: {error}"));
                        }
                    } else {
                        self.clear_proxy_cmd();
                    }
                } else {
                    self.auth_hint = message.clone();
                    unidtk_api::log(format!("telegram: tdlib error: {message}"));
                }
            }
            _ => {}
        }
    }

    /// Resolve message sender to a display name using users/chats caches.
    fn sender_name(&mut self, message: &Value) -> String {
        if message
            .get("is_outgoing")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return "me".into();
        }
        let sender = message.get("sender_id");
        match sender.and_then(|s| s.get("@type")).and_then(Value::as_str) {
            Some("messageSenderUser") => {
                let user_id = sender
                    .and_then(|s| s.get("user_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if let Some(name) = self.users.get(&user_id) {
                    if !name.is_empty() {
                        return name.clone();
                    }
                }
                if user_id != 0 {
                    // Fire-and-forget; cache fills via updateUser / user response.
                    let _ = self.send(json!({
                        "@type": "getUser",
                        "user_id": user_id
                    }));
                }
                "user".into()
            }
            Some("messageSenderChat") => {
                let chat_id = sender
                    .and_then(|s| s.get("chat_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let key = chat_id.to_string();
                if let Some(chat) = self.chats.get(&key) {
                    if !chat.title.is_empty() {
                        return chat.title.clone();
                    }
                }
                if let Some(title) = self.chat_titles_by_id.get(&chat_id) {
                    if !title.is_empty() {
                        return title.clone();
                    }
                }
                "channel".into()
            }
            _ => parse_sender(message),
        }
    }

    fn parse_message(&mut self, message: &Value) -> TelegramMessage {
        let from = self.sender_name(message);
        let (mut msg, missing) = parse_message_with(message, from, &self.custom_emojis);
        if msg.forward_from.is_none() {
            msg.forward_from = extras::parse_forward_origin(message, &self.users, &self.chats);
        }
        if !missing.is_empty() {
            self.request_custom_emojis(&missing);
        }
        msg
    }

    fn parse_messages(&mut self, response: &Value) -> Option<Vec<TelegramMessage>> {
        let messages = response.get("messages")?.as_array()?;
        let mut parsed: Vec<_> = messages
            .iter()
            .map(|m| self.parse_message(m))
            .collect();
        parsed.reverse();
        Some(parsed)
    }

    fn cache_user(&mut self, user: &Value) {
        let id = match user.get("id").and_then(Value::as_i64) {
            Some(id) if id != 0 => id,
            _ => return,
        };
        let first = user
            .get("first_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let last = user
            .get("last_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = format!("{first} {last}").trim().to_string();
        if !name.is_empty() {
            self.users.insert(id, name);
        }
        if let Some(status_obj) = user.get("status") {
            let status = parse_user_status(status_obj);
            self.user_statuses.insert(id, status.clone());
            self.apply_user_status_to_chats(id, &status);
        }
    }

    fn update_account_with_user(&mut self, user: &Value) {
        let user_id = match user.get("id").and_then(Value::as_i64) {
            Some(id) if id != 0 => id,
            _ => return,
        };
        if self.my_user_id != Some(user_id) {
            return;
        }

        let first = user
            .get("first_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let last = user
            .get("last_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = format!("{first} {last}").trim().to_string();
        let phone = user
            .get("phone_number")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        let username = user
            .get("usernames")
            .and_then(|u| u.get("active_usernames"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| user.get("username").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string());
        let avatar_path = user
            .get("profile_photo")
            .and_then(|p| p.get("small"))
            .and_then(|s| s.get("local"))
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty())
            .map(|s| s.to_string());

        let mut config = load_config();
        let active_id = self.active_account_id.clone();
        if let Some(acc) = config.accounts.iter_mut().find(|a| a.id == active_id) {
            if !name.is_empty() {
                acc.name = name;
            }
            if phone.is_some() {
                acc.phone = phone;
            }
            if username.is_some() {
                acc.username = username;
            }
            if avatar_path.is_some() {
                acc.avatar_path = avatar_path;
            }
            acc.is_active = true;
        } else {
            config.accounts.push(TelegramAccount {
                id: active_id.clone(),
                name: if name.is_empty() { "Telegram Account".into() } else { name },
                phone,
                username,
                avatar_path,
                is_active: true,
            });
        }
        if let Err(error) = save_raw_config(&config) {
            unidtk_api::log(format!("telegram: saving the account list failed: {error}"));
        }
        self.emit("telegram-status-update", self.status());
    }

    /// Track connection health and heal a stuck manual proxy with a backoff.
    ///
    /// `Updating` is normal catch-up after a reconnect (can last minutes) and
    /// never triggers a heal; `WaitingForNetwork` means there is no network at
    /// all — swapping the proxy cannot help, TDLib retries by itself.
    fn on_connection_state_changed(&mut self, state: &'static str) {
        if state == "ready" {
            self.connecting_since = None;
            self.proxy_heal_attempt = 0;
            self.proxy_heal_next_at = None;
            return;
        }
        if state != "connecting" && state != "connecting_to_proxy" {
            return;
        }
        let since = *self.connecting_since.get_or_insert_with(Instant::now);
        if self.td.is_none() {
            return;
        }
        // Grace after client start: a cold MTProto handshake through a slow
        // proxy can legitimately take tens of seconds.
        if let Some(started) = self.client_started_at {
            if started.elapsed() < PROXY_HEAL_GRACE {
                return;
            }
        }
        if let Some(next_at) = self.proxy_heal_next_at {
            if Instant::now() < next_at {
                return;
            }
        }
        // Only heal after the base backoff step of being stuck.
        if since.elapsed() < Duration::from_secs(PROXY_HEAL_BACKOFF_SECS[0]) {
            return;
        }
        if self.proxy_cmd_extra.is_some() {
            // A proxy command is already in flight; wait for its reply.
            return;
        }
        let config = load_config();
        if normalize_proxy_type(config.proxy_type.as_deref()) == "none" {
            return;
        }
        match self.apply_proxy_config(&config) {
            Ok(()) => {
                unidtk_api::log("telegram: connection stuck — re-applied proxy config");
            }
            Err(error) => {
                unidtk_api::log(format!("telegram: proxy heal failed: {error}"));
            }
        }
        self.proxy_heal_attempt = self.proxy_heal_attempt.saturating_add(1);
        let step = PROXY_HEAL_BACKOFF_SECS
            [(self.proxy_heal_attempt as usize - 1).min(PROXY_HEAL_BACKOFF_SECS.len() - 1)];
        self.proxy_heal_next_at = Some(Instant::now() + Duration::from_secs(step));
    }

    fn handle_auth(&mut self, state: Option<&Value>) {
        let state_type = state
            .and_then(|value| value.get("@type"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        self.auth_state = state_type
            .trim_start_matches("authorizationState")
            .to_string();
        self.authorized = state_type == "authorizationStateReady";
        self.auth_hint = match state_type {
            "authorizationStateWaitTdlibParameters" => {
                let config = load_config();
                let api_id = std::env::var("TELEGRAM_API_ID")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| config.api_id.clone())
                    .parse::<i32>()
                    .unwrap_or_default();
                let api_hash = std::env::var("TELEGRAM_API_HASH")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| config.api_hash.clone());
                let dir = tdlib_account_dir(&self.active_account_id);
                if let Err(error) = std::fs::create_dir_all(&dir) {
                    unidtk_api::log(format!("telegram: cannot create {}: {error}", dir.display()));
                }
                let _ = self.send(json!({
                    "@type": "setTdlibParameters",
                    "api_id": api_id,
                    "api_hash": api_hash,
                    "database_directory": dir.join("db").to_string_lossy(),
                    "files_directory": dir.join("files").to_string_lossy(),
                    "use_file_database": true,
                    "use_chat_info_database": true,
                    "use_message_database": true,
                    "use_secret_chats": false,
                    "enable_storage_optimizer": true,
                    "system_language_code": "en",
                    "device_model": "Windows",
                    "system_version": "Windows",
                    "application_version": "0.1.0",
                    "database_encryption_key": ""
                }));
                let proxy_hint = match self.apply_proxy_config(&config) {
                    Ok(()) => "TDLib parameters sent.".to_string(),
                    Err(error) => {
                        unidtk_api::log(format!("telegram: proxy setup failed: {error}"));
                        format!("TDLib parameters sent, but proxy setup failed: {error}")
                    }
                };
                proxy_hint
            }
            "authorizationStateWaitPhoneNumber" => "Enter phone number.".into(),
            "authorizationStateWaitCode" => "Enter Telegram login code.".into(),
            "authorizationStateWaitPassword" => "Enter 2FA password.".into(),
            "authorizationStateWaitEmailAddress" => "Enter email address.".into(),
            "authorizationStateWaitEmailCode" => "Enter the code sent to your email.".into(),
            "authorizationStateWaitRegistration" => "Enter your name to finish registration.".into(),
            "authorizationStateWaitEncryptionKey" => "Setting up local storage…".into(),
            "authorizationStateWaitOtherDeviceConfirmation" => {
                // QR login link (tg://…) updates frequently; surface it via auth_hint.
                state
                    .and_then(|value| value.get("link"))
                    .and_then(Value::as_str)
                    .filter(|link| !link.is_empty())
                    .map(|link| link.to_string())
                    .unwrap_or_else(|| "Confirm this login on another device.".into())
            }
            "authorizationStateReady" => {
                // Keep cached chats for the same account so UI renders immediately while
                // live TDLib updates reconcile them.
                let keep_cached = self.chats_cached_account.as_deref() == Some(self.active_account_id.as_str());
                if !keep_cached {
                    self.chats.clear();
                    self.chat_titles_by_id.clear();
                    self.cached_only_ids.clear();
                }
                self.archived_chats.clear();
                self.clear_folder_runtime_state(false);
                self.messages.clear();
                self.users.clear();
                self.chats_exhausted = false;
                self.archive_chats_exhausted = false;
                let _ = self.send(json!({
                    "@type": "loadChats",
                    "chat_list": null,
                    "limit": 100
                }));
                let _ = self.send(json!({
                    "@type": "getMe",
                    "@extra": EXTRA_MY_USER
                }));
                // Periodically cap TDLib's on-disk media cache (once per 6h per account)
                // so `%LOCALAPPDATA%\UniDTK\tdlib` does not balloon toward gigabytes.
                {
                    use std::collections::HashMap;
                    use std::sync::{Mutex, OnceLock};
                    static LAST_OPT: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
                    let map = LAST_OPT.get_or_init(|| Mutex::new(HashMap::new()));
                    let due = if let Ok(mut guard) = map.lock() {
                        let now = Instant::now();
                        let should = guard
                            .get(&self.active_account_id)
                            .map(|prev| now.duration_since(*prev) >= Duration::from_secs(6 * 3600))
                            .unwrap_or(true);
                        if should {
                            guard.insert(self.active_account_id.clone(), now);
                        }
                        should
                    } else {
                        false
                    };
                    if due {
                        let _ = self.send(json!({
                            "@type": "optimizeStorage",
                            "size": 134_217_728_i64,
                            "ttl": 604_800_i32,
                            "count": 1000_i32,
                            "immunity_delay": 86_400_i32,
                            "return_deleted_file_statistics": false,
                            "chat_limit": 50_i32
                        }));
                    }
                }
                self.emit("telegram-status-update", self.status());
                "Authorized.".into()
            }
            "authorizationStateClosed" => {
                // Client is dead after logOut. We are on the receiver thread, so
                // only signal shutdown and drop our Arc — never join here.
                // The receiver loop exits on the flag; destroy runs when its
                // Arc drops. Next ensure_started() creates a fresh client.
                self.receiver_shutdown.store(true, Ordering::SeqCst);
                self.td = None;
                self.reset_proxy_client_state();
                let _ = self.receiver_handle.take(); // detach; do not join self
                self.chats.clear();
                self.archived_chats.clear();
                self.clear_folder_runtime_state(true);
                clear_cached_folders(&self.active_account_id);
                self.messages.clear();
                self.basic_group_members.clear();
                self.supergroup_members.clear();
                self.chat_online_counts.clear();
                self.chat_basic_group_ids.clear();
                self.chat_supergroup_ids.clear();
                self.basic_group_chats.clear();
                self.cached_only_ids.clear();
                self.chats_cached_account = None;
                self.chats_cache_dirty = false;
                clear_cached_chats(&self.active_account_id);
                self.chats_exhausted = false;
                self.archive_chats_exhausted = false;
                self.authorized = false;
                self.auth_state = "saved_config".into();
                "Logged out. Reconnecting...".into()
            }
            _ => state_type.into(),
        };
    }

    fn sync_group_metadata(&mut self, group_id: i64) -> bool {
        let Some(chat_id) = self.supergroup_chats.get(&group_id) else { return false; };
        let Some(chat) = self.chats.get_mut(chat_id).or_else(|| self.archived_chats.get_mut(chat_id)) else { return false; };
        apply_group_metadata(chat, self.group_forums.get(&group_id).copied(), self.group_links.get(&group_id).copied())
    }

    /// Fill member/online/status fields from the metadata maps whenever a chat
    /// snapshot is built. TDLib never puts member_count on the chat object
    /// itself — counts arrive via basicGroup/supergroup updates and online
    /// counts via updateChatOnlineMemberCount — so every returned chat is
    /// enriched here from the authoritative maps.
    fn enrich_chat_meta(&self, chat: &mut TelegramChat) {
        if let Some(&gid) = self.chat_basic_group_ids.get(&chat.id) {
            if let Some(&count) = self.basic_group_members.get(&gid) {
                chat.member_count = Some(count);
            }
        }
        if let Some(&gid) = self.chat_supergroup_ids.get(&chat.id) {
            if let Some(&count) = self.supergroup_members.get(&gid) {
                chat.member_count = Some(count);
            }
        }
        if let Some(&online) = self.chat_online_counts.get(&chat.id) {
            chat.online_member_count = Some(online);
        }
        if let Some(uid) = chat.user_id.as_deref().and_then(|u| u.parse::<i64>().ok()) {
            if let Some(status) = self.user_statuses.get(&uid) {
                chat.status = Some(status.clone());
            }
        }
    }

    /// Clone + enrich + sort a chat map for return to the UI.
    fn sorted_snapshot(&self, map: &HashMap<String, TelegramChat>) -> Vec<TelegramChat> {
        let mut list: Vec<TelegramChat> = map.values().cloned().collect();
        for chat in list.iter_mut() {
            self.enrich_chat_meta(chat);
        }
        sorted_chats(list)
    }

    /// Mirror a user's presence into every private chat with that user so
    /// `chats()` snapshots carry a fresh status without waiting for the next
    /// full chat parse.
    fn apply_user_status_to_chats(&mut self, user_id: i64, status: &str) {
        let uid = user_id.to_string();
        for map in [&mut self.chats, &mut self.archived_chats] {
            for chat in map.values_mut() {
                if chat.user_id.as_deref() == Some(uid.as_str())
                    && chat.status.as_deref() != Some(status)
                {
                    chat.status = Some(status.to_string());
                }
            }
        }
    }

    /// Update `member_count` on the stored chat (main or archive list).
    /// Returns true when a stored value actually changed.
    fn set_chat_member_count(&mut self, chat_id: &str, count: i32) -> bool {
        let mut changed = false;
        for map in [&mut self.chats, &mut self.archived_chats] {
            if let Some(chat) = map.get_mut(chat_id) {
                if chat.member_count != Some(count) {
                    chat.member_count = Some(count);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Emit the current metadata snapshot of one chat to the UI.
    fn emit_chat_meta(&self, chat_id: &str) {
        let chat = self
            .chats
            .get(chat_id)
            .or_else(|| self.archived_chats.get(chat_id));
        self.emit(
            "telegram-chat-meta",
            json!({
                "chatId": chat_id,
                "memberCount": chat.and_then(|c| c.member_count),
                "onlineMemberCount": chat.and_then(|c| c.online_member_count),
            }),
        );
    }

    /// updateBasicGroup / direct basicGroup reply: member_count lives here,
    /// not on the chat object.
    fn handle_basic_group(&mut self, bg: &Value) {
        let Some(group_id) = json_i64(bg.get("id")).filter(|id| *id > 0) else {
            return;
        };
        let Some(count) = json_i64(bg.get("member_count")).filter(|c| *c > 0) else {
            return;
        };
        let count = count as i32;
        let chat_id = self.basic_group_chats.get(&group_id).cloned();
        let map_changed = self.basic_group_members.insert(group_id, count) != Some(count);
        let chat_changed = chat_id
            .as_deref()
            .map(|cid| self.set_chat_member_count(cid, count))
            .unwrap_or(false);
        if map_changed || chat_changed {
            if let Some(cid) = chat_id {
                self.emit_chat_meta(&cid);
            }
        }
    }

    /// updateBasicGroupFullInfo / direct basicGroupFullInfo reply: the members
    /// array length is a fallback count only while no explicit count is known.
    fn handle_basic_group_full_info(&mut self, group_id: i64, full: &Value) {
        if group_id <= 0 || self.basic_group_members.contains_key(&group_id) {
            return;
        }
        let Some(members) = full.get("members").and_then(Value::as_array) else {
            return;
        };
        if members.is_empty() {
            return;
        }
        let count = members.len() as i32;
        self.basic_group_members.insert(group_id, count);
        if let Some(chat_id) = self.basic_group_chats.get(&group_id).cloned() {
            self.set_chat_member_count(&chat_id, count);
            self.emit_chat_meta(&chat_id);
        }
    }

    /// updateSupergroup / direct supergroup reply: forum flag + member_count.
    fn handle_supergroup(&mut self, sg: &Value) {
        let Some(group_id) = json_i64(sg.get("id")).filter(|id| *id > 0) else {
            return;
        };
        if let Some(is_forum) = sg.get("is_forum").and_then(Value::as_bool) {
            if self.group_forums.insert(group_id, is_forum) != Some(is_forum) {
                self.pending_chat_emit |= self.sync_group_metadata(group_id);
            }
        }
        let Some(count) = json_i64(sg.get("member_count")).filter(|c| *c > 0) else {
            return;
        };
        let count = count as i32;
        let chat_id = self.supergroup_chats.get(&group_id).cloned();
        let map_changed = self.supergroup_members.insert(group_id, count) != Some(count);
        let chat_changed = chat_id
            .as_deref()
            .map(|cid| self.set_chat_member_count(cid, count))
            .unwrap_or(false);
        if map_changed || chat_changed {
            if let Some(cid) = chat_id {
                self.emit_chat_meta(&cid);
            }
        }
    }

    /// updateSupergroupFullInfo / direct supergroupFullInfo reply: linked-chat
    /// info plus member_count.
    fn handle_supergroup_full_info(&mut self, group_id: i64, full: &Value) {
        if group_id <= 0 {
            return;
        }
        let links = group_full_links(full);
        if self.group_links.insert(group_id, links) != Some(links) {
            self.pending_chat_emit |= self.sync_group_metadata(group_id);
        }
        let Some(count) = json_i64(full.get("member_count")).filter(|c| *c > 0) else {
            return;
        };
        let count = count as i32;
        let chat_id = self.supergroup_chats.get(&group_id).cloned();
        let map_changed = self.supergroup_members.insert(group_id, count) != Some(count);
        let chat_changed = chat_id
            .as_deref()
            .map(|cid| self.set_chat_member_count(cid, count))
            .unwrap_or(false);
        if map_changed || chat_changed {
            if let Some(cid) = chat_id {
                self.emit_chat_meta(&cid);
            }
        }
    }

    /// updateChatOnlineMemberCount: live online-member count of a chat.
    fn handle_chat_online_count(&mut self, chat_id: &str, online: i32) {
        if online < 0 {
            return;
        }
        let map_changed = self.chat_online_counts.insert(chat_id.to_string(), online) != Some(online);
        let mut chat_changed = false;
        for map in [&mut self.chats, &mut self.archived_chats] {
            if let Some(chat) = map.get_mut(chat_id) {
                if chat.online_member_count != Some(online) {
                    chat.online_member_count = Some(online);
                    chat_changed = true;
                }
            }
        }
        if map_changed || chat_changed {
            self.emit_chat_meta(chat_id);
        }
    }

    /// Fire-and-forget metadata refresh for the freshly opened chat: presence
    /// for private chats, member counts for groups. The replies arrive as
    /// direct objects in `handle_update` (no `@extra` waiter is registered).
    fn fetch_chat_metadata(&mut self, chat_id: &str) {
        let user_id = self
            .chats
            .get(chat_id)
            .or_else(|| self.archived_chats.get(chat_id))
            .and_then(|chat| chat.user_id.clone())
            .and_then(|uid| uid.parse::<i64>().ok())
            .filter(|id| *id > 0);
        let basic_group_id = self.chat_basic_group_ids.get(chat_id).copied();
        let supergroup_id = self.chat_supergroup_ids.get(chat_id).copied();
        if let Some(uid) = user_id {
            let _ = self.send(json!({ "@type": "getUser", "user_id": uid }));
        }
        if let Some(gid) = basic_group_id {
            let _ = self.send(json!({
                "@type": "getBasicGroup",
                "basic_group_id": gid
            }));
            let _ = self.send(json!({
                "@type": "getBasicGroupFullInfo",
                "basic_group_id": gid,
                "@extra": meta_full_extra(EXTRA_META_KIND_BASIC, gid)
            }));
        }
        if let Some(gid) = supergroup_id {
            let _ = self.send(json!({
                "@type": "getSupergroup",
                "supergroup_id": gid
            }));
            let _ = self.send(json!({
                "@type": "getSupergroupFullInfo",
                "supergroup_id": gid,
                "@extra": meta_full_extra(EXTRA_META_KIND_SUPER, gid)
            }));
        }
    }

    fn handle_chat_update(&mut self, value: Value) {
        if let Some(chat) = value.get("chat") {
            // updateNewChat fires before the chat has a position in any list
            // (that arrives later via a separate updateChatPosition update), so
            // gating the insert on is_main_chat here would drop it permanently —
            // the position-update branch below only updates existing entries,
            // it never inserts. Always insert; archive/leave position updates
            // remove it if it leaves the main chat list.
            let mut parsed = parse_chat(chat);
            if let Some(group_id) = chat_supergroup_id(chat) {
                self.supergroup_chats.insert(group_id, parsed.id.clone());
                self.chat_supergroup_ids.insert(parsed.id.clone(), group_id);
                apply_group_metadata(&mut parsed, self.group_forums.get(&group_id).copied(), self.group_links.get(&group_id).copied());
            }
            if let Some(group_id) = chat_basic_group_id(chat) {
                self.basic_group_chats.insert(group_id, parsed.id.clone());
                self.chat_basic_group_ids.insert(parsed.id.clone(), group_id);
            }
            // Member/online counts and presence live in the metadata maps, not
            // on the chat object — enrich the freshly parsed chat from them.
            self.enrich_chat_meta(&mut parsed);
            let archive_only = chat
                .get("positions")
                .and_then(Value::as_array)
                .map(|positions| {
                    positions.iter().any(is_archive_position)
                        && !positions.iter().any(is_main_position)
                })
                .unwrap_or(false);
            if !archive_only
                && parsed.photo_file_id.is_some()
                && parsed.photo_path.is_none()
                && self.downloading_files.len() < 12
            {
                let fid = parsed.photo_file_id.unwrap();
                // Cap eager avatar downloads so opening a large account does not
                // burst hundreds of CDN requests into TDLib memory; off-screen rows
                // load lazily on scroll via `telegram_download_avatar`.
                if !self.download_in_flight(fid) {
                    match self.send(json!({
                            "@type": "downloadFile",
                            "file_id": fid,
                            "priority": 1,
                            "offset": 0,
                            "limit": 0,
                            "synchronous": false
                        })) {
                        Ok(()) => {
                            self.downloading_files.insert(fid, Instant::now());
                        }
                        Err(error) => unidtk_api::log(format!(
                            "telegram avatar: chat={} file={} queue failed: {error}",
                            parsed.id, fid
                        )),
                    }
                }
            }
            if let Ok(id) = parsed.id.parse::<i64>() {
                self.chat_titles_by_id.insert(id, parsed.title.clone());
            }
            let chat_id = parsed.id.clone();
            if let Some(positions) = chat.get("positions").and_then(Value::as_array) {
                self.record_folder_positions(&chat_id, positions);
            }
            if archive_only {
                if let Some(order) = chat
                    .get("positions")
                    .and_then(Value::as_array)
                    .and_then(|positions| positions.iter().find(|p| is_archive_position(p)))
                    .and_then(|position| json_i64(position.get("order")))
                {
                    parsed.order = order;
                }
            }
            self.cached_only_ids.remove(&chat_id);
            if parsed.photo_path.is_none() {
                if let Some(prev) = self.chats.get(&chat_id) {
                    if prev.photo_file_id == parsed.photo_file_id
                        && prev.photo_path.as_deref().is_some_and(|p| std::path::Path::new(p).exists())
                    {
                        parsed.photo_path = prev.photo_path.clone();
                    }
                }
            }
            self.chats.insert(chat_id.clone(), parsed);
            self.chats_cache_dirty = true;
            if archive_only {
                if let Some(chat) = self.chats.remove(&chat_id) {
                    self.archived_chats.insert(chat_id.clone(), chat);
                }
            }
            return;
        }
        if let Some(chat_id) = value.get("chat_id").map(td_id_to_string) {
            self.cached_only_ids.remove(&chat_id);
            self.chats_cache_dirty = true;
            if let Some(pos) = value.get("position") {
                self.record_single_folder_position(&chat_id, pos);
            }
            if let Some(positions) = value.get("positions").and_then(Value::as_array) {
                self.record_folder_positions(&chat_id, positions);
            }
            // updateChatPosition carries a single `position`; updateChatLastMessage
            // and updateNewChat carry a `positions` array. Either can move a chat
            // out of the main list (into the archive, or removed entirely).
            let single_archive = value
                .get("position")
                .map(is_archive_position)
                .unwrap_or(false);
            let array_archive = value
                .get("positions")
                .and_then(Value::as_array)
                .map(|positions| {
                    positions.iter().any(is_archive_position)
                        && !positions.iter().any(is_main_position)
                })
                .unwrap_or(false);
            if single_archive || array_archive {
                if let Some(mut chat) = self
                    .chats
                    .remove(&chat_id)
                    .or_else(|| self.archived_chats.remove(&chat_id))
                {
                    if let Some(position) = value
                        .get("position")
                        .filter(|p| is_archive_position(p))
                        .or_else(|| {
                            value
                                .get("positions")
                                .and_then(Value::as_array)
                                .and_then(|ps| ps.iter().find(|p| is_archive_position(p)))
                        })
                    {
                        chat.order = json_i64(position.get("order")).unwrap_or(chat.order);
                    }
                    self.archived_chats.insert(chat_id.clone(), chat);
                }
            }
            let single_removes = value
                .get("position")
                .map(is_removed_from_main)
                .unwrap_or(false);
            let array_removes = value
                .get("positions")
                .and_then(Value::as_array)
                .map(|positions| {
                    !positions.is_empty()
                        && positions.iter().any(is_removed_from_main)
                        && !positions.iter().any(is_main_position)
                })
                .unwrap_or(false);
            if single_removes || array_removes {
                self.chats.remove(&chat_id);
                return;
            }
            let main_position = value
                .get("position")
                .filter(|position| is_main_position(position))
                .or_else(|| {
                    value
                        .get("positions")
                        .and_then(Value::as_array)
                        .and_then(|positions| positions.iter().find(|p| is_main_position(p)))
                });
            if let Some(position) = main_position {
                if let Some(mut chat) = self.archived_chats.remove(&chat_id) {
                    if let Some(order) = json_i64(position.get("order")) {
                        chat.order = order;
                    }
                    chat.favorite = position
                        .get("is_pinned")
                        .and_then(Value::as_bool)
                        .unwrap_or(chat.favorite);
                    self.chats.insert(chat_id.clone(), chat);
                }
            }
            if let Some(chat) = self
                .chats
                .get_mut(&chat_id)
                .or_else(|| self.archived_chats.get_mut(&chat_id))
            {
                if let Some(title) = value.get("title").and_then(Value::as_str) {
                    chat.title = title.to_string();
                    chat.initials = initials(title);
                    if let Ok(id) = chat_id.parse::<i64>() {
                        self.chat_titles_by_id.insert(id, title.to_string());
                    }
                }
                if let Some(unread) = value.get("unread_count").and_then(Value::as_u64) {
                    chat.unread = unread as u32;
                }
                if let Some(last) = value.get("last_message") {
                    chat.preview = preview_from_message(last);
                    chat.time = time_from_message(last);
                    chat.last_message_id = last
                        .get("id")
                        .map(td_id_to_string)
                        .filter(|value| !value.is_empty());
                }
                // Refresh the sort order from whichever position shape this update
                // carries. Without handling `positions` (plural), a chat bumped to
                // the top by a new message via updateChatLastMessage keeps its stale
                // order and the list never reorders.
                let main_position = value
                    .get("position")
                    .filter(|position| is_main_position(position))
                    .or_else(|| {
                        value
                            .get("positions")
                            .and_then(Value::as_array)
                            .and_then(|positions| positions.iter().find(|p| is_main_position(p)))
                    });
                if let Some(position) = main_position {
                    if let Some(order) = json_i64(position.get("order")) {
                        chat.order = order;
                    }
                    chat.favorite = position
                        .get("is_pinned")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                }
                if let Some(settings) = value.get("notification_settings") {
                    chat.muted = is_muted(settings);
                }
                if let Some(view_as_topics) = value.get("view_as_topics").and_then(Value::as_bool) {
                    if view_as_topics {
                        chat.is_forum = Some(true);
                    }
                }
                if let Some(pinned_val) = value.get("pinned_message_id") {
                    let id_str = td_id_to_string(pinned_val);
                    chat.pinned_message_id = if id_str.is_empty() || id_str == "0" {
                        None
                    } else {
                        Some(id_str)
                    };
                }
                if let Some(protected) = value["has_protected_content"].as_bool() {
                    chat.has_protected_content = protected;
                }
                if let Some(read_inbox) = value.get("last_read_inbox_message_id") {
                    chat.last_read_inbox_message_id = json_i64(Some(read_inbox)).filter(|id| *id > 0).map(|id| id.to_string());
                }
                if let Some(read_out) = value.get("last_read_outbox_message_id") {
                    let id_str = td_id_to_string(read_out);
                    chat.last_read_outbox_message_id = if id_str.is_empty() || id_str == "0" {
                        None
                    } else {
                        Some(id_str)
                    };
                }
                if let Some(marked) = value.get("is_marked_as_unread").and_then(Value::as_bool) {
                    chat.is_marked_unread = marked;
                }
                if let Some(comm_id) = value.get("linked_community_id").map(td_id_to_string) {
                    chat.linked_community_id = Some(comm_id).filter(|id| !id.is_empty() && id != "0");
                }
            }
        }
    }

    fn handle_chat_list_update(&mut self, value: Value) {
        let Some(chat_id) = value.get("chat_id").map(td_id_to_string) else {
            return;
        };
        let Some(list_type) = value
            .get("chat_list")
            .and_then(|list| list.get("@type"))
            .and_then(Value::as_str)
        else {
            return;
        };
        let added = value.get("@type").and_then(Value::as_str) == Some("updateChatAddedToList");
        let (chat, was_archived) = match self.chats.remove(&chat_id) {
            Some(chat) => (Some(chat), false),
            None => (self.archived_chats.remove(&chat_id), true),
        };
        let Some(chat) = chat else {
            return;
        };
        match (list_type, added) {
            ("chatListFolder", false) => {
                if let Some(fid) = value
                    .pointer("/chat_list/chat_folder_id")
                    .and_then(Value::as_i64)
                    .map(|v| v as i32)
                {
                    if let Some(map) = self.folder_positions.get_mut(&fid) {
                        map.remove(&chat_id);
                    }
                }
                if was_archived {
                    self.archived_chats.insert(chat_id, chat);
                } else {
                    self.chats.insert(chat_id, chat);
                }
            }
            ("chatListArchive", true) => {
                self.chats.remove(&chat_id);
                self.archived_chats.insert(chat_id, chat);
            }
            ("chatListMain", true) => {
                self.archived_chats.remove(&chat_id);
                self.chats.insert(chat_id, chat);
            }
            ("chatListArchive", false) => {
                // Membership updates can be delivered as remove-old then
                // add-new. Preserve the chat in Main during that short gap.
                self.archived_chats.remove(&chat_id);
                self.chats.insert(chat_id, chat);
            }
            ("chatListMain", false) => {
                self.chats.remove(&chat_id);
                // Archiving may arrive as remove-Main followed by add-Archive.
                self.archived_chats.insert(chat_id, chat);
            }
            _ => {
                if was_archived {
                    self.archived_chats.insert(chat_id, chat);
                } else {
                    self.chats.insert(chat_id, chat);
                }
            }
        }
    }

    fn handle_file_update(&mut self, file: &Value) {
        let file_id = file.get("id").and_then(Value::as_i64).map(|v| v as i32);
        if file_id.is_none() {
            return;
        }
        let fid = file_id.unwrap();
        let local = file.get("local");
        let completed = local
            .and_then(|l| l.get("is_downloading_completed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_downloading = local
            .and_then(|l| l.get("is_downloading_active"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !completed {
            // Idle without completion → failed/cancelled; allow a later retry.
            if !is_downloading {
                unidtk_api::log(format!(
                    "telegram avatar: file={fid} download stopped before completion"
                ));
                self.downloading_files.remove(&fid);
                self.attachment_file_owners.remove(&fid);
            }
            return;
        }
        let was_requested = self.downloading_files.remove(&fid).is_some();
        let path = local
            .and_then(|l| l.get("path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string());
        if path.is_none() {
            unidtk_api::log(format!(
                "telegram avatar: file={fid} completed but TDLib supplied no local path"
            ));
            self.attachment_file_owners.remove(&fid);
            return;
        }
        let local_path = path.unwrap();
        let mut chat_matches = 0usize;
        for chat in self.chats.values_mut().chain(self.archived_chats.values_mut()) {
            if chat.photo_file_id == Some(fid) && chat.photo_path.is_none() {
                chat.photo_path = Some(local_path.clone());
                chat_matches += 1;
            }
        }
        // Message attachments: update cached messages and notify the frontend
        // with a dedicated event (telegram-chat-update only refreshes the chat
        // list, so placeholders would otherwise stay stuck).
        let mut attachment_updates: Vec<(String, String, Option<i64>, bool)> = Vec::new();
        let mut thumb_matches = 0usize;
        if let Some((chat_id, message_id, thread_id)) = self.attachment_file_owners.remove(&fid) {
            let cache_key = cache_key_for(&chat_id, thread_id);
            if let Some(messages) = self.messages.get_mut(&cache_key) {
                if let Some(msg) = messages.iter_mut().find(|m| m.id == message_id) {
                    if msg.attachment_local_path.is_none() {
                        msg.attachment_local_path = Some(local_path.clone());
                        attachment_updates.push((chat_id, message_id, thread_id, false));
                    }
                }
            }
        }
        for (cache_key, messages) in self.messages.iter_mut() {
            for msg in messages.iter_mut() {
                if msg.attachment_file_id == Some(fid) && msg.attachment_local_path.is_none() {
                    msg.attachment_local_path = Some(local_path.clone());
                    let (chat_id, thread_id) = split_message_cache_key(cache_key);
                    attachment_updates.push((chat_id.to_string(), msg.id.clone(), thread_id, false));
                }
                if msg.thumbnail_file_id == Some(fid) && msg.thumbnail_local_path.is_none() {
                    msg.thumbnail_local_path = Some(local_path.clone());
                    let (chat_id, thread_id) = split_message_cache_key(cache_key);
                    attachment_updates.push((chat_id.to_string(), msg.id.clone(), thread_id, true));
                    thumb_matches += 1;
                }
            }
        }
        if chat_matches > 0 {
            unidtk_api::log(format!(
                "telegram avatar: file={fid} completed, path assigned to {chat_matches} chat(s)"
            ));
            self.chats_cache_dirty = true;
            self.pending_chat_emit = true;
        }
        let attachment_count = attachment_updates.len();
        for (chat_id, message_id, thread_id, is_thumbnail) in attachment_updates {
            unidtk_api::log(format!(
                "telegram attachment: file={fid} ready chat={chat_id} message={message_id} thumb={is_thumbnail}"
            ));
            self.emit(
                "telegram-attachment-ready",
                json!({
                    "chatId": chat_id,
                    "threadId": thread_id,
                    "messageId": message_id,
                    "path": local_path.clone(),
                    "isThumbnail": is_thumbnail,
                }),
            );
        }
        let mut custom_emoji_matches = 0usize;
        if let Some(custom_ids) = self.custom_emoji_file_waiters.remove(&fid) {
            for cid in custom_ids {
                self.record_custom_emoji_path(cid, local_path.clone());
                custom_emoji_matches += 1;
            }
        }
        if was_requested
            && chat_matches == 0
            && attachment_count == 0
            && thumb_matches == 0
            && custom_emoji_matches == 0
        {
            unidtk_api::log(format!(
                "telegram file: file={fid} completed but matched no pending chat, attachment, or emoji"
            ));
        }
    }

    fn record_custom_emoji_path(&mut self, custom_emoji_id: String, path: String) {
        if self.custom_emojis.len() > 2000 {
            let keys_to_remove: Vec<_> = self.custom_emojis.keys().take(500).cloned().collect();
            for k in keys_to_remove {
                self.custom_emojis.remove(&k);
            }
        }
        self.custom_emojis.insert(custom_emoji_id.clone(), path.clone());

        for messages in self.messages.values_mut() {
            for msg in messages.iter_mut() {
                if let Some(ref mut items) = msg.reaction_items {
                    for item in items.iter_mut() {
                        if item.custom_emoji_id.as_deref() == Some(&custom_emoji_id) {
                            item.custom_emoji_path = Some(path.clone());
                        }
                    }
                }
            }
        }

        self.emit(
            "telegram-custom-emoji-ready",
            json!({
                "customEmojiId": custom_emoji_id,
                "path": path,
            }),
        );
    }

    fn request_custom_emojis(&mut self, ids: &[String]) {
        if self.td.is_none() || !self.authorized {
            return;
        }
        let now = Instant::now();
        self.custom_emojis_in_flight.retain(|_, start| start.elapsed() < Duration::from_secs(60));

        let mut to_request: Vec<String> = Vec::new();
        for id in ids {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            if self.custom_emojis.contains_key(id) {
                continue;
            }
            if let Some(started) = self.custom_emojis_in_flight.get(id) {
                if started.elapsed() < Duration::from_secs(15) {
                    continue;
                }
            }
            self.custom_emojis_in_flight.insert(id.to_string(), now);
            to_request.push(id.to_string());
        }

        if to_request.is_empty() {
            return;
        }

        for chunk in to_request.chunks(50) {
            let extra = self.alloc_extra();
            self.custom_emoji_requests.insert(extra, chunk.to_vec());
            let _ = self.send(json!({
                "@type": "getCustomEmojiStickers",
                "custom_emoji_ids": chunk,
                "@extra": extra
            }));
        }
    }

    fn handle_custom_emoji_stickers(&mut self, value: &Value) {
        let extra = value.get("@extra").and_then(|e| e.as_u64().or_else(|| e.as_i64().map(|v| v as u64)));
        let requested_ids = extra.and_then(|ex| self.custom_emoji_requests.remove(&ex));
        let Some(stickers) = value.get("stickers").and_then(Value::as_array) else {
            return;
        };

        for (idx, sticker) in stickers.iter().enumerate() {
            let custom_id = sticker
                .get("full_type")
                .and_then(|ft| ft.get("custom_emoji_id"))
                .map(td_id_to_string)
                .filter(|s| !s.is_empty() && s != "0")
                .or_else(|| {
                    sticker
                        .get("custom_emoji_id")
                        .map(td_id_to_string)
                        .filter(|s| !s.is_empty() && s != "0")
                })
                .or_else(|| {
                    requested_ids.as_ref().and_then(|ids| ids.get(idx).cloned())
                });

            let Some(cid) = custom_id else {
                continue;
            };

            let is_webp = sticker
                .get("format")
                .and_then(|f| f.get("@type"))
                .and_then(Value::as_str)
                == Some("stickerFormatWebp");

            let target_file = sticker
                .get("thumbnail")
                .and_then(|t| t.get("file"))
                .or_else(|| if is_webp { sticker.get("sticker") } else { None });

            let Some(file_obj) = target_file else {
                continue;
            };

            let (file_id, local_path) = file_info(file_obj);
            if let Some(path) = local_path {
                self.record_custom_emoji_path(cid, path);
            } else if let Some(fid) = file_id {
                self.custom_emoji_file_waiters
                    .entry(fid)
                    .or_default()
                    .push(cid);
                if !self.download_in_flight(fid) {
                    let _ = self.send(json!({
                        "@type": "downloadFile",
                        "file_id": fid,
                        "priority": 1,
                        "offset": 0,
                        "limit": 0,
                        "synchronous": false
                    }));
                    self.downloading_files.insert(fid, Instant::now());
                }
            }
        }
    }

    fn alloc_extra(&mut self) -> u64 {
        let extra = self.next_extra;
        self.next_extra += 1;
        extra
    }

    fn logout(&mut self) -> Result<TelegramStatus, String> {
        self.send(json!({"@type": "logOut"}))?;
        self.chats.clear();
        self.archived_chats.clear();
        self.clear_folder_runtime_state(true);
        clear_cached_folders(&self.active_account_id);
        self.messages.clear();
        self.user_statuses.clear();
        self.basic_group_members.clear();
        self.supergroup_members.clear();
        self.chat_online_counts.clear();
        self.chat_basic_group_ids.clear();
        self.chat_supergroup_ids.clear();
        self.basic_group_chats.clear();
        self.downloading_files.clear();
        self.attachment_file_owners.clear();
        self.chats_exhausted = false;
        self.archive_chats_exhausted = false;
        self.open_chat_id = None;
        Ok(self.status())
    }
}

/// Dedicated TDLib receive loop. TDLib requires a single receiver — this is the
/// only place that calls `td.receive`. Responses with a matching `@extra` are
/// routed to `pending`; everything else is handled as an update under a brief
/// inner-mutex lock (must not call `td_request` from handle_update).
///
/// `client_epoch` fences every update to the account generation that spawned
/// this client so a late update from a retiring client can never mutate or
/// poison another account's state or `redb` cache.
fn receiver_loop(
    td: Arc<TdJson>,
    inner: Arc<Mutex<TelegramInner>>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    shutdown: Arc<AtomicBool>,
    client_epoch: u64,
) {
    while !shutdown.load(Ordering::SeqCst) {
        let text = match td.receive(0.5) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            // One undecodable reply is skipped, like a JSON parse failure below.
            // Breaking here ended the receiver for good: the client stayed
            // "started" while every request timed out.
            Err(error) => {
                unidtk_api::log(format!("telegram: TDLib reply skipped: {error}"));
                continue;
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                unidtk_api::log(format!("telegram: TDLib JSON parse failed: {error}"));
                continue;
            }
        };
        let extra = value
            .get("@extra")
            .and_then(|e| e.as_u64().or_else(|| e.as_i64().map(|v| v as u64)));
        if let Some(extra) = extra {
            let sender = pending.lock().unwrap().remove(&extra);
            if let Some(tx) = sender {
                let _ = tx.send(value);
                continue;
            }
        }
        let (stale_epoch, emit_chat) = if let Ok(mut locked) = inner.lock() {
            if locked.account_epoch != client_epoch {
                (true, false)
            } else {
                locked.handle_update(value);
                (false, std::mem::take(&mut locked.pending_chat_emit))
            }
        } else {
            (false, false)
        };
        if stale_epoch {
            break;
        }
        if emit_chat {
            schedule_chat_update_emit(&inner);
        }
    }
}

/// Stop the receiver thread, join it, then drop TdJson (so destroy is not called
/// while the thread is blocked in receive).
fn shutdown_client(inner: &Arc<Mutex<TelegramInner>>) {
    let (handle, td) = {
        let mut g = inner.lock().unwrap();
        g.receiver_shutdown.store(true, Ordering::SeqCst);
        g.open_chat_id = None;
        if let Some(ref td) = g.td {
            // Wake a blocked receive (0.5s timeout also works; this speeds exit).
            let _ = td.send(
                &json!({
                    "@type": "getOption",
                    "name": "version",
                    "@extra": 0
                })
                .to_string(),
            );
        }
        g.pending.lock().unwrap().clear();
        g.reset_proxy_client_state();
        (g.receiver_handle.take(), g.td.take())
    };
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    drop(td);
}

/// Serializes the one-time TDLib load: two long commands that start together must not each
/// create a client and drop the loser.
static TD_LOAD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Load TDLib if needed and spawn the single receiver thread. Never holds the
/// inner mutex across TDLib waits.
fn ensure_started(inner: &Arc<Mutex<TelegramInner>>) -> Result<TelegramStatus, String> {
    // A module that was switched off stays off: status and chat-list polls call this,
    // and would otherwise load TDLib again behind the switch.
    if SUSPENDED.load(Ordering::SeqCst) {
        return Err("the Telegram module is switched off".into());
    }
    {
        let g = inner.lock().unwrap();
        if g.td.is_some() {
            return Ok(g.status());
        }
        // After a failed load, skip re-trying LoadLibrary until the cooldown
        // elapses (or save_config clears last_td_load_failure). Status/error
        // already live in mode/auth_state/auth_hint from the prior attempt.
        if let Some(failed_at) = g.last_td_load_failure {
            if failed_at.elapsed() < TD_LOAD_FAILURE_COOLDOWN {
                return Ok(g.status());
            }
        }
    }

    // One loader at a time: a second long command waits for the first instead of creating a
    // second TDLib client and dropping it — and account switches hold this same lock across
    // shutdown -> account_id swap -> start so a concurrent RPC cannot resurrect the old account.
    let _load_guard = TD_LOAD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_started_locked(inner, &_load_guard)
}

fn ensure_started_locked(
    inner: &Arc<Mutex<TelegramInner>>,
    _load_guard: &std::sync::MutexGuard<'_, ()>,
) -> Result<TelegramStatus, String> {
    if SUSPENDED.load(Ordering::SeqCst) {
        return Err("the Telegram module is switched off".into());
    }
    {
        let g = inner.lock().unwrap();
        if g.td.is_some() {
            return Ok(g.status());
        }
        if let Some(failed_at) = g.last_td_load_failure {
            if failed_at.elapsed() < TD_LOAD_FAILURE_COOLDOWN {
                return Ok(g.status());
            }
        }
    }

    let config = load_config();
    let api_id = std::env::var("TELEGRAM_API_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.api_id.clone())
        .parse::<i32>()
        .ok();
    let api_hash = std::env::var("TELEGRAM_API_HASH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.api_hash.clone());
    if api_id.is_none() || api_hash.trim().is_empty() {
        let mut g = inner.lock().unwrap();
        g.mode = "mock".into();
        g.auth_state = "missing_config".into();
        g.auth_hint = "Enter Telegram API ID, API hash and tdjson.dll path.".into();
        return Ok(g.status());
    }

    let tdjson_path = std::env::var("TDJSON_PATH")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| config.tdjson_path.clone())
        .trim()
        .to_string();
    let td = match TdJson::load(if tdjson_path.trim().is_empty() {
        bundled_tdjson_path().map(|path| path.to_string_lossy().to_string())
    } else {
        Some(tdjson_path)
    }) {
        Ok(td) => td,
        Err(error) => {
            inner.lock().unwrap().last_td_load_failure = Some(Instant::now());
            return Err(error);
        }
    };
    let td = Arc::new(td);

    {
        let mut g = inner.lock().unwrap();
        if g.td.is_some() {
            return Ok(g.status());
        }
        g.last_td_load_failure = None;
        let shutdown = Arc::new(AtomicBool::new(false));
        g.receiver_shutdown = shutdown.clone();
        g.pending.lock().unwrap().clear();
        let pending = g.pending.clone();
        let td_thread = td.clone();
        let inner_thread = Arc::clone(inner);
        g.td = Some(td.clone());
        // Fresh client: ids of proxy records from a previous client/account are
        // not ours to re-enable anymore.
        g.reset_proxy_client_state();
        g.client_started_at = Some(Instant::now());
        g.mode = "tdlib".into();
        g.auth_state = "starting".into();
        g.auth_hint = "TDLib loaded; waiting for authorization state.".into();
        // TDLib defaults to verbose stderr logging; the app journal is the
        // source of truth, so keep TDLib at warnings/errors by default.
        // Override with UNIDTK_TD_LOG_LEVEL (1..=5) when debugging TDLib itself.
        let verbosity: i64 = std::env::var("UNIDTK_TD_LOG_LEVEL")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(2);
        let _ = td.send(
            &json!({"@type": "setLogVerbosityLevel", "new_verbosity_level": verbosity})
                .to_string(),
        );
        let client_epoch = g.account_epoch;
        g.receiver_handle = Some(std::thread::spawn(move || {
            receiver_loop(td_thread, inner_thread, pending, shutdown, client_epoch);
        }));
        g.send(json!({"@type": "getAuthorizationState"}))?;
    }

    // If already authorized (existing session), fetch user info to restore
    // account metadata (phone, username) that may have been lost in config.
    {
        let mut g = inner.lock().unwrap();
        if g.authorized && g.td.is_some() {
            let _ = g.send(json!({
                "@type": "getMe",
                "@extra": EXTRA_MY_USER
            }));
        }
    }
    Ok(inner.lock().unwrap().status())
}

/// Send a TDLib request and wait for the matching `@extra` response **without**
/// holding the TelegramInner mutex across the wait.
fn td_request(
    inner: &Arc<Mutex<TelegramInner>>,
    request: Value,
    timeout: Duration,
) -> Result<Value, String> {
    td_request_scoped(inner, request, timeout, None)
}

fn td_request_scoped(
    inner: &Arc<Mutex<TelegramInner>>, mut request: Value, timeout: Duration,
    account_epoch: Option<u64>,
) -> Result<Value, String> {
    let (extra, rx, pending) = {
        let mut g = inner.lock().unwrap();
        if account_epoch.is_some_and(|epoch| epoch != g.account_epoch) {
            return Err("Telegram account changed".into());
        }
        let extra = g.alloc_extra();
        request["@extra"] = json!(extra);
        let td = g
            .td
            .as_ref()
            .ok_or_else(|| "TDLib is not loaded".to_string())?
            .clone();
        let (tx, rx) = mpsc::channel();
        let pending = g.pending.clone();
        pending.lock().unwrap().insert(extra, tx);
        td.send(&request.to_string())?;
        (extra, rx, pending)
    };
    match rx.recv_timeout(timeout) {
        Ok(value) => {
            if account_epoch.is_some_and(|epoch| epoch != inner.lock().unwrap().account_epoch) {
                return Err("Telegram account changed".into());
            }
            if value.get("@type").and_then(Value::as_str) == Some("error") {
                let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("TDLib request failed");
                return Err(format!("{code}: {message}"));
            }
            Ok(value)
        }
        Err(RecvTimeoutError::Timeout) => {
            pending.lock().unwrap().remove(&extra);
            Err("TDLib request timed out".into())
        }
        // The pending map was cleared (client shutdown/restart dropped the
        // sender). The request did not time out on the wire — reporting it as
        // a timeout would poison cooldown/backoff logic and the journal.
        Err(RecvTimeoutError::Disconnected) => {
            Err("TDLib client stopped".into())
        }
    }
}

/// After a successful auth request, wait briefly for `updateAuthorizationState`
/// (applied by the receiver thread) without holding the inner mutex.
fn await_auth_progress(inner: &Arc<Mutex<TelegramInner>>, previous_state: &str, timeout: Duration) {
    let until = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < until {
        {
            let g = inner.lock().unwrap();
            if g.auth_state != previous_state {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ── Commands ────────────────────────────────────────────────────────────────
// The answers keep the shapes of the Tauri commands of the same names, so the
// interface does not change. A command before `init` stored the runtime fails as
// "telegram is not ready".

unidtk_api::module_commands! {
    impl TelegramModule {
        read_only(long, parallel) "telegram_status" "Telegram runtime status" |this| Ok(status(&this.rt()?));
        read_ui(long, parallel) "telegram_chats" "Telegram chats" |this| Ok(chats(&this.rt()?));
        read_ui(long, parallel) "telegram_chats_archive" "Telegram archived chats" |this| Ok(archive_chats(&this.rt()?));
        read_ui(long, parallel) "telegram_folders" "Telegram chat folders" |this| Ok(chat_folders(&this.rt()?));
        read_ui(long, parallel) "telegram_chats_folder" "Chats inside a Telegram folder" |this, folder_id: i32| Ok(folder_chats(&this.rt()?, folder_id));
        write(long) "telegram_set_archived" "Move a chat to or from Archive" |this, request: TelegramArchiveRequest| set_chat_archived(&this.rt()?, request);
        read_ui(long, parallel) "telegram_messages" "Messages of a chat or a forum thread" |this, chat_id: String, thread_id: Option<i64>| match thread_id { Some(thread_id) if thread_id != 0 => messages_for_thread(&this.rt()?, chat_id, Some(thread_id)), _ => messages(&this.rt()?, chat_id), };
        read_ui(long, parallel) "telegram_composer_access" "Posting rights for the current Telegram account" |this, chat_id: String| composer_access(&this.rt()?, chat_id);
        read_ui(long, parallel) "telegram_get_message" "One message" |this, chat_id: String, message_id: String| get_message(&this.rt()?, chat_id, message_id);
        write(long) "telegram_mark_read" "Mark a chat as read" |this, chat_id: String| { mark_read(&this.rt()?, chat_id); Ok(()) };
        write(long, parallel) "telegram_view_visible" "Mark displayed incoming messages as seen" |this, request: interaction::VisibleRequest| interaction::view_visible(&this.rt()?, request);
        read_ui(long, parallel) "telegram_message_actions" "Get permissions for a Telegram message" |this, request: interaction::MessageRequest| interaction::message_actions(&this.rt()?, request);
        write(long) "telegram_retry_message" "Retry one failed Telegram message" |this, request: interaction::MessageRequest| interaction::retry_message(&this.rt()?, request);
        read_ui(long, parallel) "telegram_resolve_link" "Open a public Telegram link inside the widget" |this, request: interaction::LinkRequest| interaction::resolve_link(&this.rt()?, request);
        write(long) "telegram_open_chat" "Tell Telegram a chat is open" |this, chat_id: String| { open_chat(&this.rt()?, chat_id); Ok(()) };
        write(long) "telegram_close_chat" "Tell Telegram a chat is closed" |this, chat_id: Option<String>| { close_chat(&this.rt()?, chat_id); Ok(()) };
        read_ui(long, parallel) "telegram_older_messages" "Messages before a given one" |this, chat_id: String, before_message_id: String, thread_id: Option<i64>| match thread_id {
        Some(thread_id) if thread_id != 0 => older_messages_for_thread(&this.rt()?, chat_id, before_message_id, Some(thread_id)),
        _ => older_messages(&this.rt()?, chat_id, before_message_id),
    };
        read_ui(long, parallel) "telegram_messages_around" "Messages centered around a target message" |this, chat_id: String, message_id: String, thread_id: Option<i64>, limit: Option<u32>| messages_around(&this.rt()?, chat_id, message_id, thread_id, limit);
        write(long) "telegram_send_message" "Send a text message" |this, request: TelegramSendRequest| send_message(&this.rt()?, request);
        read_ui(long, parallel) "telegram_chat_members" "Members of a chat, filtered by a query" |this, chat_id: String, query: Option<String>| chat_members(&this.rt()?, chat_id, query.unwrap_or_default());
        write(long) "telegram_send_attachment" "Send a file" |this, request: TelegramSendAttachmentRequest| send_attachment(&this.rt()?, request);
        write(long) "telegram_set_phone" "Sign-in: the phone number" |this, phone: TelegramPhone| set_phone(&this.rt()?, phone);
        write(long) "telegram_check_code" "Sign-in: the code" |this, code: TelegramAuthCode| check_code(&this.rt()?, code);
        write(long) "telegram_check_password" "Sign-in: the password" |this, password: TelegramPassword| check_password(&this.rt()?, password);
        write(long) "telegram_set_email" "Sign-in: the e-mail address" |this, email: TelegramEmail| set_email(&this.rt()?, email);
        write(long) "telegram_check_email_code" "Sign-in: the e-mail code" |this, code: TelegramEmailCode| check_email_code(&this.rt()?, code);
        write(long) "telegram_register_user" "Sign-up: the name" |this, registration: TelegramRegistration| register_user(&this.rt()?, registration);
        read_ui(long, parallel) "telegram_get_config" "Telegram settings" |this| Ok(get_config());
        read_ui(long) "telegram_debug" "Diagnostic state of the client" |this| Ok(debug_info(&this.rt()?));
        write(long) "telegram_restart" "Restart the client" |this| Ok(restart(&this.rt()?));
        write(long) "telegram_save_config" "Save Telegram settings" |this, config: TelegramConfig| save_config(&this.rt()?, config);
        write(long) "telegram_logout" "Sign out" |this| logout(&this.rt()?);
        write(long, parallel) "telegram_download_file" "Download a file and return its path" |this, file_id: i32| download_file(&this.rt()?, file_id);
        write "telegram_set_ui_open" "Notify Telegram whether its panel is open (lazy worker lifecycle)" |this, open: bool| { this.set_ui_open(open); Ok(()) };
        write(long) "telegram_edit_message" "Edit a message" |this, request: TelegramEditMessageRequest| edit_message(&this.rt()?, request);
        write(long) "telegram_delete_messages" "Delete messages" |this, request: TelegramDeleteMessagesRequest| delete_messages(&this.rt()?, request);
        write(long) "telegram_set_reaction" "Set or remove a reaction" |this, request: TelegramReactionRequest| set_reaction(&this.rt()?, request);
        write(long) "telegram_get_custom_emoji_path" "Download a custom emoji and return its path" |this, custom_emoji_id: String| get_custom_emoji_path(&this.rt()?, &custom_emoji_id);
        write(long) "telegram_pin_message" "Pin a message" |this, request: TelegramPinMessageRequest| pin_message(&this.rt()?, request);
        write(long) "telegram_unpin_message" "Unpin a message" |this, request: TelegramPinMessageRequest| unpin_message(&this.rt()?, request);
        read_ui(long, parallel) "telegram_get_chat_pinned_message" "The pinned message of a chat" |this, chat_id: String, thread_id: Option<i64>| get_chat_pinned_message(&this.rt()?, chat_id, thread_id);
        read_ui(long, parallel) "telegram_get_chat_pinned_messages" "Pinned messages of a chat, newest first" |this, chat_id: String, thread_id: Option<i64>, limit: Option<u32>| get_chat_pinned_messages(&this.rt()?, chat_id, thread_id, limit);
        write(long) "telegram_forward_messages" "Forward messages" |this, request: TelegramForwardMessagesRequest| forward_messages(&this.rt()?, request);
        write(long) "telegram_delete_chat_history" "Clear a chat's history" |this, request: TelegramDeleteChatHistoryRequest| delete_chat_history(&this.rt()?, request);
        write(long) "telegram_send_callback_query" "Press an inline button" |this, request: TelegramCallbackQueryRequest| send_callback_query(&this.rt()?, request);
        read_ui(long, parallel) "telegram_get_forum_topics" "Topics of a forum" |this, request: TelegramForumTopicsRequest| get_forum_topics(&this.rt()?, request);
        read_ui(long, parallel) "telegram_list_accounts" "Signed-in accounts" |this| Ok(list_accounts(&this.rt()?));
        write(long) "telegram_switch_account" "Switch to another account" |this, account_id: String| switch_account(&this.rt()?, account_id);
        write(long) "telegram_add_account" "Start adding an account" |this| add_account(&this.rt()?);
        write(long) "telegram_remove_account" "Remove an account" |this, account_id: String| remove_account(&this.rt()?, account_id);
        write(long) "telegram_set_muted" "Mute or unmute notifications for a chat" |this, request: TelegramMuteRequest| set_chat_muted(&this.rt()?, request);
        write(long) "telegram_set_pinned_chat" "Pin or unpin a chat in the main list" |this, request: TelegramPinChatRequest| set_chat_pinned(&this.rt()?, request);
        write(long) "telegram_mark_unread" "Toggle unread marker on a chat" |this, request: TelegramMarkUnreadRequest| set_chat_marked_unread(&this.rt()?, request);
        write(long, parallel) "telegram_send_chat_action" "Send a chat activity indicator (typing/cancel)" |this, request: TelegramChatActionRequest| { send_chat_action(&this.rt()?, request); Ok(()) };
        read_ui(long, parallel) "telegram_search_messages" "Search messages inside a chat or topic" |this, request: TelegramSearchMessagesRequest| search_chat_messages(&this.rt()?, request);
        read_ui(long, parallel) "telegram_search_chats" "Search chats on Telegram server and public usernames" |this, query: String, limit: Option<u32>| search_chats(&this.rt()?, query, limit);
        read_ui(long, parallel) "telegram_storage_stats" "Fast TDLib disk cache statistics" |this| storage_stats(&this.rt()?);
        write(long) "telegram_optimize_storage" "Evict old TDLib media cache files" |this| optimize_storage(&this.rt()?);
        write(long, parallel) "telegram_open_file" "Open a downloaded Telegram media file with the default app" |this, path: String| { let _ = this; extras::open_tdlib_file(&path) };
        write(long, parallel) "telegram_reveal_file" "Show a downloaded Telegram media file in Explorer" |this, path: String| { let _ = this; extras::reveal_tdlib_file(&path) };
    }
}

pub fn status(runtime: &TelegramRuntime) -> TelegramStatus {
    if TD_PRESTART_IN_FLIGHT.load(Ordering::Acquire) {
        return runtime.inner.lock().unwrap().status();
    }
    let need_start = {
        let g = runtime.inner.lock().unwrap();
        g.td.is_none()
            && !g
                .last_td_load_failure
                .is_some_and(|t| t.elapsed() < TD_LOAD_FAILURE_COOLDOWN)
    };
    if need_start {
        if configured_tdlib_ready() {
            prestart_tdlib_async(Arc::clone(&runtime.inner));
            return runtime.inner.lock().unwrap().status();
        }
        if let Err(error) = ensure_started(&runtime.inner) {
            let mut inner = runtime.inner.lock().unwrap();
            inner.remember_error(error);
            return inner.status();
        }
    }
    runtime.inner.lock().unwrap().status()
}

/// Set by the single app-shutdown path so background workers exit cleanly.
static SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called once on the app-shutdown path to flush cached chats and wake workers.
pub fn begin_shutdown() {
    SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(inner) = TELEGRAM_RUNTIME_INNER.get() {
        let snap = {
            let mut g = inner.lock().unwrap();
            if g.authorized && g.chats_cache_dirty && !g.chats.is_empty() {
                g.chats_cache_dirty = false;
                Some((g.active_account_id.clone(), g.chats.values().cloned().collect::<Vec<_>>()))
            } else {
                None
            }
        };
        if let Some((account_id, chats)) = snap {
            save_cached_chats(&account_id, chats);
        }
    }
    if let Some((_, cvar)) = CHAT_UPDATE_BATCH.get() {
        cvar.notify_all();
    }
}

/// Canonical proxy mode. Empty/missing values and legacy removed managed modes
/// ("byedpi", "vless") map onto "none" (direct / system VPN TUN).
fn normalize_proxy_type(raw: Option<&str>) -> String {
    match raw.unwrap_or("").trim().to_lowercase().as_str() {
        "socks5" | "socks" => "socks5".to_string(),
        "http" => "http".to_string(),
        _ => "none".to_string(),
    }
}

/// Canonical connection-state key derived from TDLib's `connectionState…`
/// object name. TDLib reports `Ready`/`Connecting`/`ConnectingToProxy`/
/// `Updating`/`WaitingForNetwork` (after the prefix is trimmed). Older code
/// compared against `online`/`connecting`/`waitingForNetwork`, which never
/// matched — the stuck-connection heal was effectively dead.
fn normalize_connection_state(raw: &str) -> &'static str {
    match raw.trim_start_matches("connectionState") {
        "Ready" | "ready" | "online" => "ready",
        "Connecting" | "connecting" => "connecting",
        "ConnectingToProxy" | "connectingToProxy" => "connecting_to_proxy",
        "Updating" | "updating" => "updating",
        "WaitingForNetwork" | "waitingForNetwork" => "waiting_for_network",
        _ => "unknown",
    }
}

/// Identity of a proxy endpoint used to decide between re-enabling an existing
/// TDLib proxy record (`enableProxy`) and adding one (`addProxy`).
fn proxy_endpoint_key(kind: &str, username: &str, server: &str, port: u16) -> String {
    format!("{kind}://{username}@{server}:{port}")
}

fn proxy_kind_key(kind: Option<&str>) -> &'static str {
    match kind {
        Some("proxyTypeSocks5") => "socks5",
        Some("proxyTypeHttp") => "http",
        Some("proxyTypeMtproto") => "mtproto",
        _ => "unknown",
    }
}

/// Build the modern TDLib `addProxy` request:
/// `addProxy(proxy: Proxy, enable: Bool, comment: String)`.
///
/// The legacy flat shape (top-level `server`/`port`/`type`) is rejected by this
/// TDLib build with `400 Proxy must be non-empty`.
fn add_proxy_request(server: &str, port: u16, kind: Value, enable: bool) -> Value {
    json!({
        "@type": "addProxy",
        "proxy": {
            "@type": "proxy",
            "server": server,
            "port": port,
            "type": kind,
        },
        "enable": enable,
        "comment": "",
    })
}

fn socks5_proxy_type(username: &str, password: &str) -> Value {
    json!({"@type": "proxyTypeSocks5", "username": username, "password": password})
}

fn http_proxy_type(username: &str, password: &str) -> Value {
    json!({"@type": "proxyTypeHttp", "username": username, "password": password, "http_only": false})
}

/// Extract `(id, endpoint key)` from an `addedProxy` response, if it carries a
/// usable proxy record.
fn parse_added_proxy(value: &Value) -> Option<(i32, String)> {
    let id = value.get("id").and_then(Value::as_i64)? as i32;
    let proxy = value.get("proxy")?;
    let server = proxy.get("server").and_then(Value::as_str)?;
    let port = proxy.get("port").and_then(Value::as_i64)? as u16;
    let kind = proxy_kind_key(
        proxy
            .get("type")
            .and_then(|t| t.get("@type"))
            .and_then(Value::as_str),
    );
    let username = proxy
        .get("type")
        .and_then(|t| t.get("username"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Some((id, proxy_endpoint_key(kind, username, server, port)))
}

/// Drops any chats that were restored solely from `redb` cache (`cached_only_ids`)
/// and never confirmed by a live TDLib update for the active account. Must be called
/// once live `loadChats` + `getChats` has populated the account's real main list so
/// stale or cross-account cached entries cannot linger when `loadChats` caps at 300+.
fn prune_unconfirmed_cached_chats(g: &mut TelegramInner) -> usize {
    if g.cached_only_ids.is_empty() {
        return 0;
    }
    let stale: Vec<String> = g.cached_only_ids.drain().collect();
    let mut removed = 0usize;
    for id in stale {
        if g.chats.remove(&id).is_some() {
            removed += 1;
        }
        if let Ok(num) = id.parse::<i64>() {
            g.chat_titles_by_id.remove(&num);
        }
    }
    if removed > 0 {
        g.chats_cache_dirty = true;
    }
    removed
}

pub fn chats(runtime: &TelegramRuntime) -> Vec<TelegramChat> {
    let inner = &runtime.inner;
    if !TD_PRESTART_IN_FLIGHT.load(Ordering::Acquire) {
        let need_start = {
            let g = inner.lock().unwrap();
            g.td.is_none()
                && !g
                    .last_td_load_failure
                    .is_some_and(|t| t.elapsed() < TD_LOAD_FAILURE_COOLDOWN)
        };
        if need_start {
            if configured_tdlib_ready() {
                prestart_tdlib_async(Arc::clone(inner));
            } else if let Err(error) = ensure_started(inner) {
                inner.lock().unwrap().remember_error(error);
            }
        }
    }
    let start_epoch = {
        let g = inner.lock().unwrap();
        if !g.authorized {
            if !is_waiting_user_auth(&g.auth_state)
                && !g.chats.is_empty()
                && g.chats_cached_account.as_deref() == Some(g.active_account_id.as_str())
            {
                return g.sorted_snapshot(&g.chats);
            }
            return Vec::new();
        }
        if g.chats_exhausted {
            return g.sorted_snapshot(&g.chats);
        }
        g.account_epoch
    };
    // Cap main chat loading to 400 recent chats (2x the 200-chat UI window) so
    // accounts with thousands of historical chats do not bloat TDLib's SQLite
    // page cache and C++ heap; folder tabs and search load additional chats on demand.
    const BATCH: i64 = 100;
    const MAX_ROUNDS: usize = 4;
    let deadline = Instant::now() + CHATS_LOAD_DEADLINE;
    let mut loaded_from_tdlib = false;
    for _ in 0..MAX_ROUNDS {
        if Instant::now() >= deadline {
            unidtk_api::log(format!(
                "telegram: load chats: overall deadline ({}s) reached; returning partial list",
                CHATS_LOAD_DEADLINE.as_secs()
            ));
            break;
        }
        match td_request_scoped(
            inner,
            json!({"@type": "loadChats", "chat_list": null, "limit": BATCH}),
            CHATS_LOAD_REQUEST_TIMEOUT,
            Some(start_epoch),
        ) {
            Ok(_) => {
                loaded_from_tdlib = true;
                let g = inner.lock().unwrap();
                if g.account_epoch != start_epoch {
                    return Vec::new();
                }
                if g.chats.len() >= 300 {
                    break;
                }
            }
            Err(error) if error.starts_with("404:") || error.contains("Not Found") => {
                let mut g = inner.lock().unwrap();
                if g.account_epoch != start_epoch {
                    return Vec::new();
                }
                g.chats_exhausted = true;
                prune_unconfirmed_cached_chats(&mut g);
                g.chats_cache_dirty = true;
                loaded_from_tdlib = true;
                break;
            }
            Err(error) if error == "Telegram account changed" => {
                return Vec::new();
            }
            Err(error) if error.contains("timed out") => {
                let conn_state = inner.lock().unwrap().connection_state.clone();
                if matches!(conn_state.as_str(), "updating" | "connecting" | "connecting_to_proxy") {
                    unidtk_api::log(format!(
                        "telegram: load chats timed out while {conn_state}; retrying within deadline"
                    ));
                    continue;
                }
                unidtk_api::log(format!("telegram: load chats: {error}"));
                break;
            }
            Err(error) => {
                unidtk_api::log(format!("telegram: load chats: {error}"));
                break;
            }
        }
    }
    // Touch the main list so TDLib materializes positions. Do not prune live
    // self.chats against the returned ids — getChats is still capped by its
    // limit — but once live TDLib confirms chats, purge any unconfirmed
    // `cached_only_ids` restored from `redb` so stale/foreign cache rows cannot
    // survive when `loadChats` stops at the 300-chat cap instead of 404.
    match td_request_scoped(
        inner,
        json!({"@type": "getChats", "chat_list": null, "limit": 400}),
        CHATS_LOAD_REQUEST_TIMEOUT,
        Some(start_epoch),
    ) {
        Ok(resp) => {
            let mut g = inner.lock().unwrap();
            if g.account_epoch != start_epoch {
                return Vec::new();
            }
            let live_count = resp
                .get("chat_ids")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            if loaded_from_tdlib || live_count > 0 {
                let removed = prune_unconfirmed_cached_chats(&mut g);
                if removed > 0 {
                    unidtk_api::log(format!(
                        "telegram: pruned {removed} unconfirmed cached chat(s) after live sync"
                    ));
                }
            }
            if g.chats.len() >= 300 {
                g.chats_exhausted = true;
            }
        }
        Err(error) if error == "Telegram account changed" => return Vec::new(),
        Err(error) => {
            unidtk_api::log(format!("telegram: getChats (main list) failed, the list may be incomplete: {error}"));
            let mut g = inner.lock().unwrap();
            if g.account_epoch != start_epoch {
                return Vec::new();
            }
            if g.chats.len() >= 300 {
                g.chats_exhausted = true;
            }
        }
    }
    let (list, cache_snap) = {
        let mut g = inner.lock().unwrap();
        if g.account_epoch != start_epoch {
            return Vec::new();
        }
        let mut list: Vec<TelegramChat> = g.chats.values().cloned().collect();
        for chat in list.iter_mut() {
            g.enrich_chat_meta(chat);
        }
        let snap = if g.authorized
            && !list.is_empty()
            && g.chats_cache_dirty
            && g.cached_only_ids.is_empty()
        {
            g.chats_cache_dirty = false;
            Some((g.active_account_id.clone(), list.clone()))
        } else {
            None
        };
        (list, snap)
    };
    if let Some((account_id, chats)) = cache_snap {
        save_cached_chats(&account_id, chats);
    }
    sorted_chats(list)
}

/// Return chats in Telegram's Archive list. The Main and Archive maps are
/// populated only by TDLib list membership updates, so loading one list cannot
/// accidentally make its chats appear in the other.
pub fn archive_chats(runtime: &TelegramRuntime) -> Vec<TelegramChat> {
    let inner = &runtime.inner;
    if let Err(error) = ensure_started(inner) {
        inner.lock().unwrap().remember_error(error);
    }
    if !inner.lock().unwrap().authorized {
        return Vec::new();
    }
    {
        let guard = inner.lock().unwrap();
        if guard.archive_chats_exhausted {
            return guard.sorted_snapshot(&guard.archived_chats);
        }
    }

    const BATCH: i64 = 100;
    const MAX_ROUNDS: usize = 2;
    let deadline = Instant::now() + CHATS_LOAD_DEADLINE;
    for _ in 0..MAX_ROUNDS {
        if Instant::now() >= deadline {
            unidtk_api::log(format!(
                "telegram: load archive: overall deadline ({}s) reached; returning partial list",
                CHATS_LOAD_DEADLINE.as_secs()
            ));
            break;
        }
        match td_request(
            inner,
            json!({
                "@type": "loadChats",
                "chat_list": { "@type": "chatListArchive" },
                "limit": BATCH
            }),
            Duration::from_secs(2),
        ) {
            Ok(_) => {}
            Err(error) if error.starts_with("404:") || error.contains("Not Found") => {
                inner.lock().unwrap().archive_chats_exhausted = true;
                break;
            }
            Err(error) => {
                unidtk_api::log(format!("telegram: load archive: {error}"));
                break;
            }
        }
    }
    inner.lock().unwrap().archive_chats_exhausted = true;
    if let Err(error) = td_request(
        inner,
        json!({
            "@type": "getChats",
            "chat_list": { "@type": "chatListArchive" },
            "limit": 200
        }),
        Duration::from_secs(2),
    ) {
        unidtk_api::log(format!("telegram: getChats (archive) failed, the list may be incomplete: {error}"));
    }
    let guard = inner.lock().unwrap();
    guard.sorted_snapshot(&guard.archived_chats)
}

pub fn chat_folders(runtime: &TelegramRuntime) -> TelegramFoldersSnapshot {
    runtime.inner.lock().unwrap().folders_snapshot()
}

pub fn folder_chats(runtime: &TelegramRuntime, folder_id: i32) -> Vec<TelegramChat> {
    let inner = &runtime.inner;
    if let Err(error) = ensure_started(inner) {
        inner.lock().unwrap().remember_error(error);
    }
    if !inner.lock().unwrap().authorized {
        return Vec::new();
    }
    const BATCH: i64 = 100;
    let folder_list = json!({ "@type": "chatListFolder", "chat_folder_id": folder_id });
    let deadline = Instant::now() + CHATS_LOAD_DEADLINE;
    for _ in 0..30 {
        if inner.lock().unwrap().folder_chats_exhausted.contains(&folder_id) {
            break;
        }
        if Instant::now() >= deadline {
            unidtk_api::log(format!(
                "telegram: load folder {folder_id}: overall deadline ({}s) reached; returning partial list",
                CHATS_LOAD_DEADLINE.as_secs()
            ));
            break;
        }
        match td_request(
            inner,
            json!({
                "@type": "loadChats",
                "chat_list": folder_list,
                "limit": BATCH
            }),
            Duration::from_secs(2),
        ) {
            Ok(_) => {}
            Err(error) if error.starts_with("404:") || error.contains("Not Found") => {
                inner.lock().unwrap().folder_chats_exhausted.insert(folder_id);
                break;
            }
            Err(error) => {
                unidtk_api::log(format!("telegram: load folder {folder_id}: {error}"));
                break;
            }
        }
    }

    let ordered_ids: Option<Vec<String>> = match td_request(
        inner,
        json!({
            "@type": "getChats",
            "chat_list": folder_list,
            "limit": 1000
        }),
        Duration::from_secs(3),
    ) {
        Ok(val) => val
            .get("chat_ids")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(td_id_to_string).filter(|id| !id.is_empty()).collect()),
        Err(error) => {
            unidtk_api::log(format!("telegram: getChats (folder {folder_id}) failed: {error}"));
            None
        }
    };

    if let Some(ids) = ordered_ids {
        // Fetch any chat in this folder not yet materialized in memory (e.g. archived chats pinned in a folder).
        let missing: Vec<String> = {
            let g = inner.lock().unwrap();
            ids.iter()
                .filter(|cid| !g.chats.contains_key(*cid) && !g.archived_chats.contains_key(*cid))
                .take(40)
                .cloned()
                .collect()
        };
        let mut fetched_extras: HashMap<String, TelegramChat> = HashMap::new();
        for cid in missing {
            if Instant::now() >= deadline {
                break;
            }
            if let Ok(raw) = td_request(
                inner,
                json!({ "@type": "getChat", "chat_id": parse_chat_id(&cid) }),
                Duration::from_secs(2),
            ) {
                if raw.get("@type").and_then(Value::as_str) == Some("chat") {
                    let parsed = parse_chat(&raw);
                    fetched_extras.insert(cid, parsed);
                }
            }
        }
        let g = inner.lock().unwrap();
        let positions = g.folder_positions.get(&folder_id);
        let mut out = Vec::with_capacity(ids.len());
        for cid in ids {
            let Some(mut chat) = g
                .chats
                .get(&cid)
                .or_else(|| g.archived_chats.get(&cid))
                .cloned()
                .or_else(|| fetched_extras.get(&cid).cloned())
            else {
                continue;
            };
            g.enrich_chat_meta(&mut chat);
            if let Some(&(order, pinned)) = positions.and_then(|m| m.get(&cid)) {
                chat.order = order;
                chat.favorite = pinned;
            } else {
                chat.favorite = false;
            }
            out.push(chat);
        }
        return out;
    }

    // Fallback to tracked folder positions if `getChats` timed out.
    let g = inner.lock().unwrap();
    let Some(positions) = g.folder_positions.get(&folder_id) else {
        return Vec::new();
    };
    let list: Vec<TelegramChat> = positions
        .iter()
        .filter_map(|(cid, &(order, pinned))| {
            let mut chat = g.chats.get(cid).or_else(|| g.archived_chats.get(cid))?.clone();
            g.enrich_chat_meta(&mut chat);
            chat.order = order;
            chat.favorite = pinned;
            Some(chat)
        })
        .collect();
    sorted_chats(list)
}

pub fn set_chat_archived(
    runtime: &TelegramRuntime,
    request: TelegramArchiveRequest,
) -> Result<(), String> {
    if request.chat_id.trim().is_empty() {
        return Err("chat_id is empty".into());
    }
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let list_type = if request.archived {
        "chatListArchive"
    } else {
        "chatListMain"
    };
    td_request(
        inner,
        json!({
            "@type": "addChatToList",
            "chat_id": parse_chat_id(&request.chat_id),
            "chat_list": { "@type": list_type }
        }),
        Duration::from_secs(5),
    )?;
    Ok(())
}

/// Cache key for a chat's message history. Forum topic threads are stored
/// under `chat_id::<thread_id>` so the main chat and each topic keep separate
/// history windows.
fn cache_key_for(chat_id: &str, thread_id: Option<i64>) -> String {
    match thread_id.filter(|id| *id != 0) {
        Some(thread_id) => format!("{chat_id}::{thread_id}"),
        None => chat_id.to_string(),
    }
}

fn thread_id_from_message(message: &Value) -> Option<i64> {
    message
        .get("topic_id")
        .filter(|topic| topic.get("@type").and_then(Value::as_str) == Some("messageTopicForum"))
        .and_then(|topic| topic.get("forum_topic_id"))
        .and_then(Value::as_i64)
        .filter(|id| *id != 0)
        .or_else(|| {
            message
                .get("message_thread_id")
                .and_then(Value::as_i64)
                .filter(|id| *id != 0)
        })
}

fn forum_thread_for_update(message: &Value, chat: Option<&TelegramChat>) -> Option<i64> {
    // Current TDLib carries a typed forum ID even if the sidebar/chat metadata
    // has not arrived yet (cold start, archive, an off-list linked child).
    if message.get("topic_id").is_some_and(|topic| !topic.is_null()) {
        return message.pointer("/topic_id/@type").and_then(Value::as_str)
            .filter(|kind| *kind == "messageTopicForum")
            .and_then(|_| json_i64(message.pointer("/topic_id/forum_topic_id")))
            .filter(|id| *id > 0);
    }
    chat.filter(|c| c.is_forum == Some(true)).and_then(|_| thread_id_from_message(message))
}

fn message_cache_keys_for_chat(
    messages: &HashMap<String, Vec<TelegramMessage>>,
    chat_id: &str,
) -> Vec<(String, Option<i64>)> {
    let thread_prefix = format!("{chat_id}::");
    messages
        .keys()
        .filter_map(|key| {
            if key == chat_id {
                Some((key.clone(), None))
            } else {
                key.strip_prefix(&thread_prefix)
                    .and_then(|suffix| suffix.parse::<i64>().ok())
                    .map(|thread_id| (key.clone(), Some(thread_id)))
            }
        })
        .collect()
}

fn split_message_cache_key(cache_key: &str) -> (&str, Option<i64>) {
    if let Some((chat_id, thread_id)) = cache_key.rsplit_once("::") {
        if let Ok(thread_id) = thread_id.parse::<i64>() {
            return (chat_id, Some(thread_id));
        }
    }
    (cache_key, None)
}

fn history_request(
    chat_id: &str,
    thread_id: Option<i64>,
    from_message_id: i64,
    limit: i64,
    only_local: bool,
) -> Value {
    match thread_id.filter(|id| *id != 0) {
        Some(forum_topic_id) => json!({
            "@type": "getForumTopicHistory",
            "chat_id": parse_chat_id(chat_id),
            "forum_topic_id": forum_topic_id,
            "from_message_id": from_message_id,
            "offset": 0,
            "limit": limit
        }),
        None => json!({
            "@type": "getChatHistory",
            "chat_id": parse_chat_id(chat_id),
            "from_message_id": from_message_id,
            "offset": 0,
            "limit": limit,
            "only_local": only_local
        }),
    }
}

pub fn messages(runtime: &TelegramRuntime, chat_id: String) -> Result<Vec<TelegramMessage>, String> {
    messages_for_thread(runtime, chat_id, None)
}

/// Fetch chat history for a chat or forum topic. Topics use TDLib's dedicated
/// Collects history pages backward until `min_target` unique valid messages are gathered,
/// TDLib returns an empty/non-advancing page, or `max_rounds` is hit.
///
/// TDLib's `getChatHistory` / `getForumTopicHistory` often returns only 1 cached message
/// (e.g. `last_message` of an uncached group) on the first call and expects callers to
/// advance `from_message_id` to the oldest received ID.
fn collect_history_pages<F>(
    initial: Vec<TelegramMessage>,
    min_target: usize,
    max_rounds: usize,
    mut fetch: F,
) -> (Vec<TelegramMessage>, Option<String>)
where
    F: FnMut(i64) -> Result<Vec<TelegramMessage>, String>,
{
    let mut collected: Vec<TelegramMessage> = initial
        .into_iter()
        .filter(|m| parse_chat_id(&m.id) > 0)
        .collect();
    collected.sort_by_key(|m| parse_chat_id(&m.id));
    collected.dedup_by_key(|m| parse_chat_id(&m.id));
    let mut last_error = None;
    for _ in 0..max_rounds {
        if collected.len() >= min_target {
            break;
        }
        let cursor = collected
            .first()
            .map(|m| parse_chat_id(&m.id))
            .unwrap_or(0);
        match fetch(cursor) {
            Ok(batch) => {
                let valid: Vec<TelegramMessage> = batch
                    .into_iter()
                    .filter(|m| parse_chat_id(&m.id) > 0)
                    .collect();
                if valid.is_empty() {
                    break;
                }
                let prev_len = collected.len();
                let prev_oldest = collected.first().map(|m| parse_chat_id(&m.id));
                collected = merge_messages(collected, valid);
                collected.retain(|m| parse_chat_id(&m.id) > 0);
                let new_oldest = collected.first().map(|m| parse_chat_id(&m.id));
                let progressed = collected.len() > prev_len
                    && match (prev_oldest, new_oldest) {
                        (Some(prev), Some(now)) => now < prev,
                        (None, Some(_)) => true,
                        _ => false,
                    };
                if !progressed {
                    break;
                }
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }
    (collected, last_error)
}

/// getForumTopicHistory request; each thread is cached under its own key.
pub fn messages_for_thread(
    runtime: &TelegramRuntime,
    chat_id: String,
    thread_id: Option<i64>,
) -> Result<Vec<TelegramMessage>, String> {
    const INITIAL_TARGET_MESSAGES: usize = 30;
    const MAX_REMOTE_ROUNDS: usize = 4;
    let deadline = Instant::now() + Duration::from_secs(8);
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let thread_id = thread_id.filter(|id| *id != 0);
    let cache_key = cache_key_for(chat_id.as_str(), thread_id);
    if let Some(topic_id) = thread_id {
        let epoch = inner.lock().unwrap().account_epoch;
        let (collected, remote_error) =
            collect_history_pages(Vec::new(), INITIAL_TARGET_MESSAGES, MAX_REMOTE_ROUNDS, |cursor| {
                if Instant::now() >= deadline {
                    return Ok(Vec::new());
                }
                fetch_forum_history(inner, &chat_id, topic_id, cursor, epoch)
            });
        let mut g = inner.lock().unwrap();
        if g.account_epoch != epoch {
            return Err("Telegram account changed".into());
        }
        if !collected.is_empty() {
            return Ok(remember_forum_history(&mut g, &cache_key, collected));
        }
        return history_or_error(
            g.messages.get(&cache_key).cloned().unwrap_or_default(),
            remote_error,
        );
    }
    let local_request = history_request(&chat_id, None, 0, 100, true);
    let mut local_messages = Vec::new();
    match td_request(inner, local_request, Duration::from_millis(700)) {
        Ok(response) => {
            let mut g = inner.lock().unwrap();
            if let Some(parsed) = g.parse_messages(&response) {
                local_messages = parsed;
            }
        }
        Err(error) => {
            unidtk_api::log(format!(
                "telegram: history local failed for {chat_id}: {error}"
            ));
        }
    }
    let (collected, remote_error) =
        collect_history_pages(local_messages, INITIAL_TARGET_MESSAGES, MAX_REMOTE_ROUNDS, |cursor| {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem < Duration::from_millis(400) {
                return Ok(Vec::new());
            }
            let req = history_request(&chat_id, None, cursor, 100, false);
            let response = td_request(inner, req, rem.min(Duration::from_secs(5)))?;
            let mut g = inner.lock().unwrap();
            g.parse_messages(&response)
                .ok_or_else(|| "Unexpected Telegram history response".to_string())
        });
    let mut g = inner.lock().unwrap();
    if !collected.is_empty() {
        let existing = g.messages.remove(&cache_key).unwrap_or_default();
        let mut merged = merge_messages(existing, collected);
        trim_messages_to_cap(&mut merged, MAX_CACHED_MESSAGES_PER_CHAT);
        g.messages.insert(cache_key.clone(), merged);
    }
    history_or_error(g.messages.get(&cache_key).cloned().unwrap_or_default(), remote_error)
}

fn remember_forum_history(g: &mut TelegramInner, key: &str, list: Vec<TelegramMessage>) -> Vec<TelegramMessage> {
    let existing = g.messages.remove(key).unwrap_or_default();
    // Live updates already in the worker cache are newer than a request's
    // snapshot. Keep them if both contain the same message id.
    let mut merged = merge_messages(list, existing);
    trim_messages_to_cap(&mut merged, MAX_CACHED_MESSAGES_PER_CHAT);
    g.messages.insert(key.to_string(), merged.clone());
    merged
}

fn fetch_forum_history(
    inner: &Arc<Mutex<TelegramInner>>, chat_id: &str, topic_id: i64, before: i64, epoch: u64,
) -> Result<Vec<TelegramMessage>, String> {
    let request = history_request(chat_id, Some(topic_id), before, 100, false);
    let response = td_request_scoped(inner, request, Duration::from_secs(5), Some(epoch))?;
    let mut g = inner.lock().unwrap();
    if g.account_epoch != epoch {
        return Err("Telegram account changed".into());
    }
    g.parse_messages(&response)
        .map(|messages| forum_history_rows(messages, topic_id))
        .ok_or_else(|| "Unexpected Telegram topic history response".to_string())
}

fn forum_history_rows(messages: Vec<TelegramMessage>, topic_id: i64) -> Vec<TelegramMessage> {
    // Older TDLib responses may omit the topic in a dedicated history RPC.
    // If they do supply it, a mismatching topic must never leak across tabs.
    messages.into_iter().filter(|m| !m.id.is_empty() &&
        m.message_thread_id.is_none_or(|id| id == topic_id)).collect()
}

fn history_or_error(messages: Vec<TelegramMessage>, remote_error: Option<String>) -> Result<Vec<TelegramMessage>, String> {
    match (messages.is_empty(), remote_error) {
        (true, Some(error)) => Err(error),
        _ => Ok(messages),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramComposerAccess {
    pub can_post: Option<bool>,
    pub can_edit_existing: Option<bool>,
}

fn chat_composer_access(chat: &Value, group: &Value) -> TelegramComposerAccess {
    use TelegramComposerAccess as Access;
    let denied = Access { can_post: Some(false), can_edit_existing: Some(false) };
    let chat_type = &chat["type"];
    let Some(kind) = chat_type["@type"].as_str() else { return Access::default() };
    let status = &group["status"];
    let Some(role) = status["@type"].as_str() else { return Access::default() };
    match kind {
        "chatTypeSupergroup" if chat_type["is_channel"].as_bool() == Some(true)
            || group["is_channel"].as_bool() == Some(true) => {
            match role {
                "chatMemberStatusCreator" if status["is_member"].as_bool() != Some(false) =>
                    Access { can_post: Some(true), can_edit_existing: Some(true) },
                "chatMemberStatusCreator" => Access::default(),
                "chatMemberStatusAdministrator" => Access {
                    can_post: status["rights"]["can_post_messages"].as_bool(),
                    can_edit_existing: status["rights"]["can_edit_messages"].as_bool(),
                },
                "chatMemberStatusMember" | "chatMemberStatusLeft"
                | "chatMemberStatusRestricted" | "chatMemberStatusBanned" => denied,
                _ => Access::default(),
            }
        }
        "chatTypeSupergroup" if chat_type["is_channel"].as_bool().is_none()
            && group["is_channel"].as_bool().is_none() => Access::default(),
        "chatTypeBasicGroup" | "chatTypeSupergroup" => {
            match role {
                "chatMemberStatusBanned" => denied,
                "chatMemberStatusLeft" if kind == "chatTypeBasicGroup"
                    || group["join_to_send_messages"].as_bool() == Some(true) => denied,
                "chatMemberStatusMember" | "chatMemberStatusRestricted" => {
                    let permissions = if role == "chatMemberStatusRestricted" {
                        &status["permissions"]
                    } else {
                        &chat["permissions"]
                    };
                    // These are exactly the input types sent by this composer. Unknown or
                    // partial metadata never disables it and group defaults never gate admins.
                    const SUPPORTED: [&str; 4] = [
                        "can_send_basic_messages", "can_send_photos",
                        "can_send_documents", "can_send_other_messages",
                    ];
                    if SUPPORTED.iter().all(|&key| permissions[key].as_bool() == Some(false)) {
                        Access { can_post: Some(false), can_edit_existing: None }
                    } else {
                        Access::default()
                    }
                }
                _ => Access::default(),
            }
        }
        _ => Access::default(),
    }
}

pub fn composer_access(runtime: &TelegramRuntime, chat_id: String) -> Result<TelegramComposerAccess, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Ok(TelegramComposerAccess::default());
    }
    let id = parse_chat_id(&chat_id);
    if id == 0 { return Ok(TelegramComposerAccess::default()); }
    let timeout = Duration::from_secs(2);
    let chat = td_request(inner, json!({"@type": "getChat", "chat_id": id}), timeout)?;
    let kind = &chat["type"];
    let group_request = match kind["@type"].as_str() {
        Some("chatTypeSupergroup") => kind["supergroup_id"].as_i64().map(|id| json!({"@type": "getSupergroup", "supergroup_id": id})),
        Some("chatTypeBasicGroup") => kind["basic_group_id"].as_i64().map(|id| json!({"@type": "getBasicGroup", "basic_group_id": id})),
        _ => None,
    };
    let Some(request) = group_request else { return Ok(TelegramComposerAccess::default()); };
    let group = td_request(inner, request, timeout)?;
    Ok(chat_composer_access(&chat, &group))
}

pub fn mark_read(runtime: &TelegramRuntime, chat_id: String) {
    let changed = {
        let mut guard = runtime.inner.lock().unwrap();
        let inner = &mut *guard;
        if !inner.authorized || inner.td.is_none() {
            return;
        }
        if let Some(chat) = inner
            .chats
            .get_mut(&chat_id)
            .or_else(|| inner.archived_chats.get_mut(&chat_id))
        {
            chat.unread = 0;
            chat.is_marked_unread = false;
            inner.chats_cache_dirty = true;
        }
        let cached = inner
            .messages
            .get(&chat_id)
            .cloned()
            .unwrap_or_default();
        inner.mark_messages_read(&chat_id, &cached);
        inner.chats_cache_dirty
    };
    if changed {
        schedule_chat_update_emit(&runtime.inner);
    }
}

pub fn get_message(
    runtime: &TelegramRuntime,
    chat_id: String,
    message_id: String,
) -> Result<TelegramMessage, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let cid = parse_chat_id(&chat_id);
    let mid = parse_chat_id(&message_id);
    let res = td_request(
        inner,
        json!({
            "@type": "getMessage",
            "chat_id": cid,
            "message_id": mid
        }),
        Duration::from_secs(5),
    )?;
    let msg = {
        let mut guard = inner.lock().unwrap();
        guard.parse_message(&res)
    };
    Ok(msg)
}

pub fn get_chat_pinned_message(
    runtime: &TelegramRuntime,
    chat_id: String,
    thread_id: Option<i64>,
) -> Result<Option<TelegramMessage>, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let cid = parse_chat_id(&chat_id);
    let thread = thread_id.filter(|&id| id != 0);

    let req = match thread {
        Some(topic_id) => json!({
            "@type": "searchChatMessages",
            "chat_id": cid,
            "query": "",
            "from_message_id": 0,
            "offset": 0,
            "limit": 1,
            "filter": { "@type": "searchMessagesFilterPinned" },
            "topic_id": { "@type": "messageTopicForum", "forum_topic_id": topic_id }
        }),
        None => json!({
            "@type": "getChatPinnedMessage",
            "chat_id": cid
        }),
    };

    match td_request(inner, req, CHAT_PINNED_REQUEST_TIMEOUT) {
        Ok(res) => {
            let res_type = res.get("@type").and_then(Value::as_str).unwrap_or("");
            if res_type == "message" {
                let mut guard = inner.lock().unwrap();
                Ok(Some(guard.parse_message(&res)))
            } else if matches!(res_type, "messages" | "foundChatMessages") {
                if let Some(first_msg) = res["messages"].as_array().and_then(|arr| arr.iter().find(|msg| {
                    thread.is_none_or(|topic| thread_id_from_message(msg).is_none_or(|id| id == topic))
                })) {
                    let mut guard = inner.lock().unwrap();
                    Ok(Some(guard.parse_message(first_msg)))
                } else {
                    Ok(None)
                }
            } else {
                Ok(None)
            }
        }
        Err(err) if is_no_pinned_message_error(&err) => {
            Ok(None)
        }
        Err(err) => {
            throttle_pin_error_log(inner, &chat_id, &err);
            // A timeout or transport failure says nothing about whether the
            // chat has a pinned message. Surface the error instead of masking
            // it as "no pin": the frontend cools this chat's pin requests
            // down and retries once the transport can answer again.
            Err(format!("pinned message lookup failed: {err}"))
        }
    }
}

/// How many pinned messages the pin bar may page through. TDLib keeps the whole
/// list server-side; users pin years-old messages, so the walk must reach deep
/// into the history, not just the newest few.
pub const MAX_PINNED_MESSAGES: u32 = 500;

/// TDLib caps a single searchChatMessages page at 100 messages.
const PINNED_PAGE_LIMIT: i64 = 100;
/// Upper bound on search pages so a broken cursor can never loop forever.
const PINNED_MAX_PAGES: usize = 40;
/// Total wall-clock budget for the multi-page pinned walk.
const PINNED_TOTAL_BUDGET: Duration = Duration::from_secs(25);

/// Pure cursor step for the pinned-message pagination: given one
/// searchChatMessages reply and the cursor it was requested with, return the
/// next `from_message_id`, or `None` when the walk must stop.
///
/// TDLib quirk: `searchMessagesFilterPinned` may return FEWER messages than the
/// limit — including an empty `messages` array — on intermediate pages while
/// `next_from_message_id != 0`, especially when pins are old or sparse in the
/// chat history. An empty page therefore does NOT terminate the walk; only a
/// zero or non-advancing cursor does.
fn next_pinned_cursor(res: &Value, current_from: i64) -> Option<i64> {
    let next = json_i64(res.get("next_from_message_id")).unwrap_or(0);
    if next == 0 || next == current_from {
        None
    } else {
        Some(next)
    }
}

/// The pinned messages of a chat or forum topic, newest first, for the pin bar's
/// multi-pin navigation. `getChatPinnedMessage` answers with one message only, so
/// this walks the pinned search filter page by page — the same query the topic
/// branch of [`get_chat_pinned_message`] already uses — because a single search
/// page can come back empty while older pins still exist further back.
pub fn get_chat_pinned_messages(
    runtime: &TelegramRuntime,
    chat_id: String,
    thread_id: Option<i64>,
    limit: Option<u32>,
) -> Result<Vec<TelegramMessage>, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let cid = parse_chat_id(&chat_id);
    let limit = clamp_pinned_limit(limit) as usize;
    let thread = thread_id.filter(|&id| id != 0);
    let started = Instant::now();
    let mut pins: Vec<TelegramMessage> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut from_message_id: i64 = 0;
    let mut pages = 0usize;
    let mut first_error: Option<String> = None;

    while pins.len() < limit && pages < PINNED_MAX_PAGES && started.elapsed() < PINNED_TOTAL_BUDGET {
        pages += 1;
        let mut req = json!({
            "@type": "searchChatMessages",
            "chat_id": cid,
            "query": "",
            "from_message_id": from_message_id,
            "offset": 0,
            "limit": PINNED_PAGE_LIMIT,
            "filter": { "@type": "searchMessagesFilterPinned" }
        });
        if let Some(topic_id) = thread {
            req["topic_id"] = json!({ "@type": "messageTopicForum", "forum_topic_id": topic_id });
        }
        let remaining = PINNED_TOTAL_BUDGET.saturating_sub(started.elapsed());
        let page_timeout = CHAT_PINNED_REQUEST_TIMEOUT.min(remaining.max(Duration::from_secs(1)));
        match td_request(inner, req, page_timeout) {
            Ok(res) => {
                if let Some(found) = res["messages"].as_array() {
                    let mut guard = inner.lock().unwrap();
                    for msg in found {
                        // Topic filter is a safety net on top of the server-side
                        // topic_id: never drop a pin that carries no topic id,
                        // and never mix in pins of a different forum topic.
                        if let Some(topic) = thread {
                            if let Some(id) = thread_id_from_message(msg) {
                                if id != topic {
                                    continue;
                                }
                            }
                        }
                        let id = msg.get("id").map(td_id_to_string).unwrap_or_default();
                        if id.is_empty() || !seen.insert(id) {
                            continue;
                        }
                        pins.push(guard.parse_message(msg));
                        if pins.len() >= limit {
                            break;
                        }
                    }
                }
                match next_pinned_cursor(&res, from_message_id) {
                    Some(next) => from_message_id = next,
                    None => break,
                }
            }
            Err(err) if is_no_pinned_message_error(&err) => break,
            Err(err) => {
                if pages == 1 && pins.is_empty() {
                    first_error = Some(err);
                } else {
                    // Later page failed after useful pins were collected:
                    // return the partial list instead of masking it as an error.
                    throttle_pin_error_log(inner, &chat_id, &err);
                }
                break;
            }
        }
    }

    if let Some(err) = first_error {
        throttle_pin_error_log(inner, &chat_id, &err);
        return Err(format!("pinned message lookup failed: {err}"));
    }

    // `searchChatMessages(searchMessagesFilterPinned)` can briefly return empty
    // right after `pinChatMessage` while TDLib refreshes its local search index;
    // fall back to `getChatPinnedMessage` for non-topic chats so the latest pin
    // is never missed.
    if pins.is_empty() && thread.is_none() {
        if let Ok(Some(latest)) = get_chat_pinned_message(runtime, chat_id, None) {
            pins.push(latest);
        }
    }
    Ok(pins)
}

/// A client-supplied page size never asks TDLib for an unbounded pinned list.
fn clamp_pinned_limit(limit: Option<u32>) -> u32 {
    match limit {
        None | Some(0) => MAX_PINNED_MESSAGES,
        Some(n) => n.min(MAX_PINNED_MESSAGES),
    }
}

/// TDLib reports "this chat has no pinned message" as a 404 error. Match by
/// the leading error code, not by substring — "…1404…" or a 404-like number
/// inside the message text must not pass.
fn is_no_pinned_message_error(err: &str) -> bool {
    err.split(':').next().map(str::trim) == Some("404")
}

/// Log pin-request failures at most once per
/// [`CHAT_PINNED_ERROR_LOG_INTERVAL`] per chat: the frontend retries the
/// request on every render, so each failure would otherwise flood the
/// journal with identical lines while the transport is down.
fn throttle_pin_error_log(inner: &Arc<Mutex<TelegramInner>>, chat_id: &str, err: &str) {
    let mut guard = inner.lock().unwrap();
    let now = Instant::now();
    let due = guard
        .pinned_error_log_at
        .get(chat_id)
        .map(|t| now.duration_since(*t) >= CHAT_PINNED_ERROR_LOG_INTERVAL)
        .unwrap_or(true);
    if !due {
        return;
    }
    if guard.pinned_error_log_at.len() > 256 {
        guard
            .pinned_error_log_at
            .retain(|_, t| now.duration_since(*t) < CHAT_PINNED_ERROR_LOG_INTERVAL * 2);
    }
    guard.pinned_error_log_at.insert(chat_id.to_string(), now);
    unidtk_api::log(format!(
        "telegram: get_chat_pinned_message error for {chat_id}: {err}"
    ));
}

/// Tell TDLib the user is viewing this chat (openChat). Switches away from any
/// previously open chat. Safe to call repeatedly for the same chat.
pub fn open_chat(runtime: &TelegramRuntime, chat_id: String) {
    let mut inner = runtime.inner.lock().unwrap();
    if !inner.authorized || inner.td.is_none() || chat_id.is_empty() {
        return;
    }
    inner.open_chat(&chat_id);
}

/// Tell TDLib the user left a chat. If `chat_id` is empty, closes whatever is open.
pub fn close_chat(runtime: &TelegramRuntime, chat_id: Option<String>) {
    let mut inner = runtime.inner.lock().unwrap();
    if !inner.authorized || inner.td.is_none() {
        return;
    }
    inner.close_chat(chat_id.as_deref());
}

/// Fetch a window of messages centered around `message_id`.
/// Does NOT overwrite or alter the canonical chat stream in `inner.messages`.
pub fn messages_around(
    runtime: &TelegramRuntime,
    chat_id: String,
    message_id: String,
    thread_id: Option<i64>,
    limit: Option<u32>,
) -> Result<Vec<TelegramMessage>, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }

    let mid = parse_chat_id(&message_id);
    if mid == 0 {
        return Err("Invalid message_id".into());
    }

    let thread = thread_id.filter(|id| *id != 0);
    let effective_limit = limit.unwrap_or(50).clamp(1, 100) as i64;
    let offset = -((effective_limit as i32) / 2);

    let request = match thread {
        Some(topic_id) => json!({
            "@type": "getForumTopicHistory",
            "chat_id": parse_chat_id(&chat_id),
            "forum_topic_id": topic_id,
            "from_message_id": mid,
            "offset": offset,
            "limit": effective_limit,
            "only_local": false
        }),
        None => json!({
            "@type": "getChatHistory",
            "chat_id": parse_chat_id(&chat_id),
            "from_message_id": mid,
            "offset": offset,
            "limit": effective_limit,
            "only_local": false
        }),
    };

    // Jumping to a years-old pinned message must load it from the Telegram
    // servers (only_local: false above); a cold server fetch can take far
    // longer than the usual 5s local-history round trip.
    let response = td_request(inner, request, Duration::from_secs(20))?;
    let mut g = inner.lock().unwrap();
    let rows = g.parse_messages(&response).ok_or("Unexpected Telegram history response")?;
    Ok(match thread {
        Some(topic_id) => forum_history_rows(rows, topic_id),
        None => rows,
    })
}

pub fn older_messages(
    runtime: &TelegramRuntime,
    chat_id: String,
    before_message_id: String,
) -> Result<Vec<TelegramMessage>, String> {
    older_messages_for_thread(runtime, chat_id, before_message_id, None)
}

/// Load older messages for a forum topic thread (see `messages_for_thread`).
fn strictly_older_messages(mut messages: Vec<TelegramMessage>, before: i64) -> Vec<TelegramMessage> {
    // TDLib may include the cursor. A cached message can still be new to the
    // current viewport, so only the request's cursor, not the shared cache, gates paging.
    messages.retain(|message| {
        let id = parse_chat_id(&message.id);
        id > 0 && id < before
    });
    messages.sort_by_key(|message| parse_chat_id(&message.id));
    messages.dedup_by_key(|message| parse_chat_id(&message.id));
    messages
}

pub fn older_messages_for_thread(
    runtime: &TelegramRuntime,
    chat_id: String,
    before_message_id: String,
    thread_id: Option<i64>,
) -> Result<Vec<TelegramMessage>, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let thread_id = thread_id.filter(|id| *id != 0);
    let cache_key = cache_key_for(chat_id.as_str(), thread_id);
    let before = parse_chat_id(&before_message_id);
    if before <= 0 { return Err("Invalid history cursor".into()); }
    if let Some(topic_id) = thread_id {
        let epoch = inner.lock().unwrap().account_epoch;
        let older = strictly_older_messages(fetch_forum_history(inner, &chat_id, topic_id, before, epoch)?, before);
        let mut g = inner.lock().unwrap();
        if g.account_epoch != epoch {
            return Err("Telegram account changed".into());
        }
        if !older.is_empty() {
            remember_forum_history(&mut g, &cache_key, older.clone());
        }
        return Ok(older);
    }
    let local_request = history_request(
        &chat_id,
        thread_id,
        before,
        100,
        true,
    );
    let mut older: Option<Vec<TelegramMessage>> = None;
    match td_request(inner, local_request.clone(), Duration::from_secs(2)) {
        Ok(value) => {
            let mut g = inner.lock().unwrap();
            if let Some(parsed) = g.parse_messages(&value) {
                older = Some(parsed);
            }
        }
        Err(error) => {
            unidtk_api::log(format!(
                "telegram: older history local failed for {chat_id}: {error}"
            ));
        }
    }
    let mut new_older = strictly_older_messages(older.unwrap_or_default(), before);
    // Local cache boundary or sparse batch: page remote up to 3 rounds to avoid
    // stalling on TDLib's 1-message warm-up batches in uncached groups.
    if new_older.len() < 20 {
        let deadline = Instant::now() + Duration::from_secs(7);
        let mut cursor = new_older
            .first()
            .map(|m| parse_chat_id(&m.id))
            .unwrap_or(before);
        for _ in 0..3 {
            if new_older.len() >= 20 {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem < Duration::from_millis(400) {
                break;
            }
            let remote_request = history_request(&chat_id, None, cursor, 100, false);
            match td_request(inner, remote_request, rem.min(Duration::from_secs(5))) {
                Ok(value) => {
                    let parsed = {
                        let mut g = inner.lock().unwrap();
                        g.parse_messages(&value)
                            .ok_or_else(|| "Unexpected Telegram history response".to_string())?
                    };
                    let batch = strictly_older_messages(parsed, cursor);
                    if batch.is_empty() {
                        break;
                    }
                    let next_cursor = batch
                        .first()
                        .map(|m| parse_chat_id(&m.id))
                        .unwrap_or(cursor);
                    new_older = strictly_older_messages(merge_messages(new_older, batch), before);
                    if next_cursor >= cursor {
                        break;
                    }
                    cursor = next_cursor;
                }
                Err(error) => {
                    if new_older.is_empty() {
                        return Err(error);
                    }
                    break;
                }
            }
        }
    }
    if !new_older.is_empty() {
        let mut g = inner.lock().unwrap();
        let current = g.messages.remove(&cache_key).unwrap_or_default();
        let mut merged = merge_messages(current, new_older.clone());
        trim_messages_to_cap(&mut merged, MAX_CACHED_MESSAGES_PER_CHAT);
        g.messages.insert(cache_key, merged);
    }
    Ok(new_older)
}

fn input_message_reply(id: Option<&str>, quote: Option<&str>, position: Option<usize>) -> Option<Value> {
    let id = id.and_then(|id| id.parse::<i64>().ok()).filter(|id| *id > 0)?;
    let mut reply = json!({"@type":"inputMessageReplyToMessage","message_id":id});
    if let Some(quote) = quote.filter(|quote| {
        !quote.trim().is_empty() && quote.encode_utf16().count() <= 1024
            && !quote.chars().any(|c| c.is_control() && c != '\n' && c != '\t')
    }) {
        if let Some(position) = position.filter(|p| *p <= 65535) {
            reply["quote"] = json!({
                "@type":"inputTextQuote", "text":{"@type":"formattedText","text":quote,"entities":[]},
                "position":position
            });
        }
    }
    Some(reply)
}

pub fn send_message(
    runtime: &TelegramRuntime,
    request: TelegramSendRequest,
) -> Result<TelegramMessage, String> {
    let text = request.text.trim();
    if request.chat_id.trim().is_empty() {
        return Err("chat_id is empty".into());
    }
    if text.is_empty() {
        return Err("message is empty".into());
    }
    // Frontend-built entities (see TelegramSendRequest). Offsets are UTF-16
    // code units — the same unit TDLib and JS string indices both use.
    let entities: Vec<Value> = request
        .entities
        .unwrap_or_default()
        .iter()
        .filter_map(|entity| {
            let offset = entity.get("offset").and_then(Value::as_u64)?;
            let length = entity.get("length").and_then(Value::as_u64)?;
            match entity.get("type").and_then(Value::as_str) {
                Some("mentionName") => {
                    let user_id = entity.get("userId").and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                    })?;
                    Some(json!({
                        "offset": offset,
                        "length": length,
                        "type": { "@type": "textEntityTypeMentionName", "user_id": user_id }
                    }))
                }
                Some("mention") => Some(json!({
                    "offset": offset,
                    "length": length,
                    "type": { "@type": "textEntityTypeMention" }
                })),
                _ => None,
            }
        })
        .collect();
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    // sendMessage returns the sent message (temp id + sending state). Prefer
    // that as the local echo so the UI gets a real id/timestamp; only fall
    // back to a handmade "now" row when the response is not a message.
    // updateNewMessage may also arrive while we wait — store_sent_message
    // and the update handler dedupe by id for outgoing messages.
    let (formatted_text, formatted_entities) = if entities.is_empty() {
        extras::parse_inline_markdown(text)
    } else {
        (text.to_string(), entities)
    };
    let message_thread_id = request.message_thread_id.unwrap_or(0);
    let mut send_payload = json!({
        "@type": "sendMessage",
        "chat_id": parse_chat_id(&request.chat_id),
        "topic_id": if message_thread_id > 0 {
            json!({ "@type": "messageTopicForum", "forum_topic_id": message_thread_id })
        } else {
            Value::Null
        },
        "input_message_content": {
            "@type": "inputMessageText",
            "text": {
                "@type": "formattedText",
                "text": formatted_text,
                "entities": formatted_entities
            }
        }
    });
    if let Some(reply) = input_message_reply(
        request.reply_to_message_id.as_deref(), request.reply_quote.as_deref(), request.reply_quote_position,
    ) {
        send_payload["reply_to"] = reply;
    }
    let response = td_request(inner, send_payload, Duration::from_secs(8))?;
    let mut g = inner.lock().unwrap();
    let echo = if response.get("@type").and_then(Value::as_str) == Some("message") {
        g.parse_message(&response)
    } else {
        msg("me", text, "now", None, None)
    };
    let thread_key = request.message_thread_id.filter(|id| *id != 0);
    Ok(g.store_sent_message(cache_key_for(&request.chat_id, thread_key), echo))
}

pub fn edit_message(
    runtime: &TelegramRuntime,
    request: TelegramEditMessageRequest,
) -> Result<TelegramMessage, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let text = request.text.trim();
    if text.is_empty() {
        return Err("message text cannot be empty".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    let message_id = parse_chat_id(&request.message_id);

    let (formatted_text, formatted_entities) = extras::parse_inline_markdown(text);
    let response = td_request(
        inner,
        json!({
            "@type": "editMessageText",
            "chat_id": chat_id,
            "message_id": message_id,
            "input_message_content": {
                "@type": "inputMessageText",
                "text": {
                    "@type": "formattedText",
                    "text": formatted_text,
                    "entities": formatted_entities
                }
            }
        }),
        Duration::from_secs(8),
    )?;

    let mut g = inner.lock().unwrap();
    let echo = if response.get("@type").and_then(Value::as_str) == Some("message") {
        g.parse_message(&response)
    } else {
        let mut fallback = msg("me", &formatted_text, "now", None, None);
        fallback.is_edited = Some(true);
        fallback
    };

    let keys = message_cache_keys_for_chat(&g.messages, &request.chat_id);
    for (key, _) in keys {
        if let Some(msgs) = g.messages.get_mut(&key) {
            if let Some(m) = msgs.iter_mut().find(|m| m.id == request.message_id) {
                m.text = echo.text.clone();
                m.entities = echo.entities.clone();
                m.is_edited = Some(true);
            }
        }
    }

    Ok(echo)
}

pub fn set_chat_muted(runtime: &TelegramRuntime, request: TelegramMuteRequest) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let cid = parse_chat_id(&request.chat_id);
    td_request(
        inner,
        json!({
            "@type": "setChatNotificationSettings",
            "chat_id": cid,
            "notification_settings": {
                "@type": "chatNotificationSettings",
                "use_default_mute_for": false,
                "mute_for": if request.muted { i32::MAX } else { 0 },
                "use_default_sound": true,
                "use_default_show_preview": true,
                "use_default_mute_stories": true,
                "use_default_story_sound": true,
                "use_default_show_story_sender": true,
                "use_default_disable_pinned_message_notifications": true,
                "use_default_disable_mention_notifications": true
            }
        }),
        Duration::from_secs(6),
    )?;
    let mut g = inner.lock().unwrap();
    let target = if let Some(chat) = g.chats.get_mut(&request.chat_id) {
        Some(chat)
    } else {
        g.archived_chats.get_mut(&request.chat_id)
    };
    if let Some(chat) = target {
        chat.muted = request.muted;
    }
    g.emit("telegram-chat-update", json!({ "chatId": request.chat_id }));
    Ok(())
}

pub fn set_chat_pinned(runtime: &TelegramRuntime, request: TelegramPinChatRequest) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let cid = parse_chat_id(&request.chat_id);
    td_request(
        inner,
        json!({
            "@type": "toggleChatIsPinned",
            "chat_list": { "@type": "chatListMain" },
            "chat_id": cid,
            "is_pinned": request.pinned
        }),
        Duration::from_secs(6),
    )?;
    let mut g = inner.lock().unwrap();
    if let Some(chat) = g.chats.get_mut(&request.chat_id) {
        chat.favorite = request.pinned;
    }
    g.emit("telegram-chat-update", json!({ "chatId": request.chat_id }));
    Ok(())
}

pub fn set_chat_marked_unread(runtime: &TelegramRuntime, request: TelegramMarkUnreadRequest) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let cid = parse_chat_id(&request.chat_id);
    td_request(
        inner,
        json!({
            "@type": "toggleChatIsMarkedAsUnread",
            "chat_id": cid,
            "is_marked_as_unread": request.unread
        }),
        Duration::from_secs(6),
    )?;
    let mut g = inner.lock().unwrap();
    let target = if let Some(chat) = g.chats.get_mut(&request.chat_id) {
        Some(chat)
    } else {
        g.archived_chats.get_mut(&request.chat_id)
    };
    if let Some(chat) = target {
        chat.is_marked_unread = request.unread;
    }
    g.emit("telegram-chat-update", json!({ "chatId": request.chat_id }));
    Ok(())
}

pub fn send_chat_action(runtime: &TelegramRuntime, request: TelegramChatActionRequest) {
    let inner = &runtime.inner;
    let mut g = inner.lock().unwrap();
    if !g.authorized || g.td.is_none() {
        return;
    }
    let td_action = match request.action.as_str() {
        "typing" => "chatActionTyping",
        "uploading_photo" => "chatActionUploadingPhoto",
        "uploading_document" => "chatActionUploadingDocument",
        _ => "chatActionCancel",
    };
    let tid = request.message_thread_id.unwrap_or(0);
    let _ = g.send(json!({
        "@type": "sendChatAction",
        "chat_id": parse_chat_id(&request.chat_id),
        "topic_id": if tid > 0 {
            json!({ "@type": "messageTopicForum", "forum_topic_id": tid })
        } else {
            Value::Null
        },
        "action": { "@type": td_action }
    }));
}

pub fn search_chat_messages(
    runtime: &TelegramRuntime,
    request: TelegramSearchMessagesRequest,
) -> Result<Vec<TelegramMessage>, String> {
    let query = request.query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let tid = request.message_thread_id.unwrap_or(0);
    let limit = request.limit.unwrap_or(30).clamp(1, 50);
    let response = td_request(
        inner,
        json!({
            "@type": "searchChatMessages",
            "chat_id": parse_chat_id(&request.chat_id),
            "topic_id": if tid > 0 {
                json!({ "@type": "messageTopicForum", "forum_topic_id": tid })
            } else {
                Value::Null
            },
            "query": query,
            "from_message_id": 0,
            "offset": 0,
            "limit": limit
        }),
        Duration::from_secs(8),
    )?;
    let mut g = inner.lock().unwrap();
    let rows = g.parse_messages(&response).ok_or("Unexpected Telegram search response")?;
    Ok(if tid > 0 { forum_history_rows(rows, tid) } else { rows })
}

pub fn search_chats(
    runtime: &TelegramRuntime,
    query: String,
    limit: Option<u32>,
) -> Result<Vec<TelegramChat>, String> {
    let query = query.trim();
    if query.chars().count() < 2 {
        return Ok(Vec::new());
    }
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let limit = limit.unwrap_or(20).clamp(1, 40);
    let mut ids: Vec<i64> = Vec::new();
    for payload in [
        json!({ "@type": "searchChatsOnServer", "query": query, "limit": limit }),
        json!({ "@type": "searchPublicChats", "query": query }),
    ] {
        if let Ok(resp) = td_request(inner, payload, Duration::from_secs(5)) {
            if let Some(arr) = resp.get("chat_ids").and_then(Value::as_array) {
                for id in arr.iter().filter_map(Value::as_i64) {
                    if !ids.contains(&id) && ids.len() < limit as usize {
                        ids.push(id);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut missing = Vec::new();
    {
        let g = inner.lock().unwrap();
        for id in ids {
            let key = id.to_string();
            if let Some(chat) = g.chats.get(&key).or_else(|| g.archived_chats.get(&key)) {
                out.push(chat.clone());
            } else if missing.len() < 10 {
                missing.push(id);
            }
        }
    }
    for id in missing {
        if let Ok(raw) = td_request(inner, json!({ "@type": "getChat", "chat_id": id }), Duration::from_secs(4)) {
            if raw.get("@type").and_then(Value::as_str) == Some("chat") {
                out.push(parse_chat(&raw));
            }
        }
    }
    Ok(out)
}

pub fn storage_stats(runtime: &TelegramRuntime) -> Result<Value, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let resp = td_request(inner, json!({ "@type": "getStorageStatisticsFast" }), Duration::from_secs(6))?;
    Ok(json!({
        "filesSize": resp.get("files_size").and_then(Value::as_i64).unwrap_or(0),
        "fileCount": resp.get("file_count").and_then(Value::as_i64).unwrap_or(0),
        "databaseSize": resp.get("database_size").and_then(Value::as_i64).unwrap_or(0),
    }))
}

pub fn optimize_storage(runtime: &TelegramRuntime) -> Result<Value, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let before = td_request(inner, json!({ "@type": "getStorageStatisticsFast" }), Duration::from_secs(6))
        .ok()
        .and_then(|v| v.get("files_size").and_then(Value::as_i64))
        .unwrap_or(0);
    let _ = td_request(
        inner,
        json!({
            "@type": "optimizeStorage",
            "size": 134_217_728_i64,
            "ttl": 604_800_i32,
            "count": 1000_i32,
            "immunity_delay": 86_400_i32,
            "return_deleted_file_statistics": false,
            "chat_limit": 50_i32
        }),
        Duration::from_secs(20),
    )?;
    let after = td_request(inner, json!({ "@type": "getStorageStatisticsFast" }), Duration::from_secs(6))
        .ok()
        .and_then(|v| v.get("files_size").and_then(Value::as_i64))
        .unwrap_or(before);
    Ok(json!({
        "beforeBytes": before,
        "afterBytes": after,
        "freedBytes": (before - after).max(0),
    }))
}

pub fn delete_messages(
    runtime: &TelegramRuntime,
    request: TelegramDeleteMessagesRequest,
) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    let message_ids: Vec<i64> = request.message_ids.iter().map(|id| parse_chat_id(id)).collect();

    td_request(
        inner,
        json!({
            "@type": "deleteMessages",
            "chat_id": chat_id,
            "message_ids": message_ids,
            "revoke": request.revoke
        }),
        Duration::from_secs(3),
    )?;

    let mut g = inner.lock().unwrap();
    let id_set: HashSet<String> = request.message_ids.into_iter().collect();
    let keys = message_cache_keys_for_chat(&g.messages, &request.chat_id);
    for (key, _) in keys {
        if let Some(msgs) = g.messages.get_mut(&key) {
            msgs.retain(|m| !id_set.contains(&m.id));
        }
    }

    Ok(())
}

pub fn set_reaction(
    runtime: &TelegramRuntime,
    request: TelegramReactionRequest,
) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    let message_id = parse_chat_id(&request.message_id);
    if chat_id == 0 || message_id == 0 {
        return Err("chat_id or message_id is invalid".into());
    }

    let is_remove = request.remove
        || (request.emoji.as_deref() == Some("") && request.custom_emoji_id.is_none());

    let is_custom = request.reaction_type.as_deref() == Some("custom_emoji")
        || request.custom_emoji_id.as_deref().is_some_and(|s| !s.is_empty());

    let reaction_obj = if is_custom {
        let cid = request.custom_emoji_id.unwrap_or_default();
        if cid.is_empty() {
            return Err("custom_emoji_id is empty".into());
        }
        json!({
            "@type": "reactionTypeCustomEmoji",
            "custom_emoji_id": cid
        })
    } else {
        let emoji = request.emoji.unwrap_or_else(|| "👍".into());
        json!({
            "@type": "reactionTypeEmoji",
            "emoji": emoji
        })
    };

    if is_remove {
        match td_request(
            inner,
            json!({
                "@type": "removeMessageReaction",
                "chat_id": chat_id,
                "message_id": message_id,
                "reaction_type": reaction_obj
            }),
            Duration::from_secs(3),
        ) {
            Ok(_) => Ok(()),
            Err(e) => {
                if e.contains("REACTION_NOT_FOUND") || e.contains("MESSAGE_NOT_MODIFIED") {
                    Ok(())
                } else {
                    Err(e)
                }
            }
        }
    } else {
        td_request(
            inner,
            json!({
                "@type": "addMessageReaction",
                "chat_id": chat_id,
                "message_id": message_id,
                "reaction_type": reaction_obj,
                "is_big": false,
                "update_recent_reactions": true
            }),
            Duration::from_secs(3),
        )?;
        Ok(())
    }
}

pub fn get_custom_emoji_path(
    runtime: &TelegramRuntime,
    custom_emoji_id: &str,
) -> Result<Option<String>, String> {
    let mut g = runtime.inner.lock().unwrap();
    if let Some(path) = g.custom_emojis.get(custom_emoji_id).cloned() {
        return Ok(Some(path));
    }
    g.request_custom_emojis(&[custom_emoji_id.to_string()]);
    Ok(None)
}

pub fn pin_message(
    runtime: &TelegramRuntime,
    request: TelegramPinMessageRequest,
) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    let message_id = parse_chat_id(&request.message_id);

    td_request(
        inner,
        json!({
            "@type": "pinChatMessage",
            "chat_id": chat_id,
            "message_id": message_id,
            "disable_notification": false,
            "only_for_self": false
        }),
        Duration::from_secs(10),
    )?;

    Ok(())
}

pub fn unpin_message(
    runtime: &TelegramRuntime,
    request: TelegramPinMessageRequest,
) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    let message_id = parse_chat_id(&request.message_id);

    td_request(
        inner,
        json!({
            "@type": "unpinChatMessage",
            "chat_id": chat_id,
            "message_id": message_id
        }),
        Duration::from_secs(10),
    )?;

    Ok(())
}

pub fn forward_messages(
    runtime: &TelegramRuntime,
    request: TelegramForwardMessagesRequest,
) -> Result<Vec<TelegramMessage>, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let to_chat_id = parse_chat_id(&request.to_chat_id);
    let from_chat_id = parse_chat_id(&request.from_chat_id);
    let message_ids: Vec<i64> = request.message_ids.iter().map(|id| parse_chat_id(id)).collect();

    let response = td_request(
        inner,
        json!({
            "@type": "forwardMessages",
            "chat_id": to_chat_id,
            "from_chat_id": from_chat_id,
            "message_ids": message_ids,
            "send_copy": false,
            "remove_caption": false
        }),
        Duration::from_secs(4),
    )?;

    let mut g = inner.lock().unwrap();
    if let Some(messages) = response.get("messages").and_then(Value::as_array) {
        let parsed: Vec<TelegramMessage> = messages.iter().map(|m| g.parse_message(m)).collect();
        return Ok(parsed);
    }

    Ok(Vec::new())
}

pub fn delete_chat_history(
    runtime: &TelegramRuntime,
    request: TelegramDeleteChatHistoryRequest,
) -> Result<(), String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);

    td_request(
        inner,
        json!({
            "@type": "deleteChatHistory",
            "chat_id": chat_id,
            "remove_from_chat_list": request.remove_from_chat_list,
            "revoke": request.revoke
        }),
        Duration::from_secs(3),
    )?;

    let mut g = inner.lock().unwrap();
    for (key, _) in message_cache_keys_for_chat(&g.messages, &request.chat_id) {
        g.messages.remove(&key);
    }
    if request.remove_from_chat_list {
        g.chats.remove(&request.chat_id);
        g.archived_chats.remove(&request.chat_id);
    }

    Ok(())
}

pub fn send_callback_query(
    runtime: &TelegramRuntime,
    request: TelegramCallbackQueryRequest,
) -> Result<Value, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    let message_id = parse_chat_id(&request.message_id);

    td_request(
        inner,
        json!({
            "@type": "getCallbackQueryAnswer",
            "chat_id": chat_id,
            "message_id": message_id,
            "payload": {
                "@type": "callbackQueryPayloadData",
                "data": request.data
            }
        }),
        Duration::from_secs(10),
    )
}

fn forum_topics_request(chat_id: i64, query: &str, cursor: Option<ForumTopicsCursor>) -> Value {
    let offsets = cursor.unwrap_or(ForumTopicsCursor { date: 0, message_id: 0, topic_id: 0 });
    json!({
        "@type": "getForumTopics",
        "chat_id": chat_id,
        "query": query,
        "offset_date": offsets.date,
        "offset_message_id": offsets.message_id,
        "offset_forum_topic_id": offsets.topic_id,
        "limit": 50
    })
}

fn forum_topics_page(mut response: Value, previous: Option<ForumTopicsCursor>) -> Result<Value, String> {
    if response["@type"] != "forumTopics" || !response["topics"].is_array() {
        return Err("Unexpected Telegram topics response".into());
    }
    let next = ForumTopicsCursor {
        date: json_i64(response.get("next_offset_date")).unwrap_or(0),
        message_id: json_i64(response.get("next_offset_message_id")).unwrap_or(0),
        topic_id: json_i64(response.get("next_offset_forum_topic_id")).unwrap_or(0),
    };
    response["nextCursor"] = json!(
        (next.topic_id > 0 && Some(next) != previous &&
         response["topics"].as_array().is_some_and(|topics| !topics.is_empty())).then_some(next)
    );
    Ok(response)
}

fn community_full_update(update: &Value) -> Option<(i64, Vec<i64>)> {
    let id = json_i64(update.get("community_id")).filter(|id| *id != 0)?;
    let full = &update["community_full_info"];
    let rows = full["chats"].as_array().or_else(|| full["chat_ids"].as_array())?;
    let mut duplicates = HashSet::new();
    let members = rows.iter().filter(|row| row["is_hidden"] != true && row["can_view_history"] != false)
        .filter_map(|row| json_i64(row.get("chat_id")).or_else(|| json_i64(Some(row))))
        .filter(|&id| id != 0 && duplicates.insert(id)).take(250).collect();
    Some((id, members))
}

fn linked_topic_row(chat: &TelegramChat) -> Value {
    json!({
        "info": {
            "forum_topic_id": 0,
            "name": chat.title,
            "subchat_id": chat.id,
            "is_forum": chat.is_forum == Some(true),
        },
        "peer": chat,
        "unread_count": chat.unread,
        "last_message": {"content": {"text": {"text": chat.preview}}}
    })
}

fn chat_supergroup_id(raw: &Value) -> Option<i64> {
    (raw.pointer("/type/@type").and_then(Value::as_str) == Some("chatTypeSupergroup"))
        .then(|| json_i64(raw.pointer("/type/supergroup_id"))).flatten().filter(|id| *id > 0)
}

fn chat_basic_group_id(raw: &Value) -> Option<i64> {
    (raw.pointer("/type/@type").and_then(Value::as_str) == Some("chatTypeBasicGroup"))
        .then(|| json_i64(raw.pointer("/type/basic_group_id"))).flatten().filter(|id| *id > 0)
}

fn group_full_links(full: &Value) -> (Option<i64>, Option<i64>) {
    (
        json_i64(full.get("community_id")).filter(|id| *id != 0),
        json_i64(full.get("linked_chat_id")).filter(|id| *id != 0),
    )
}

fn apply_group_metadata(chat: &mut TelegramChat, forum: Option<bool>, links: Option<(Option<i64>, Option<i64>)>) -> bool {
    let previous = (chat.is_forum, chat.has_subchats, chat.linked_community_id.clone());
    if let Some(is_forum) = forum {
        chat.is_forum = Some(is_forum);
    }
    if let Some((community, linked_peer)) = links {
        chat.linked_community_id = community.map(|id| id.to_string());
        chat.has_subchats = Some(community.is_some() || linked_peer.is_some());
    }
    (chat.is_forum, chat.has_subchats, chat.linked_community_id.clone()) != previous
}

fn linked_topics(
    inner: &Arc<Mutex<TelegramInner>>, request: &TelegramForumTopicsRequest, chat_id: i64,
) -> Result<Value, String> {
    // Opening the channel timeline does not depend on these secondary calls.
    // They run only when the linked-chat picker is explicitly requested.
    let budget = Duration::from_secs(2);
    let epoch = inner.lock().unwrap().account_epoch;
    let call = |request, timeout| td_request_scoped(inner, request, timeout, Some(epoch));
    let raw = call(json!({"@type": "getChat", "chat_id": chat_id}), budget)?;
    let Some(group_id) = chat_supergroup_id(&raw) else {
        return Ok(json!({"@type":"forumTopics", "topics":[], "total_count":0, "nextCursor":null}));
    };
    let full = call(json!({"@type":"getSupergroupFullInfo", "supergroup_id":group_id}), budget)?;
    if full["@type"] != "supergroupFullInfo" {
        return Err("Unexpected Telegram group metadata".into());
    }
    let links = group_full_links(&full);
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut ids = Vec::new();
    if let Some(id) = links.0 {
        let cached = || {
            let g = inner.lock().unwrap();
            (g.account_epoch == epoch).then(|| g.community_members.get(&id).cloned()).flatten()
        };
        if cached().is_none() {
            call(json!({"@type":"loadCommunityFullInfo", "community_id":id}), budget)?;
        }
        // TDLib emits an update, not the list as the command reply. A worker
        // response must not be interpreted as an empty community before that update.
        let mut members = cached();
        while members.is_none() && Instant::now() < deadline {
            if inner.lock().unwrap().account_epoch != epoch {
                return Err("Telegram account changed".into());
            }
            std::thread::sleep(Duration::from_millis(20));
            members = cached();
        }
        let Some(members) = members else {
            return Err("Telegram hasn't loaded the linked community; try again".into());
        };
        ids.extend(members);
    }
    ids.extend(links.1);
    let mut dedup = HashSet::new();
    let mut rows = Vec::new();
    let query = request.query.as_deref().unwrap_or("").trim().to_lowercase();
    for id in ids.into_iter().filter(|id| *id != 0 && *id != chat_id && dedup.insert(*id)) {
        let id_text = id.to_string();
        let cached = {
            let g = inner.lock().unwrap();
            g.chats.get(&id_text).or_else(|| g.archived_chats.get(&id_text)).cloned()
        };
        let row = if let Some(cached) = cached {
            Some(cached)
        } else if let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match call(json!({"@type":"getChat", "chat_id":id}), left.min(Duration::from_millis(450))) {
                Ok(doc) if doc["@type"] == "chat" => Some(parse_chat(&doc)),
                _ => None,
            }
        } else {
            None
        };
        if let Some(mut row) = row.filter(|c| query.is_empty() || c.title.to_lowercase().contains(&query)) {
            let g = inner.lock().unwrap();
            let metadata = g.supergroup_chats.iter().find(|(_, id)| *id == &id_text)
                .and_then(|(group, _)| g.group_forums.get(group).copied());
            apply_group_metadata(&mut row, metadata, None);
            rows.push(linked_topic_row(&row));
        }
    }
    if inner.lock().unwrap().account_epoch != epoch {
        return Err("Telegram account changed".into());
    }
    Ok(json!({"@type":"forumTopics", "total_count":rows.len(), "topics":rows, "nextCursor":null}))
}

pub fn get_forum_topics(
    runtime: &TelegramRuntime,
    request: TelegramForumTopicsRequest,
) -> Result<Value, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    let chat_id = parse_chat_id(&request.chat_id);
    if chat_id == 0 {
        return Err("Invalid topics chat ID".into());
    }
    if request.linked_only {
        return linked_topics(inner, &request, chat_id);
    }
    // A real forum can be empty, filtered, or offline. Do not mix in chats
    // or mask its error just because this result contains no topic rows.
    let query = request.query.as_deref().unwrap_or("").trim();
    let epoch = inner.lock().unwrap().account_epoch;
    let response = td_request_scoped(
        inner, forum_topics_request(chat_id, query, request.cursor), Duration::from_secs(7), Some(epoch),
    )?;
    forum_topics_page(response, request.cursor)
}

/// Group/supergroup members for the composer `@` autocomplete. Each entry
/// carries the display name and the public username (when set) so the
/// frontend can insert either a plain `@username` text mention or a
/// `mentionName` entity for users without one.
pub fn chat_members(
    runtime: &TelegramRuntime,
    chat_id: String,
    query: String,
) -> Result<Vec<TelegramMember>, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    if chat_id.trim().is_empty() {
        return Err("chat_id is empty".into());
    }
    let response = td_request(
        inner,
        json!({
            "@type": "searchChatMembers",
            "chat_id": parse_chat_id(&chat_id),
            "query": query.trim(),
            "limit": 8
        }),
        Duration::from_secs(3),
    )?;
    let user_ids: Vec<i64> = response
        .get("members")
        .and_then(Value::as_array)
        .map(|members| {
            members
                .iter()
                .filter(|member| {
                    member
                        .get("member_id")
                        .and_then(|id| id.get("@type"))
                        .and_then(Value::as_str)
                        == Some("messageSenderUser")
                })
                .filter_map(|member| {
                    member
                        .get("member_id")
                        .and_then(|id| id.get("user_id"))
                        .and_then(Value::as_i64)
                })
                .filter(|id| *id != 0)
                .collect()
        })
        .unwrap_or_default();
    let mut members = Vec::new();
    for user_id in user_ids.into_iter().take(8) {
        let user = td_request(
            inner,
            json!({ "@type": "getUser", "user_id": user_id }),
            Duration::from_secs(2),
        )
        .ok();
        let mut name = String::new();
        let mut username = String::new();
        if let Some(user) = user.as_ref() {
            let first = user
                .get("first_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let last = user
                .get("last_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            name = format!("{first} {last}").trim().to_string();
            // TDLib ≥1.8 nests usernames; older builds expose a flat field.
            username = user
                .get("usernames")
                .and_then(|u| u.get("active_usernames"))
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(Value::as_str)
                .or_else(|| user.get("username").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
        }
        if name.is_empty() {
            name = inner
                .lock()
                .unwrap()
                .users
                .get(&user_id)
                .cloned()
                .unwrap_or_default();
        }
        if name.is_empty() {
            name = format!("User {user_id}");
        }
        members.push(TelegramMember {
            user_id: user_id.to_string(),
            name,
            username,
        });
    }
    Ok(members)
}

fn attachment_kind_for_ext(ext: &str) -> &'static str {
    // TDLib 1.8.67 rejects `.webp` on `inputMessagePhoto` ("Photo has unsupported
    // extension. Use one of .jpg, .jpeg, .gif, .png, .tif or .bmp"), so WebP goes as a document.
    match ext {
        "jpg" | "jpeg" | "png" | "bmp" | "tif" | "tiff" => "photo",
        "gif" => "animation",
        _ => "document",
    }
}

/// Builds the TDLib 1.8.67 `InputMessageContent` payload for a local attachment.
/// TDLib 1.8.67 wraps `InputFile` inside concrete `inputPhoto` / `inputAnimation` / `inputDocument`
/// objects; passing `inputFileLocal` directly triggers `400: InputFile is not specified`.
fn build_attachment_content(path: &str, caption: &str) -> (Value, &'static str) {
    let (plain, entities) = extras::parse_inline_markdown(caption);
    let caption_obj = json!({
        "@type": "formattedText",
        "text": plain,
        "entities": entities,
    });
    let file_local = json!({
        "@type": "inputFileLocal",
        "path": path,
    });
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = attachment_kind_for_ext(&ext);
    let content = match kind {
        "photo" => json!({
            "@type": "inputMessagePhoto",
            "photo": {
                "@type": "inputPhoto",
                "photo": file_local,
            },
            "caption": caption_obj,
        }),
        "animation" => json!({
            "@type": "inputMessageAnimation",
            "animation": {
                "@type": "inputAnimation",
                "animation": file_local,
            },
            "caption": caption_obj,
        }),
        _ => json!({
            "@type": "inputMessageDocument",
            "document": {
                "@type": "inputDocument",
                "document": file_local,
            },
            "caption": caption_obj,
        }),
    };
    (content, kind)
}

pub fn send_attachment(
    runtime: &TelegramRuntime,
    request: TelegramSendAttachmentRequest,
) -> Result<TelegramMessage, String> {
    let path = request.path.trim();
    if request.chat_id.trim().is_empty() {
        return Err("chat_id is empty".into());
    }
    if path.is_empty() {
        return Err("attachment path is empty".into());
    }
    if !std::path::Path::new(path).exists() {
        return Err("attachment file does not exist".into());
    }
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }

    let caption = request.caption.unwrap_or_default();
    let (input_message_content, kind) = build_attachment_content(path, &caption);
    let message_thread_id = request.message_thread_id.unwrap_or(0);
    let mut send_payload = json!({
        "@type": "sendMessage",
        "chat_id": parse_chat_id(&request.chat_id),
        "topic_id": if message_thread_id > 0 {
            json!({ "@type": "messageTopicForum", "forum_topic_id": message_thread_id })
        } else {
            Value::Null
        },
        "input_message_content": input_message_content
    });
    if let Some(reply) = input_message_reply(
        request.reply_to_message_id.as_deref(), request.reply_quote.as_deref(), request.reply_quote_position,
    ) {
        send_payload["reply_to"] = reply;
    }
    let response = match td_request(inner, send_payload, Duration::from_secs(15)) {
        Ok(value) => value,
        Err(error) => {
            unidtk_api::log(format!(
                "telegram: send_attachment({kind}) failed for {}: {error}",
                request.chat_id
            ));
            return Err(error);
        }
    };
    // Same as send_message: prefer TDLib's message; fall back only if the
    // response is not a parseable message object.
    let mut g = inner.lock().unwrap();
    let echo = if response.get("@type").and_then(Value::as_str) == Some("message") {
        g.parse_message(&response)
    } else {
        let file_name = std::path::Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        msg("me", &caption, "now", Some(file_name), Some(kind))
    };
    let thread_key = request.message_thread_id.filter(|id| *id != 0);
    Ok(g.store_sent_message(cache_key_for(&request.chat_id, thread_key), echo))
}

pub fn set_phone(
    runtime: &TelegramRuntime,
    phone: TelegramPhone,
) -> Result<TelegramStatus, String> {
    let inner = &runtime.inner;
    ensure_started(inner)?;
    {
        let mut g = inner.lock().unwrap();
        if g.auth_state != "WaitPhoneNumber" {
            // Recoverable sequencing mistake: keep the real TDLib state so the
            // UI does not treat this as a fatal "error" / API-setup screen.
            g.auth_hint = format!(
                "Telegram is waiting for {}, not a phone number",
                g.auth_state
            );
            return Ok(g.status());
        }
        let phone_number = phone.phone_number.trim();
        if phone_number.is_empty() {
            g.auth_hint = "Phone number is empty.".into();
            return Ok(g.status());
        }
    }
    let previous = inner.lock().unwrap().auth_state.clone();
    let phone_number = phone.phone_number.trim().to_string();
    match td_request(
        inner,
        json!({
            "@type": "setAuthenticationPhoneNumber",
            "phone_number": phone_number,
            "settings": null
        }),
        Duration::from_secs(5),
    ) {
        Ok(_) => {
            // Prefer the post-request auth update (WaitCode) before returning.
            await_auth_progress(inner, &previous, Duration::from_secs(3));
            Ok(inner.lock().unwrap().status())
        }
        Err(error) => {
            // Wrong/invalid phone and similar TDLib errors must stay on
            // WaitPhoneNumber with a hint — bubbling Err makes the client
            // rewrite authState to "error" and drop the phone form.
            let mut g = inner.lock().unwrap();
            g.auth_hint = error;
            Ok(g.status())
        }
    }
}

pub fn check_code(
    runtime: &TelegramRuntime,
    code: TelegramAuthCode,
) -> Result<TelegramStatus, String> {
    let inner = &runtime.inner;
    ensure_started(inner)?;
    {
        let mut g = inner.lock().unwrap();
        if g.auth_state != "WaitCode" {
            g.auth_hint = format!(
                "Telegram is waiting for {}, not a login code",
                g.auth_state
            );
            return Ok(g.status());
        }
        let code = code.code.trim();
        if code.is_empty() {
            g.auth_hint = "Login code is empty.".into();
            return Ok(g.status());
        }
    }
    let previous = inner.lock().unwrap().auth_state.clone();
    let code = code.code.trim().to_string();
    match td_request(
        inner,
        json!({"@type": "checkAuthenticationCode", "code": code}),
        Duration::from_secs(5),
    ) {
        Ok(_) => {
            // May advance to WaitPassword (2FA) or Ready; wait so status()
            // reflects the next step instead of still saying WaitCode.
            await_auth_progress(inner, &previous, Duration::from_secs(3));
            Ok(inner.lock().unwrap().status())
        }
        Err(error) => {
            // PHONE_CODE_INVALID / PHONE_CODE_EXPIRED / etc. leave state on
            // WaitCode so the user can retry; do not return Err.
            let mut g = inner.lock().unwrap();
            g.auth_hint = error;
            Ok(g.status())
        }
    }
}

pub fn check_password(
    runtime: &TelegramRuntime,
    password: TelegramPassword,
) -> Result<TelegramStatus, String> {
    let inner = &runtime.inner;
    ensure_started(inner)?;
    {
        let mut g = inner.lock().unwrap();
        if g.auth_state != "WaitPassword" {
            g.auth_hint = format!(
                "Telegram is waiting for {}, not a 2FA password",
                g.auth_state
            );
            return Ok(g.status());
        }
        // TDLib rejects empty passwords; surface that without leaving WaitPassword.
        if password.password.is_empty() {
            g.auth_hint = "Password is empty.".into();
            return Ok(g.status());
        }
    }
    let previous = inner.lock().unwrap().auth_state.clone();
    match td_request(
        inner,
        json!({"@type": "checkAuthenticationPassword", "password": password.password}),
        Duration::from_secs(5),
    ) {
        Ok(_) => {
            await_auth_progress(inner, &previous, Duration::from_secs(3));
            Ok(inner.lock().unwrap().status())
        }
        Err(error) => {
            // PASSWORD_HASH_INVALID and flood waits stay on WaitPassword.
            let mut g = inner.lock().unwrap();
            g.auth_hint = error;
            Ok(g.status())
        }
    }
}

pub fn set_email(
    runtime: &TelegramRuntime,
    email: TelegramEmail,
) -> Result<TelegramStatus, String> {
    let inner = &runtime.inner;
    ensure_started(inner)?;
    {
        let mut g = inner.lock().unwrap();
        if g.auth_state != "WaitEmailAddress" {
            g.auth_hint = format!(
                "Telegram is waiting for {}, not an email address",
                g.auth_state
            );
            return Ok(g.status());
        }
        let email_address = email.email_address.trim();
        if email_address.is_empty() {
            g.auth_hint = "Email address is empty.".into();
            return Ok(g.status());
        }
    }
    let previous = inner.lock().unwrap().auth_state.clone();
    let email_address = email.email_address.trim().to_string();
    match td_request(
        inner,
        json!({
            "@type": "setAuthenticationEmailAddress",
            "email_address": email_address
        }),
        Duration::from_secs(5),
    ) {
        Ok(_) => {
            await_auth_progress(inner, &previous, Duration::from_secs(3));
            Ok(inner.lock().unwrap().status())
        }
        Err(error) => {
            let mut g = inner.lock().unwrap();
            g.auth_hint = error;
            Ok(g.status())
        }
    }
}

pub fn check_email_code(
    runtime: &TelegramRuntime,
    code: TelegramEmailCode,
) -> Result<TelegramStatus, String> {
    let inner = &runtime.inner;
    ensure_started(inner)?;
    {
        let mut g = inner.lock().unwrap();
        if g.auth_state != "WaitEmailCode" {
            g.auth_hint = format!(
                "Telegram is waiting for {}, not an email code",
                g.auth_state
            );
            return Ok(g.status());
        }
        let code = code.code.trim();
        if code.is_empty() {
            g.auth_hint = "Email code is empty.".into();
            return Ok(g.status());
        }
    }
    let previous = inner.lock().unwrap().auth_state.clone();
    let code = code.code.trim().to_string();
    match td_request(
        inner,
        json!({
            "@type": "checkAuthenticationEmailCode",
            "code": {
                "@type": "emailAddressAuthenticationCode",
                "code": code
            }
        }),
        Duration::from_secs(5),
    ) {
        Ok(_) => {
            await_auth_progress(inner, &previous, Duration::from_secs(3));
            Ok(inner.lock().unwrap().status())
        }
        Err(error) => {
            let mut g = inner.lock().unwrap();
            g.auth_hint = error;
            Ok(g.status())
        }
    }
}

pub fn register_user(
    runtime: &TelegramRuntime,
    registration: TelegramRegistration,
) -> Result<TelegramStatus, String> {
    let inner = &runtime.inner;
    ensure_started(inner)?;
    {
        let mut g = inner.lock().unwrap();
        if g.auth_state != "WaitRegistration" {
            g.auth_hint = format!(
                "Telegram is waiting for {}, not registration",
                g.auth_state
            );
            return Ok(g.status());
        }
        let first_name = registration.first_name.trim();
        if first_name.is_empty() {
            g.auth_hint = "First name is empty.".into();
            return Ok(g.status());
        }
    }
    let previous = inner.lock().unwrap().auth_state.clone();
    let first_name = registration.first_name.trim().to_string();
    let last_name = registration
        .last_name
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    match td_request(
        inner,
        json!({
            "@type": "registerUser",
            "first_name": first_name,
            "last_name": last_name,
            "disable_notification": false
        }),
        Duration::from_secs(5),
    ) {
        Ok(_) => {
            await_auth_progress(inner, &previous, Duration::from_secs(3));
            Ok(inner.lock().unwrap().status())
        }
        Err(error) => {
            let mut g = inner.lock().unwrap();
            g.auth_hint = error;
            Ok(g.status())
        }
    }
}

pub fn logout(runtime: &TelegramRuntime) -> Result<TelegramStatus, String> {
    runtime.inner.lock().unwrap().logout()
}

/// Kick off a non-blocking TDLib download. Does **not** hold the global
/// mutex across a 30s wait: returns immediately with the local path if
/// already known, or `Ok("")` once an async `downloadFile` has been sent.
/// Completion is delivered via `updateFile` → `handle_file_update` (chat
/// photo → `telegram-chat-update`; message attachment →
/// `telegram-attachment-ready`).
pub fn download_file(runtime: &TelegramRuntime, file_id: i32) -> Result<String, String> {
    let inner = &runtime.inner;
    if !ensure_started(inner)?.authorized {
        return Err("Telegram is not authorized".into());
    }
    // Short getFile probe: if TDLib already has the file on disk, return it.
    if let Ok(response) = td_request(
        inner,
        json!({"@type": "getFile", "file_id": file_id}),
        Duration::from_secs(1),
    ) {
        let local = response.get("local");
        let completed = local
            .and_then(|l| l.get("is_downloading_completed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if completed {
            if let Some(path) = local
                .and_then(|l| l.get("path"))
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
            {
                unidtk_api::log(format!(
                    "telegram avatar: file={file_id} frontend request hit local cache"
                ));
                return Ok(path.to_string());
            }
        }
    }
    let mut g = inner.lock().unwrap();
    // Deduplicate with chat-parse fire-and-forget and concurrent UI calls.
    // Stale (>30s) entries do not block a fresh request.
    if g.download_in_flight(file_id) {
        unidtk_api::log(format!(
            "telegram avatar: file={file_id} frontend request deduplicated (already in flight)"
        ));
        return Ok(String::new());
    }
    // Record which message owns this file_id (if any) so completion can emit
    // telegram-attachment-ready with chatId/messageId.
    if let Some((chat_id, message_id, thread_id)) = g.messages.iter().find_map(|(key, msgs)| {
        msgs.iter()
            .find(|m| m.attachment_file_id == Some(file_id))
            .map(|m| {
                let (chat_id, thread_id) = split_message_cache_key(key);
                (chat_id.to_string(), m.id.clone(), thread_id)
            })
    }) {
        g.attachment_file_owners
            .insert(file_id, (chat_id, message_id, thread_id));
    }
    // Fire-and-forget async download; completion via updateFile.
    unidtk_api::log(format!("telegram avatar: file={file_id} frontend request queued"));
    if let Err(error) = g.send(json!({
        "@type": "downloadFile",
        "file_id": file_id,
        "priority": 1,
        "offset": 0,
        "limit": 0,
        "synchronous": false
    })) {
        unidtk_api::log(format!("telegram avatar: file={file_id} frontend queue failed: {error}"));
        g.attachment_file_owners.remove(&file_id);
        return Err(error);
    }
    g.downloading_files.insert(file_id, Instant::now());
    Ok(String::new())
}

pub fn get_config() -> TelegramConfig {
    let mut config = with_config_defaults(load_config());
    config.api_hash_configured = !config.api_hash.trim().is_empty();
    config.api_hash.clear();
    config.proxy_password = None;
    config
}

pub fn debug_info(runtime: &TelegramRuntime) -> TelegramDebugInfo {
    let inner = runtime.inner.lock().unwrap();
    let config = with_config_defaults(load_config());
    let config_path = telegram_config_path();
    let tdjson_path = config.tdjson_path.trim().to_string();
    let proxy_kind = normalize_proxy_type(config.proxy_type.as_deref());
    let proxy_configured = matches!(proxy_kind.as_str(), "socks5" | "http")
        && config
            .proxy_host
            .as_deref()
            .map(|host| !host.trim().is_empty())
            .unwrap_or(false)
        && config.proxy_port.unwrap_or(0) > 0;
    TelegramDebugInfo {
        mode: inner.mode.clone(),
        authorized: inner.authorized,
        auth_state: inner.auth_state.clone(),
        auth_hint: inner.auth_hint.clone(),
        config_exists: config_path.exists(),
        config_path: config_path.to_string_lossy().to_string(),
        tdjson_exists: !tdjson_path.is_empty() && std::path::Path::new(&tdjson_path).exists(),
        tdjson_path,
        api_id_configured: !config.api_id.trim().is_empty(),
        api_hash_configured: !config.api_hash.trim().is_empty(),
        proxy_configured,
        tdlib_data_dir: tdlib_account_dir(&inner.active_account_id)
            .to_string_lossy()
            .to_string(),
    }
}

pub fn restart(runtime: &TelegramRuntime) -> TelegramStatus {
    let _load_guard = TD_LOAD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    shutdown_client(&runtime.inner);
    let mut inner = runtime.inner.lock().unwrap();
    inner.account_epoch = inner.account_epoch.wrapping_add(1);
    inner.last_td_load_failure = None;
    inner.mode = "mock".into();
    inner.authorized = false;
    inner.auth_state = "saved_config".into();
    inner.auth_hint = "TDLib runtime restarted. Request status to start it again.".into();
    unidtk_api::log("telegram: runtime restarted");
    inner.status()
}

pub fn save_config(
    runtime: &TelegramRuntime,
    mut config: TelegramConfig,
) -> Result<TelegramStatus, String> {
    let _load_guard = TD_LOAD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let existing = load_config();
    if config.api_id.trim().is_empty() {
        config.api_id = existing.api_id;
    }
    if config.api_hash.trim().is_empty() {
        config.api_hash = existing.api_hash;
    }
    if config.proxy_password.as_deref().unwrap_or("").is_empty() {
        config.proxy_password = existing.proxy_password;
    }
    if config.accounts.is_empty() {
        config.accounts = existing.accounts;
    }
    if config.active_account_id.is_none() {
        config.active_account_id = existing.active_account_id;
    }
    config = with_config_defaults(config);
    // The database is the source of truth; `save_raw_config` falls back to the legacy file
    // only when no database is open. Writing the file first would leave a stale copy that
    // `load_config` prefers as soon as the database has a row.
    save_raw_config(&config)?;

    shutdown_client(&runtime.inner);
    let mut inner = runtime.inner.lock().unwrap();
    inner.account_epoch = inner.account_epoch.wrapping_add(1);
    // Allow ensure_started to retry TdJson::load immediately after a path/API change.
    inner.last_td_load_failure = None;
    inner.mode = "mock".into();
    inner.authorized = false;
    inner.auth_state = "saved_config".into();
    inner.auth_hint = "Telegram settings saved. Restarting TDLib on next request.".into();
    Ok(inner.status())
}

pub fn list_accounts(runtime: &TelegramRuntime) -> Vec<TelegramAccount> {
    let mut config = load_config();
    let active_id = runtime.inner.lock().unwrap().active_account_id.clone();
    for acc in &mut config.accounts {
        acc.is_active = acc.id == active_id;
    }
    config.accounts
}

pub fn switch_account(
    runtime: &TelegramRuntime,
    account_id: String,
) -> Result<TelegramStatus, String> {
    // Hold `TD_LOAD_LOCK` across the entire shutdown -> account swap -> restart
    // sequence so a concurrent `chats()` / `prestart_tdlib_async` RPC cannot spin
    // up a TDLib client for the outgoing account while `g.td` is temporarily None.
    let load_guard = TD_LOAD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut config = load_config();
    if !config.accounts.iter().any(|a| a.id == account_id) {
        return Err(format!("Account '{account_id}' not found"));
    }
    // Bump account_epoch BEFORE stopping the retiring client so any in-flight
    // receiver update or background cache flush is fenced out immediately.
    {
        let mut inner = runtime.inner.lock().unwrap();
        inner.account_epoch = inner.account_epoch.wrapping_add(1);
        inner.authorized = false;
        inner.chats_cache_dirty = false;
    }
    shutdown_client(&runtime.inner);
    config.active_account_id = Some(account_id.clone());
    for acc in &mut config.accounts {
        acc.is_active = acc.id == account_id;
    }
    save_raw_config(&config)?;

    {
        let mut inner = runtime.inner.lock().unwrap();
        inner.active_account_id = account_id;
        inner.account_epoch = inner.account_epoch.wrapping_add(1);
        inner.my_user_id = None;
        inner.last_td_load_failure = None;
        inner.chats.clear();
        inner.archived_chats.clear();
        inner.clear_folder_runtime_state(true);
        inner.messages.clear();
        inner.users.clear();
        inner.user_statuses.clear();
        inner.basic_group_members.clear();
        inner.supergroup_members.clear();
        inner.chat_online_counts.clear();
        inner.chat_basic_group_ids.clear();
        inner.chat_supergroup_ids.clear();
        inner.basic_group_chats.clear();
        inner.chat_titles_by_id.clear();
        inner.cached_only_ids.clear();
        inner.chats_cached_account = None;
        inner.chats_cache_dirty = false;
        inner.downloading_files.clear();
        inner.attachment_file_owners.clear();
        inner.chats_exhausted = false;
        inner.archive_chats_exhausted = false;
        inner.open_chat_id = None;
        inner.mode = "mock".into();
        inner.authorized = false;
        inner.auth_state = "starting".into();
        inner.auth_hint = "Switching account...".into();
    }

    restore_cached_chats(&runtime.inner);
    unidtk_api::log("telegram: switched account");
    if let Err(error) = ensure_started_locked(&runtime.inner, &load_guard) {
        unidtk_api::log(format!("telegram: start after the account switch failed: {error}"));
        runtime.inner.lock().unwrap().remember_error(error);
    }
    drop(load_guard);
    let status = runtime.inner.lock().unwrap().status();
    if let Ok(payload) = serde_json::to_value(&status) {
        unidtk_api::emit("telegram-status-update", payload);
    }
    Ok(status)
}

pub fn add_account(runtime: &TelegramRuntime) -> Result<TelegramStatus, String> {
    let load_guard = TD_LOAD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    {
        let mut inner = runtime.inner.lock().unwrap();
        inner.account_epoch = inner.account_epoch.wrapping_add(1);
        inner.authorized = false;
        inner.chats_cache_dirty = false;
    }
    shutdown_client(&runtime.inner);
    let mut config = load_config();
    let count = config.accounts.len() + 1;
    let new_id = format!(
        "acc_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    let new_account = TelegramAccount {
        id: new_id.clone(),
        name: format!("Account {count}"),
        phone: None,
        username: None,
        avatar_path: None,
        is_active: true,
    };
    for acc in &mut config.accounts {
        acc.is_active = false;
    }
    config.accounts.push(new_account);
    config.active_account_id = Some(new_id.clone());
    save_raw_config(&config)?;

    {
        let mut inner = runtime.inner.lock().unwrap();
        inner.active_account_id = new_id;
        inner.account_epoch = inner.account_epoch.wrapping_add(1);
        inner.my_user_id = None;
        inner.last_td_load_failure = None;
        inner.chats.clear();
        inner.archived_chats.clear();
        inner.clear_folder_runtime_state(true);
        inner.messages.clear();
        inner.users.clear();
        inner.user_statuses.clear();
        inner.basic_group_members.clear();
        inner.supergroup_members.clear();
        inner.chat_online_counts.clear();
        inner.chat_basic_group_ids.clear();
        inner.chat_supergroup_ids.clear();
        inner.basic_group_chats.clear();
        inner.chat_titles_by_id.clear();
        inner.cached_only_ids.clear();
        inner.chats_cached_account = None;
        inner.chats_cache_dirty = false;
        inner.downloading_files.clear();
        inner.attachment_file_owners.clear();
        inner.chats_exhausted = false;
        inner.archive_chats_exhausted = false;
        inner.open_chat_id = None;
        inner.mode = "mock".into();
        inner.authorized = false;
        inner.auth_state = "starting".into();
        inner.auth_hint = "Setting up new account...".into();
    }

    unidtk_api::log("telegram: added new account");
    if let Err(error) = ensure_started_locked(&runtime.inner, &load_guard) {
        unidtk_api::log(format!("telegram: start after adding the account failed: {error}"));
        runtime.inner.lock().unwrap().remember_error(error);
    }
    drop(load_guard);
    let status = runtime.inner.lock().unwrap().status();
    if let Ok(payload) = serde_json::to_value(&status) {
        unidtk_api::emit("telegram-status-update", payload);
    }
    Ok(status)
}

pub fn remove_account(
    runtime: &TelegramRuntime,
    account_id: String,
) -> Result<Vec<TelegramAccount>, String> {
    let mut config = load_config();
    if config.accounts.len() <= 1 {
        return Err("Cannot remove the only remaining account".into());
    }
    let was_active = config.active_account_id.as_deref() == Some(&account_id);
    config.accounts.retain(|a| a.id != account_id);

    if was_active {
        let next_id = config
            .accounts
            .first()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| "default".into());
        config.active_account_id = Some(next_id.clone());
        save_raw_config(&config)?;
        // The switch shuts the removed account's client down; only then are its
        // files free to be deleted.
        if let Err(error) = switch_account(runtime, next_id) {
            unidtk_api::log(format!("telegram: switching away from the removed account failed: {error}"));
        }
    } else {
        save_raw_config(&config)?;
    }

    let data_dir = tdlib_account_dir(&account_id);
    if account_id != "default" && data_dir.exists() {
        if let Err(error) = std::fs::remove_dir_all(&data_dir) {
            unidtk_api::log(format!(
                "telegram: the data of removed account {account_id} could not be deleted ({}): {error}",
                data_dir.display()
            ));
        }
    }

    Ok(list_accounts(runtime))
}

#[cfg(windows)]
type TdCreate = unsafe extern "C" fn() -> *mut c_void;
#[cfg(windows)]
type TdSend = unsafe extern "C" fn(*mut c_void, *const i8);
#[cfg(windows)]
type TdReceive = unsafe extern "C" fn(*mut c_void, f64) -> *const i8;
#[cfg(windows)]
type TdDestroy = unsafe extern "C" fn(*mut c_void);

#[cfg(windows)]
struct TdJson {
    client: *mut c_void,
    send_fn: TdSend,
    receive_fn: TdReceive,
    destroy_fn: TdDestroy,
    _library: windows::Win32::Foundation::HMODULE,
}

#[cfg(not(windows))]
struct TdJson;

#[cfg(windows)]
unsafe impl Send for TdJson {}
unsafe impl Sync for TdJson {}

#[cfg(windows)]
impl TdJson {
    fn load(path: Option<String>) -> Result<Self, String> {
        let path_str = path.unwrap_or_else(|| "tdjson.dll".into());
        let mut path_w: Vec<u16> = path_str.encode_utf16().collect();
        path_w.push(0);
        // Tauri may alter the DLL search path.  TDLib can have native
        // dependencies, so load it with its own directory as the dependency
        // search root instead of relying on the application's current folder.
        let library = unsafe {
            LoadLibraryExW(
                PCWSTR(path_w.as_ptr()),
                None,
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        }
        .map_err(|error| format!("failed to load tdjson.dll from {path_str}: {error}"))?;

        let create_fn: TdCreate = load_symbol(library, b"td_json_client_create\0")?;
        let send_fn: TdSend = load_symbol(library, b"td_json_client_send\0")?;
        let receive_fn: TdReceive = load_symbol(library, b"td_json_client_receive\0")?;
        let destroy_fn: TdDestroy = load_symbol(library, b"td_json_client_destroy\0")?;
        let client = unsafe { create_fn() };
        if client.is_null() {
            return Err("td_json_client_create returned null".into());
        }

        Ok(Self {
            client,
            send_fn,
            receive_fn,
            destroy_fn,
            _library: library,
        })
    }

    fn send(&self, request: &str) -> Result<(), String> {
        let request =
            CString::new(request).map_err(|_| "TDLib request contains NUL".to_string())?;
        unsafe { (self.send_fn)(self.client, request.as_ptr()) };
        Ok(())
    }

    fn receive(&self, timeout: f64) -> Result<Option<String>, String> {
        let ptr = unsafe { (self.receive_fn)(self.client, timeout) };
        if ptr.is_null() {
            return Ok(None);
        }
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .map_err(|error| format!("TDLib returned invalid UTF-8: {error}"))?
            .to_string();
        Ok(Some(text))
    }
}

#[cfg(windows)]
impl Drop for TdJson {
    fn drop(&mut self) {
        unsafe {
            (self.destroy_fn)(self.client);
            let _ = FreeLibrary(self._library);
        }
    }
}

#[cfg(windows)]
fn load_symbol<T>(library: windows::Win32::Foundation::HMODULE, name: &[u8]) -> Result<T, String>
where
    T: Copy,
{
    let proc = unsafe { GetProcAddress(library, PCSTR(name.as_ptr())) }
        .ok_or_else(|| format!("tdjson symbol not found: {}", String::from_utf8_lossy(name)))?;
    Ok(unsafe { std::mem::transmute_copy(&proc) })
}

#[cfg(not(windows))]
impl TdJson {
    fn load(_path: Option<String>) -> Result<Self, String> {
        Err("TDLib dynamic loading is implemented for Windows builds only".into())
    }

    fn send(&self, _request: &str) -> Result<(), String> {
        Err(TELEGRAM_STAGE5_ERROR.into())
    }

    fn receive(&self, _timeout: f64) -> Result<Option<String>, String> {
        Err(TELEGRAM_STAGE5_ERROR.into())
    }
}

fn parse_chat(chat: &Value) -> TelegramChat {
    let id = chat.get("id").map(td_id_to_string).unwrap_or_default();
    let title = chat
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Telegram")
        .to_string();
    let unread = chat
        .get("unread_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let chat_type = chat.get("type");
    let kind = parse_chat_kind(chat_type);
    let favorite = chat
        .get("positions")
        .and_then(Value::as_array)
        .map(|positions| {
            positions.iter().any(|pos| {
                is_main_position(pos)
                    && pos
                        .get("is_pinned")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    let order = chat_order(chat);
    let last = chat.get("last_message");
    let muted = chat
        .get("notification_settings")
        .map(is_muted)
        .unwrap_or(false);
    let (photo_file_id, photo_path) = chat
        .get("photo")
        .and_then(|photo| photo.get("small"))
        .map(file_info)
        .unwrap_or((None, None));
    let last_message_id = last
        .and_then(|message| message.get("id"))
        .map(td_id_to_string)
        .filter(|value| !value.is_empty());
    let pinned_message_id = chat
        .get("pinned_message_id")
        .map(td_id_to_string)
        .filter(|id| !id.is_empty() && id != "0");
    let last_read_outbox_message_id = chat
        .get("last_read_outbox_message_id")
        .map(td_id_to_string)
        .filter(|id| !id.is_empty() && id != "0");
    let is_marked_unread = chat
        .get("is_marked_as_unread")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (user_id, is_forum, member_count) = match chat_type.and_then(|t| t.get("@type")).and_then(Value::as_str) {
        Some("chatTypePrivate") | Some("chatTypeSecret") => {
            let uid = chat_type.and_then(|t| t.get("user_id")).map(td_id_to_string);
            (uid, Some(false), None)
        }
        Some("chatTypeSupergroup") => {
            let is_forum = chat_type.and_then(|t| t.get("is_forum")).and_then(Value::as_bool)
                .or_else(|| chat.get("is_forum").and_then(Value::as_bool))
                .or_else(|| chat.get("view_as_topics").and_then(Value::as_bool))
                .unwrap_or(false);
            let member_count = chat.get("member_count").and_then(Value::as_i64).map(|n| n as i32);
            (None, Some(is_forum), member_count)
        }
        Some("chatTypeBasicGroup") => {
            let member_count = chat.get("member_count").and_then(Value::as_i64).map(|n| n as i32);
            (None, Some(false), member_count)
        }
        _ => (None, Some(false), None),
    };

    let linked_community_id = chat
        .get("linked_community_id")
        .map(td_id_to_string)
        .or_else(|| chat_type.and_then(|t| t.get("linked_community_id")).map(td_id_to_string));
    let has_subchats = chat.get("has_subchats").and_then(Value::as_bool);
    let linked_community_id = linked_community_id.filter(|id| !id.is_empty() && id != "0");

    TelegramChat {
        id,
        title: title.clone(),
        initials: initials(&title),
        favorite,
        order,
        unread,
        kind,
        preview: last.map(preview_from_message).unwrap_or_default(),
        time: last.map(time_from_message).unwrap_or_default(),
        muted,
        photo_file_id,
        photo_path,
        last_message_id,
        user_id,
        status: None,
        is_forum,
        member_count,
        online_member_count: None,
        linked_community_id,
        has_subchats,
        pinned_message_id,
        last_read_outbox_message_id,
        last_read_inbox_message_id: json_i64(chat.get("last_read_inbox_message_id"))
            .filter(|id| *id > 0).map(|id| id.to_string()),
        has_protected_content: chat["has_protected_content"].as_bool().unwrap_or(false),
        is_marked_unread,
    }
}

fn parse_user_status(status: &Value) -> String {
    match status.get("@type").and_then(Value::as_str) {
        Some("userStatusOnline") => "online".into(),
        Some("userStatusRecently") => "recently".into(),
        Some("userStatusLastWeek") => "last_week".into(),
        Some("userStatusLastMonth") => "last_month".into(),
        Some("userStatusOffline") => {
            let was_online = status.get("was_online").and_then(Value::as_i64).unwrap_or(0);
            format!("was_online:{was_online}")
        }
        _ => "recently".into(),
    }
}

fn parse_chat_folders_update(value: &Value) -> TelegramFoldersSnapshot {
    let main_chat_list_position = value
        .get("main_chat_list_position")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let folders = value
        .get("chat_folders")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let id = entry.get("id").and_then(Value::as_i64).map(|v| v as i32)?;
                    if id == 0 {
                        return None;
                    }
                    let title = entry
                        .pointer("/name/text/text")
                        .and_then(Value::as_str)
                        .or_else(|| entry.get("title").and_then(Value::as_str))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if title.is_empty() {
                        return None;
                    }
                    let icon = entry
                        .pointer("/icon/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    Some(TelegramChatFolder {
                        id,
                        title,
                        icon,
                        unread: 0,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    TelegramFoldersSnapshot {
        folders,
        main_chat_list_position,
    }
}

fn chat_order(chat: &Value) -> i64 {
    chat.get("positions")
        .and_then(Value::as_array)
        .and_then(|positions| {
            positions
                .iter()
                .filter(|position| is_main_position(position))
                .filter_map(|position| json_i64(position.get("order")))
                .max()
        })
        .unwrap_or(0)
}

fn is_main_position(position: &Value) -> bool {
    position
        .get("list")
        .and_then(|list| list.get("@type"))
        .and_then(Value::as_str)
        == Some("chatListMain")
        && json_i64(position.get("order")).unwrap_or(0) != 0
}

fn is_archive_position(position: &Value) -> bool {
    position
        .get("list")
        .and_then(|list| list.get("@type"))
        .and_then(Value::as_str)
        == Some("chatListArchive")
        && json_i64(position.get("order")).unwrap_or(0) != 0
}

fn is_removed_from_main(position: &Value) -> bool {
    position
        .get("list")
        .and_then(|list| list.get("@type"))
        .and_then(Value::as_str)
        == Some("chatListMain")
        && json_i64(position.get("order")).unwrap_or(0) == 0
}

fn json_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
    })
}

fn parse_chat_kind(chat_type: Option<&Value>) -> String {
    let Some(chat_type) = chat_type else {
        return "private".into();
    };
    match chat_type.get("@type").and_then(Value::as_str).unwrap_or("") {
        "chatTypePrivate" => "private".into(),
        "chatTypeBasicGroup" => "group".into(),
        "chatTypeSupergroup" => {
            let is_channel = chat_type
                .get("is_channel")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_channel {
                "channel".into()
            } else {
                "supergroup".into()
            }
        }
        "chatTypeSecret" => "secret".into(),
        other => other.trim_start_matches("chatType").to_lowercase(),
    }
}

fn is_muted(settings: &Value) -> bool {
    settings
        .get("mute_for")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
}

// Message body shown inside the thread. Unlike `preview_from_message` (used
// for one-line chat previews), media messages must NOT fall back to a type
// label ("Photo", "Video") — the attachment itself is rendered separately, so
// the text is the caption or nothing.
fn message_text(message: &Value) -> String {
    let Some(content) = message.get("content") else {
        return String::new();
    };
    match content.get("@type").and_then(Value::as_str).unwrap_or("") {
        "messagePhoto" | "messageVideo" | "messageAnimation" | "messageDocument"
        | "messageAudio" | "messageVoiceNote" | "messageVideoNote" | "messageSticker" => content
            .get("caption")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => preview_from_message(message),
    }
}

/// Union two message lists by id (later wins for the same id). Order is
/// oldest→newest by numeric TDLib message id. Empty-id local echoes are kept
/// at the end. Matches the Vec layout used by `parse_messages` (reversed TDLib
/// newest-first batches) and `updateNewMessage` / `store_sent_message` pushes.
fn merge_messages(
    existing: Vec<TelegramMessage>,
    incoming: Vec<TelegramMessage>,
) -> Vec<TelegramMessage> {
    let mut by_id: HashMap<String, TelegramMessage> = HashMap::new();
    let mut empty_id: Vec<TelegramMessage> = Vec::new();
    for message in existing.into_iter().chain(incoming) {
        if message.id.is_empty() {
            empty_id.push(message);
            continue;
        }
        by_id.insert(message.id.clone(), message);
    }
    let mut ids: Vec<String> = by_id.keys().cloned().collect();
    ids.sort_by_key(|id| id.parse::<i64>().unwrap_or(0));
    let mut out: Vec<TelegramMessage> = ids
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();
    out.extend(empty_id);
    out
}

/// Drop the oldest entries so the Vec keeps at most `max` chronologically
/// newest messages (layout is oldest→newest).
fn trim_messages_to_cap(list: &mut Vec<TelegramMessage>, max: usize) {
    if list.len() > max {
        let drop_count = list.len() - max;
        list.drain(0..drop_count);
    }
}

fn parse_message_with(
    message: &Value,
    from: String,
    known_custom_emojis: &HashMap<String, String>,
) -> (TelegramMessage, Vec<String>) {
    let attachment_info = parse_attachment(message);
    let reply_to = message.get("reply_to");
    let reply_to_message_id = reply_to
        .and_then(|r| r.get("message_id"))
        .or_else(|| message.get("reply_to_message_id"))
        .map(td_id_to_string)
        .filter(|id| !id.is_empty() && id != "0");
    let reply_to_text = reply_to
        .and_then(|r| r.get("quote"))
        .and_then(|q| q.get("text"))
        .and_then(|t| t.get("text"))
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .or_else(|| {
            reply_to
                .and_then(|r| r.get("content"))
                .map(message_text)
                .filter(|s| !s.is_empty())
        });
    let reply_to_sender = reply_to
        .and_then(|r| r.get("origin"))
        .and_then(|o| match o.get("@type").and_then(Value::as_str)? {
            "messageOriginHiddenUser" => o.get("sender_user_name").and_then(Value::as_str).map(|s| s.to_string()),
            _ => None,
        });
    let reply_markup = message.get("reply_markup").cloned();
    let message_thread_id = thread_id_from_message(message);
    let author_signature = message
        .get("author_signature")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|signature| !signature.is_empty())
        .map(str::to_string);
    let media_album_id = message
        .get("media_album_id")
        .map(td_id_to_string)
        .filter(|id| !id.is_empty() && id != "0");
    let is_pinned = message.get("is_pinned").and_then(Value::as_bool).filter(|&p| p);
    let is_edited = message.get("edit_date").and_then(Value::as_i64).filter(|&d| d > 0).map(|_| true);
    let sending_state = extras::parse_sending_state(message);
    let forward_from = extras::parse_forward_origin(message, &HashMap::new(), &HashMap::new());
    let views = message
        .pointer("/interaction_info/view_count")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0);

    let (reactions, reaction_items, missing_custom_ids) = parse_reactions_full(
        message.get("interaction_info"),
        known_custom_emojis,
    );

    let msg = TelegramMessage {
        id: message.get("id").map(td_id_to_string).unwrap_or_default(),
        from,
        author_signature,
        text: message_text(message),
        entities: parse_entities(message),
        time: time_from_message(message),
        reactions,
        reaction_items,
        attachment: attachment_info.as_ref().map(|info| info.label.clone()),
        attachment_kind: attachment_info.as_ref().map(|info| info.kind.clone()),
        attachment_file_id: attachment_info.as_ref().and_then(|info| info.file_id),
        attachment_local_path: attachment_info.as_ref().and_then(|info| info.local_path.clone()),
        attachment_width: attachment_info.as_ref().and_then(|info| info.width),
        attachment_height: attachment_info.as_ref().and_then(|info| info.height),
        attachment_duration: attachment_info.as_ref().and_then(|info| info.duration),
        attachment_size: attachment_info.as_ref().and_then(|info| info.size),
        attachment_performer: attachment_info.as_ref().and_then(|info| info.performer.clone()),
        attachment_title: attachment_info.as_ref().and_then(|info| info.title.clone()),
        attachment_waveform: attachment_info.as_ref().and_then(|info| info.waveform.clone()),
        thumbnail_file_id: attachment_info.as_ref().and_then(|info| info.thumbnail_file_id),
        thumbnail_local_path: attachment_info.as_ref().and_then(|info| info.thumbnail_local_path.clone()),
        sticker: parse_sticker(message),
        reply_to_message_id,
        reply_to_sender,
        reply_to_text,
        reply_markup,
        message_thread_id,
        media_album_id,
        is_pinned,
        is_edited,
        sending_state,
        forward_from,
        views,
        can_be_saved: message["can_be_saved"].as_bool().unwrap_or(false),
        can_retry: interaction::can_retry_without_side_effects(message),
    };

    (msg, missing_custom_ids)
}

/// Handmade local echo when sendMessage does not return a parseable message.
fn msg(
    from: &str,
    text: &str,
    time: &str,
    attachment: Option<&str>,
    attachment_kind: Option<&str>,
) -> TelegramMessage {
    TelegramMessage {
        id: String::new(),
        from: from.into(),
        author_signature: None,
        text: text.into(),
        entities: None,
        time: time.into(),
        reactions: None,
        reaction_items: None,
        attachment: attachment.map(str::to_string),
        attachment_kind: attachment_kind.map(str::to_string),
        attachment_file_id: None,
        attachment_local_path: None,
        attachment_width: None,
        attachment_height: None,
        attachment_duration: None,
        attachment_size: None,
        attachment_performer: None,
        attachment_title: None,
        attachment_waveform: None,
        thumbnail_file_id: None,
        thumbnail_local_path: None,
        sticker: None,
        reply_to_message_id: None,
        reply_to_sender: None,
        reply_to_text: None,
        reply_markup: None,
        message_thread_id: None,
        media_album_id: None,
        is_pinned: None,
        is_edited: None,
        sending_state: None,
        forward_from: None,
        views: None,
        can_be_saved: false,
        can_retry: false,
    }
}

fn parse_entities(message: &Value) -> Option<Vec<TelegramEntity>> {
    let content = message.get("content")?;
    let text_obj = match content.get("@type").and_then(Value::as_str)? {
        "messageText" => content.get("text"),
        "messagePhoto" | "messageVideo" | "messageAnimation" | "messageDocument" | "messageAudio" => {
            content.get("caption")
        }
        _ => None,
    }?;
    let entities = text_obj.get("entities")?.as_array()?;
    let parsed: Vec<TelegramEntity> = entities.iter().filter_map(parse_entity).collect();
    if parsed.is_empty() {
        None
    } else {
        Some(parsed)
    }
}

fn parse_entity(entity: &Value) -> Option<TelegramEntity> {
    let offset = entity.get("offset").and_then(Value::as_i64)? as i32;
    let length = entity.get("length").and_then(Value::as_i64)? as i32;
    let entity_type = entity.get("type")?;
    let raw_kind = entity_type
        .get("@type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches("textEntityType");
    let mut chars = raw_kind.chars();
    let kind = match chars.next() {
        Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
        None => return None,
    };
    let url = entity_type.get("url").and_then(Value::as_str).map(str::to_string);
    let language = entity_type
        .get("language")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(TelegramEntity {
        kind,
        offset,
        length,
        url,
        language,
    })
}

struct AttachmentInfo {
    label: String,
    kind: String,
    file_id: Option<i32>,
    local_path: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<i32>,
    size: Option<i64>,
    performer: Option<String>,
    title: Option<String>,
    waveform: Option<String>,
    thumbnail_file_id: Option<i32>,
    thumbnail_local_path: Option<String>,
}

impl AttachmentInfo {
    fn plain(label: &str, kind: &str) -> Self {
        Self {
            label: label.into(),
            kind: kind.into(),
            file_id: None,
            local_path: None,
            width: None,
            height: None,
            duration: None,
            size: None,
            performer: None,
            title: None,
            waveform: None,
            thumbnail_file_id: None,
            thumbnail_local_path: None,
        }
    }
}

fn value_dims(value: Option<&Value>) -> (Option<i32>, Option<i32>) {
    let Some(value) = value else {
        return (None, None);
    };
    (
        value.get("width").and_then(Value::as_i64).map(|v| v as i32),
        value.get("height").and_then(Value::as_i64).map(|v| v as i32),
    )
}

fn file_info(file: &Value) -> (Option<i32>, Option<String>) {
    let id = file.get("id").and_then(Value::as_i64).map(|v| v as i32);
    let local_path = file.get("local").and_then(|local| {
        let completed = local
            .get("is_downloading_completed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !completed {
            return None;
        }
        local
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|path| !path.is_empty())
    });
    (id, local_path)
}

fn parse_sender(message: &Value) -> String {
    if message
        .get("is_outgoing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "me".into();
    }
    message
        .get("sender_id")
        .and_then(|sender| sender.get("@type"))
        .and_then(Value::as_str)
        .unwrap_or("sender")
        .trim_start_matches("messageSender")
        .to_lowercase()
}

fn preview_from_message(message: &Value) -> String {
    let Some(content) = message.get("content") else {
        return String::new();
    };
    match content.get("@type").and_then(Value::as_str).unwrap_or("") {
        "messageText" => content
            .get("text")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "messagePhoto" => content
            .get("caption")
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("Photo")
            .to_string(),
        "messageDocument" => content
            .get("document")
            .and_then(|value| value.get("file_name"))
            .and_then(Value::as_str)
            .unwrap_or("Document")
            .to_string(),
        "messageVideo" => caption_or_label(content, "Video"),
        "messageAnimation" => caption_or_label(content, "GIF"),
        "messageAudio" => content
            .get("audio")
            .and_then(|value| value.get("file_name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("Audio")
            .to_string(),
        "messageVoiceNote" => "Voice message".into(),
        "messageVideoNote" => "Video message".into(),
        "messageContact" => "Contact".into(),
        "messageLocation" => "Location".into(),
        "messagePoll" => content
            .get("poll")
            .and_then(|value| value.get("question"))
            .and_then(|value| value.get("text"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or("Poll")
            .to_string(),
        "messageSticker" => "Sticker".into(),
        other => other.trim_start_matches("message").to_string(),
    }
}

fn caption_or_label(content: &Value, label: &str) -> String {
    content
        .get("caption")
        .and_then(|value| value.get("text"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or(label)
        .to_string()
}

fn parse_attachment(message: &Value) -> Option<AttachmentInfo> {
    let content = message.get("content")?;
    match content.get("@type").and_then(Value::as_str)? {
        "messagePhoto" => {
            // Prefer smallest size with width >= 480 for preview; fall back to largest.
            // TDLib does not guarantee sizes are ordered by width — sort first.
            let best = content
                .get("photo")
                .and_then(|photo| photo.get("sizes"))
                .and_then(Value::as_array)
                .and_then(|sizes| {
                    let mut ordered: Vec<&Value> = sizes.iter().collect();
                    ordered.sort_by_key(|size| {
                        size.get("width").and_then(Value::as_i64).unwrap_or(0)
                    });
                    ordered
                        .iter()
                        .find(|size| {
                            size.get("width")
                                .and_then(Value::as_i64)
                                .map(|w| w >= 480)
                                .unwrap_or(false)
                        })
                        .copied()
                        .or_else(|| ordered.last().copied())
                });
            let (file_id, local_path) = best
                .and_then(|size| size.get("photo"))
                .map(file_info)
                .unwrap_or((None, None));
            let (width, height) = value_dims(best);
            let size = best.and_then(|size| size.get("photo")).and_then(|f| f.get("size").and_then(Value::as_i64));
            Some(AttachmentInfo {
                label: "Photo".into(),
                kind: "photo".into(),
                file_id,
                local_path,
                width,
                height,
                duration: None,
                size,
                performer: None,
                title: None,
                waveform: None,
                thumbnail_file_id: None,
                thumbnail_local_path: None,
            })
        }
        "messageAnimation" => {
            let animation = content.get("animation");
            let file = animation.and_then(|a| a.get("animation"));
            let (file_id, local_path) = file.map(file_info).unwrap_or((None, None));
            let (width, height) = value_dims(animation);
            let duration = animation.and_then(|a| a.get("duration")).and_then(Value::as_i64).map(|v| v as i32);
            let size = file.and_then(|f| f.get("size").and_then(Value::as_i64));
            let (thumbnail_file_id, thumbnail_local_path) = animation
                .and_then(|a| a.get("thumbnail"))
                .and_then(|t| t.get("file"))
                .map(file_info)
                .unwrap_or((None, None));
            Some(AttachmentInfo {
                label: "GIF".into(),
                kind: "animation".into(),
                file_id,
                local_path,
                width,
                height,
                duration,
                size,
                performer: None,
                title: None,
                waveform: None,
                thumbnail_file_id,
                thumbnail_local_path,
            })
        }
        "messageDocument" => {
            let doc = content.get("document");
            let file = doc.and_then(|d| d.get("document"));
            let (file_id, local_path) = file.map(file_info).unwrap_or((None, None));
            let label = doc
                .and_then(|d| d.get("file_name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("Document")
                .to_string();
            let size = file.and_then(|f| f.get("size").and_then(Value::as_i64));
            let (thumbnail_file_id, thumbnail_local_path) = doc
                .and_then(|d| d.get("thumbnail"))
                .and_then(|t| t.get("file"))
                .map(file_info)
                .unwrap_or((None, None));
            Some(AttachmentInfo {
                label,
                kind: "document".into(),
                file_id,
                local_path,
                width: None,
                height: None,
                duration: None,
                size,
                performer: None,
                title: None,
                waveform: None,
                thumbnail_file_id,
                thumbnail_local_path,
            })
        }
        "messageVideo" => {
            let video = content.get("video");
            let file = video.and_then(|v| v.get("video"));
            let (file_id, local_path) = file.map(file_info).unwrap_or((None, None));
            let (width, height) = value_dims(video);
            let duration = video.and_then(|v| v.get("duration")).and_then(Value::as_i64).map(|v| v as i32);
            let size = file.and_then(|f| f.get("size").and_then(Value::as_i64));
            let (thumbnail_file_id, thumbnail_local_path) = video
                .and_then(|v| v.get("thumbnail"))
                .and_then(|t| t.get("file"))
                .map(file_info)
                .unwrap_or((None, None));
            let label = video
                .and_then(|v| v.get("file_name"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("Video")
                .to_string();
            Some(AttachmentInfo {
                label,
                kind: "video".into(),
                file_id,
                local_path,
                width,
                height,
                duration,
                size,
                performer: None,
                title: None,
                waveform: None,
                thumbnail_file_id,
                thumbnail_local_path,
            })
        }
        "messageAudio" => {
            let audio = content.get("audio");
            let file = audio.and_then(|a| a.get("audio"));
            let (file_id, local_path) = file.map(file_info).unwrap_or((None, None));
            let duration = audio.and_then(|a| a.get("duration")).and_then(Value::as_i64).map(|v| v as i32);
            let performer = audio.and_then(|a| a.get("performer")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            let title = audio.and_then(|a| a.get("title")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            let size = file.and_then(|f| f.get("size").and_then(Value::as_i64));
            let (thumbnail_file_id, thumbnail_local_path) = audio
                .and_then(|a| a.get("album_cover_thumbnail"))
                .and_then(|t| t.get("file"))
                .map(file_info)
                .unwrap_or((None, None));
            let label = title.clone().or_else(|| audio.and_then(|a| a.get("file_name")).and_then(Value::as_str).map(str::to_string)).unwrap_or_else(|| "Audio".into());
            Some(AttachmentInfo {
                label,
                kind: "audio".into(),
                file_id,
                local_path,
                width: None,
                height: None,
                duration,
                size,
                performer,
                title,
                waveform: None,
                thumbnail_file_id,
                thumbnail_local_path,
            })
        }
        "messageVoiceNote" => {
            let voice = content.get("voice_note");
            let file = voice.and_then(|v| v.get("voice"));
            let (file_id, local_path) = file.map(file_info).unwrap_or((None, None));
            let duration = voice.and_then(|v| v.get("duration")).and_then(Value::as_i64).map(|v| v as i32);
            let waveform = voice.and_then(|v| v.get("waveform")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
            let size = file.and_then(|f| f.get("size").and_then(Value::as_i64));
            Some(AttachmentInfo {
                label: "Voice message".into(),
                kind: "voice".into(),
                file_id,
                local_path,
                width: None,
                height: None,
                duration,
                size,
                performer: None,
                title: None,
                waveform,
                thumbnail_file_id: None,
                thumbnail_local_path: None,
            })
        }
        "messageVideoNote" => {
            let note = content.get("video_note");
            let file = note.and_then(|v| v.get("video"));
            let (file_id, local_path) = file.map(file_info).unwrap_or((None, None));
            let length = note.and_then(|v| v.get("length")).and_then(Value::as_i64).map(|v| v as i32);
            let duration = note.and_then(|v| v.get("duration")).and_then(Value::as_i64).map(|v| v as i32);
            let size = file.and_then(|f| f.get("size").and_then(Value::as_i64));
            let (thumbnail_file_id, thumbnail_local_path) = note
                .and_then(|v| v.get("thumbnail"))
                .and_then(|t| t.get("file"))
                .map(file_info)
                .unwrap_or((None, None));
            Some(AttachmentInfo {
                label: "Video message".into(),
                kind: "videoNote".into(),
                file_id,
                local_path,
                width: length,
                height: length,
                duration,
                size,
                performer: None,
                title: None,
                waveform: None,
                thumbnail_file_id,
                thumbnail_local_path,
            })
        }
        "messageContact" => Some(AttachmentInfo::plain("Contact", "contact")),
        "messageLocation" => Some(AttachmentInfo::plain("Location", "location")),
        "messagePoll" => Some(AttachmentInfo::plain("Poll", "poll")),
        _ => None,
    }
}

fn parse_sticker(message: &Value) -> Option<String> {
    let content = message.get("content")?;
    if content.get("@type").and_then(Value::as_str) != Some("messageSticker") {
        return None;
    }
    content
        .get("sticker")
        .and_then(|value| value.get("emoji"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn parse_reactions_full(
    interaction_info: Option<&Value>,
    known_custom_emojis: &HashMap<String, String>,
) -> (Option<String>, Option<Vec<TelegramReactionItem>>, Vec<String>) {
    let Some(interaction_info) = interaction_info else {
        return (None, None, Vec::new());
    };
    let Some(reactions_arr) = interaction_info
        .get("reactions")
        .and_then(|r| r.get("reactions"))
        .and_then(Value::as_array)
    else {
        return (None, None, Vec::new());
    };

    let mut legacy_parts = Vec::new();
    let mut items = Vec::new();
    let mut missing_ids = Vec::new();

    for reaction in reactions_arr {
        let count = reaction
            .get("total_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let is_chosen = reaction
            .get("is_chosen")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(type_val) = reaction.get("type") else {
            continue;
        };
        let type_name = type_val.get("@type").and_then(Value::as_str).unwrap_or("");

        match type_name {
            "reactionTypeEmoji" => {
                if let Some(emoji_str) = type_val.get("emoji").and_then(Value::as_str) {
                    if count == 0 {
                        legacy_parts.push(emoji_str.to_string());
                    } else {
                        legacy_parts.push(format!("{emoji_str} {count}"));
                    }
                    items.push(TelegramReactionItem {
                        reaction_type: "emoji".into(),
                        emoji: Some(emoji_str.to_string()),
                        custom_emoji_id: None,
                        custom_emoji_path: None,
                        count,
                        is_chosen,
                    });
                }
            }
            "reactionTypeCustomEmoji" => {
                let custom_emoji_id = type_val.get("custom_emoji_id").map(td_id_to_string).unwrap_or_default();
                if !custom_emoji_id.is_empty() && custom_emoji_id != "0" {
                    if count == 0 {
                        legacy_parts.push("custom".to_string());
                    } else {
                        legacy_parts.push(format!("custom {count}"));
                    }
                    let path = known_custom_emojis.get(&custom_emoji_id).cloned();
                    if path.is_none() {
                        missing_ids.push(custom_emoji_id.clone());
                    }
                    items.push(TelegramReactionItem {
                        reaction_type: "custom_emoji".into(),
                        emoji: None,
                        custom_emoji_id: Some(custom_emoji_id),
                        custom_emoji_path: path,
                        count,
                        is_chosen,
                    });
                }
            }
            "reactionTypePaid" => {
                if count == 0 {
                    legacy_parts.push("⭐️".to_string());
                } else {
                    legacy_parts.push(format!("⭐️ {count}"));
                }
                items.push(TelegramReactionItem {
                    reaction_type: "paid".into(),
                    emoji: Some("⭐️".into()),
                    custom_emoji_id: None,
                    custom_emoji_path: None,
                    count,
                    is_chosen,
                });
            }
            _ => {}
        }
    }

    let legacy_str = if legacy_parts.is_empty() {
        None
    } else {
        Some(legacy_parts.join("  "))
    };
    let items_vec = if items.is_empty() {
        None
    } else {
        Some(items)
    };

    (legacy_str, items_vec, missing_ids)
}

fn time_from_message(message: &Value) -> String {
    let Some(date) = message.get("date").and_then(Value::as_i64) else {
        return String::new();
    };
    date.to_string()
}

fn sorted_chats(mut chats: Vec<TelegramChat>) -> Vec<TelegramChat> {
    chats.sort_by(|a, b| {
        b.favorite
            .cmp(&a.favorite)
            .then_with(|| b.order.cmp(&a.order))
            .then_with(|| b.unread.cmp(&a.unread))
            .then_with(|| a.title.cmp(&b.title))
    });
    chats
}

fn initials(title: &str) -> String {
    let mut result = title
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>();
    if result.is_empty() {
        result = "?".into();
    }
    result.to_uppercase()
}

fn parse_chat_id(chat_id: &str) -> i64 {
    chat_id.parse::<i64>().unwrap_or_default()
}

fn td_id_to_string(value: &Value) -> String {
    value
        .as_i64()
        .map(|value| value.to_string())
        .or_else(|| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn tdlib_account_dir(account_id: &str) -> std::path::PathBuf {
    let base = unidtk_api::paths::data_dir().join("tdlib");
    if account_id == "default" || account_id.is_empty() {
        base
    } else {
        base.join("accounts").join(account_id)
    }
}

fn telegram_config_path() -> std::path::PathBuf {
    unidtk_api::paths::data_dir().join("telegram_config.json")
}

fn save_raw_config(config: &TelegramConfig) -> Result<(), String> {
    if let Some(db) = TELEGRAM_DB.get() {
        let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
        db.kv_set("config", &bytes)?;
        return Ok(());
    }
    let path = telegram_config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| e.to_string())
}

pub(crate) fn load_config() -> TelegramConfig {
    if let Some(db) = TELEGRAM_DB.get() {
        if let Ok(Some(bytes)) = db.kv_get("config") {
            if let Ok(config) = serde_json::from_slice::<TelegramConfig>(&bytes) {
                return with_config_defaults(config);
            }
        }
    }

    let path = telegram_config_path();
    if let Some(config) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
    {
        let res = with_config_defaults(config);
        migrate_legacy_config(&path, TELEGRAM_DB.get().is_some(), &res, save_raw_config);
        return res;
    }

    let config = with_config_defaults(TelegramConfig::default());
    if let Err(error) = save_raw_config(&config) {
        unidtk_api::log(format!("telegram: saving the default config failed: {error}"));
    }
    config
}

/// Moves the legacy JSON config into the database. The file is the only copy
/// until the database write has succeeded, so it is removed only after that.
/// Without a database the file is the store itself and stays untouched.
fn migrate_legacy_config(
    path: &std::path::Path,
    db_backed: bool,
    config: &TelegramConfig,
    save: impl FnOnce(&TelegramConfig) -> Result<(), String>,
) {
    if !db_backed {
        return;
    }
    match save(config) {
        Ok(()) => {
            let _ = std::fs::remove_file(path);
        }
        Err(error) => unidtk_api::log(format!(
            "telegram: legacy config kept, database write failed: {error}"
        )),
    }
}

fn load_config_from_db(db: &dyn unidtk_api::ModuleDb) -> TelegramConfig {
    if let Ok(Some(bytes)) = db.kv_get("config") {
        if let Ok(config) = serde_json::from_slice::<TelegramConfig>(&bytes) {
            return with_config_defaults(config);
        }
    }
    with_config_defaults(TelegramConfig::default())
}

fn with_config_defaults(mut config: TelegramConfig) -> TelegramConfig {
    if config.api_id.trim().is_empty() {
        config.api_id = DEFAULT_TELEGRAM_API_ID.to_string();
    }
    if config.api_hash.trim().is_empty() {
        config.api_hash = DEFAULT_TELEGRAM_API_HASH.to_string();
    }
    // Old builds saved a path under `backend\vendor`, while TDLib now lives
    // in `backend\opt` and is bundled next to the executable. A saved path
    // must not prevent the working bundled library from being used.
    let configured_path_is_valid = !config.tdjson_path.trim().is_empty()
        && std::path::Path::new(config.tdjson_path.trim()).is_file();
    if !configured_path_is_valid {
        if let Some(path) = bundled_tdjson_path() {
            config.tdjson_path = path.to_string_lossy().to_string();
        }
    }
    // Default proxy is direct ("none"). Legacy removed managed modes ("byedpi",
    // "vless") and blank values normalize to "none"; explicit "socks5"/"http"
    // choices are preserved.
    let proxy = normalize_proxy_type(config.proxy_type.as_deref());
    config.proxy_type = Some(proxy);
    let active_id = config
        .active_account_id
        .clone()
        .unwrap_or_else(|| "default".to_string());
    if config.accounts.is_empty() {
        config.accounts.push(TelegramAccount {
            id: active_id.clone(),
            name: "Main Account".to_string(),
            phone: None,
            username: None,
            avatar_path: None,
            is_active: true,
        });
        config.active_account_id = Some(active_id);
    }
    config
}

fn bundled_tdjson_path() -> Option<std::path::PathBuf> {
    let current_dir = std::env::current_dir().ok();
    let current_exe = std::env::current_exe().ok();
    let mut candidates = Vec::new();
    if let Some(dir) = current_dir {
        candidates.push(
            dir.join("app-tauri")
                .join("backend")
                .join("opt")
                .join("tdlib-native")
                .join("win32-x64")
                .join("tdjson.dll"),
        );
        candidates.push(
            dir.join("backend")
                .join("opt")
                .join("tdlib-native")
                .join("win32-x64")
                .join("tdjson.dll"),
        );
        candidates.push(
            dir.join("opt")
                .join("tdlib-native")
                .join("win32-x64")
                .join("tdjson.dll"),
        );
    }
    if let Some(exe) = current_exe.and_then(|path| path.parent().map(std::path::Path::to_path_buf))
    {
        candidates.push(exe.join("tdjson.dll"));
        candidates.push(
            exe.join("app-tauri")
                .join("backend")
                .join("opt")
                .join("tdlib-native")
                .join("win32-x64")
                .join("tdjson.dll"),
        );
    }
    candidates.push(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("opt")
            .join("tdlib-native")
            .join("win32-x64")
            .join("tdjson.dll"),
    );
    candidates.into_iter().find(|path| path.exists())
}

/// Telegram module: the runtime is created in `init` (the AppHandle and the VPN
/// subscription are also passed in there), and the commands read it from here.
/// What Telegram shows in the menu's declared fields (`r[modules.settings-contract]`).
const DECLARED_SETTINGS: &[SettingSpec] = &[
    SettingSpec {
        key: "api_id",
        label: "API ID",
        summary: "my.telegram.org: приложения → API development tools",
        kind: SettingKind::Text { placeholder: "1234567", max_chars: 16 },
        secret: false,
    },
    SettingSpec {
        key: "api_hash",
        label: "API hash",
        summary: "Секрет приложения с my.telegram.org",
        kind: SettingKind::Text { placeholder: "abcdef…", max_chars: 64 },
        secret: true,
    },
    SettingSpec {
        key: "tdjson_path",
        label: "tdjson.dll",
        summary: "Путь к библиотеке TDLib; пусто — из папки приложения",
        kind: SettingKind::Text { placeholder: "C:\\…\\tdjson.dll", max_chars: 260 },
        secret: false,
    },
    SettingSpec {
        key: "proxy_type",
        label: "Прокси",
        summary: "Как Telegram ходит в сеть",
        kind: SettingKind::Choice {
            options: &[("none", "Без прокси"), ("socks5", "SOCKS5"), ("http", "HTTP")],
            default: "none",
        },
        secret: false,
    },
    SettingSpec {
        key: "proxy_host",
        label: "Хост прокси",
        summary: "Для SOCKS5 и HTTP",
        kind: SettingKind::Text { placeholder: "127.0.0.1", max_chars: 255 },
        secret: false,
    },
    SettingSpec {
        key: "proxy_port",
        label: "Порт прокси",
        summary: "1–65535",
        kind: SettingKind::Number { min: 1, max: 65535, default: 1080 },
        secret: false,
    },
];

/// The kernel's keeper of [`DECLARED_SETTINGS`], from the module's context.
static DECLARED: OnceLock<Arc<dyn ModuleSettings>> = OnceLock::new();

pub struct TelegramModule {
    runtime: std::sync::Mutex<Option<TelegramRuntime>>,
    #[cfg(windows)]
    worker: std::sync::Mutex<Option<Arc<worker_host::WorkerHost>>>,
    diagnostic: AtomicBool,
}

impl TelegramModule {
    pub fn new() -> Self {
        Self {
            runtime: std::sync::Mutex::new(None),
            #[cfg(windows)]
            worker: std::sync::Mutex::new(None),
            diagnostic: AtomicBool::new(false),
        }
    }

    fn rt(&self) -> Result<TelegramRuntime, String> {
        self.runtime
            .lock()
            .expect("telegram module lock")
            .clone()
            .ok_or_else(|| "telegram is not ready".to_string())
    }

    #[cfg(windows)]
    fn worker_host(&self) -> Option<Arc<worker_host::WorkerHost>> {
        self.worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_ui_open(&self, open: bool) {
        #[cfg(windows)]
        if let Some(host) = self.worker_host() {
            host.set_ui_open(open, configured_tdlib_ready());
        }
        #[cfg(not(windows))]
        let _ = open;
    }

    fn cached_chats_snapshot(&self) -> Vec<TelegramChat> {
        wait_for_cache_restore(Duration::from_secs(2));
        let Ok(rt) = self.rt() else {
            return Vec::new();
        };
        let g = rt.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.chats.is_empty() {
            return Vec::new();
        }
        g.sorted_snapshot(&g.chats)
    }

    fn cached_folders_snapshot(&self) -> TelegramFoldersSnapshot {
        wait_for_cache_restore(Duration::from_secs(2));
        let Ok(rt) = self.rt() else {
            return TelegramFoldersSnapshot::default();
        };
        let snap = rt.inner.lock().unwrap_or_else(|e| e.into_inner()).folders_snapshot();
        snap
    }
}

pub static TELEGRAM_DEPENDENCIES: &[unidtk_api::manifest::ModuleDependency] = &[
    unidtk_api::manifest::ModuleDependency {
        id: "telegram:tdjson",
        description: "TDLib native JSON FFI library with crypto companions",
        severity: unidtk_api::manifest::DependencySeverity::Mandatory,
        kind: unidtk_api::manifest::DependencyKind::DynamicLibrary {
            file_name: "tdjson.dll",
            companions: &["libcrypto-3-x64.dll", "libssl-3-x64.dll", "z.dll"],
            min_bytes: 20_000_000,
        },
    },
];

pub fn create_module() -> Box<dyn unidtk_api::Module> {
    Box::new(TelegramModule::new())
}

/// `telegram_status` on Android: a valid, honest disconnected snapshot in the
/// same shape as [`TelegramStatus`] (camelCase), while TDLib (arm64) waits for
/// Stage 5 of the Android plan.
#[cfg(not(windows))]
fn telegram_android_status() -> serde_json::Value {
    json!({
        "mode": "unavailable",
        "authorized": false,
        "authState": "unavailable",
        "authHint": TELEGRAM_STAGE5_STATUS_MESSAGE,
        "activeAccountId": "",
        "accounts": [],
        "connectionState": "unavailable",
        "message": TELEGRAM_STAGE5_STATUS_MESSAGE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_file(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("telegram_legacy_{tag}_{}.json", std::process::id()));
        std::fs::write(&path, "{}").unwrap();
        path
    }

    #[test]
    fn composer_access_uses_channel_role_not_group_defaults() {
        let channel = json!({"type":{"@type":"chatTypeSupergroup","is_channel":true}});
        let viewer = json!({"status":{"@type":"chatMemberStatusMember"}});
        assert_eq!(chat_composer_access(&channel,&viewer).can_post,Some(false));
        let admin = json!({"status":{"@type":"chatMemberStatusAdministrator","rights":{"can_post_messages":false,"can_edit_messages":true}}});
        assert_eq!(chat_composer_access(&channel,&admin),TelegramComposerAccess{can_post:Some(false),can_edit_existing:Some(true)});
        let admin_unknown = json!({"status":{"@type":"chatMemberStatusAdministrator","rights":{}}});
        assert_eq!(chat_composer_access(&channel,&admin_unknown),TelegramComposerAccess::default());
        let creator = json!({"status":{"@type":"chatMemberStatusCreator","is_member":true}});
        assert_eq!(chat_composer_access(&channel,&creator).can_post,Some(true));
    }

    #[test]
    fn missing_permissions_or_group_admin_never_false_positive_read_only() {
        let basic = json!({"type":{"@type":"chatTypeBasicGroup"}});
        let member = json!({"status":{"@type":"chatMemberStatusMember"}});
        assert_eq!(chat_composer_access(&basic,&member),TelegramComposerAccess::default());
        let basic_locked = json!({"type":{"@type":"chatTypeBasicGroup"},"permissions":{
            "can_send_basic_messages":false,"can_send_photos":false,"can_send_documents":false,"can_send_other_messages":false}});
        assert_eq!(chat_composer_access(&basic_locked,&member),TelegramComposerAccess{can_post:Some(false),can_edit_existing:None});
        let admin = json!({"status":{"@type":"chatMemberStatusAdministrator"}});
        assert_eq!(chat_composer_access(&basic_locked,&admin),TelegramComposerAccess::default());
        let partial = json!({"status":{"@type":"chatMemberStatusRestricted","permissions":{"can_send_basic_messages":false}}});
        assert_eq!(chat_composer_access(&basic_locked,&partial),TelegramComposerAccess::default());
        let supergroup = json!({"type":{"@type":"chatTypeSupergroup","is_channel":false}});
        let guest = json!({"join_to_send_messages":false,"status":{"@type":"chatMemberStatusLeft"}});
        assert_eq!(chat_composer_access(&supergroup,&guest),TelegramComposerAccess::default());
    }

    #[test]
    fn history_page_excludes_cursor_newer_and_duplicate_ids() {
        let messages = ["110", "9", "100", "9", "20", "", "0", "-1", "99"]
            .map(|id| {
                let mut message = msg("", "", "", None, None);
                message.id = id.into();
                message
            });
        let page = strictly_older_messages(messages.to_vec(), 100);
        assert_eq!(page.iter().map(|message| message.id.as_str()).collect::<Vec<_>>(), ["9", "20", "99"]);
    }

    #[test]
    fn history_errors_are_not_reported_as_empty_chats() {
        let offline = Some("TDLib request timed out".to_string());
        assert_eq!(history_or_error(Vec::new(), offline).unwrap_err(), "TDLib request timed out");
        assert!(history_or_error(Vec::new(), None).unwrap().is_empty());
    }

    #[test]
    fn collect_history_pages_keeps_paging_past_single_message_warmup() {
        let mk = |id: i64| {
            let mut m = msg("alice", "hi", "1700000000", None, None);
            m.id = id.to_string();
            m
        };
        let mut seen_cursors = Vec::new();
        let (rows, err) = collect_history_pages(vec![mk(500)], 5, 4, |cursor| {
            seen_cursors.push(cursor);
            match cursor {
                500 => Ok(vec![mk(400), mk(450)]),
                400 => Ok(vec![mk(200), mk(300), mk(350)]),
                _ => Ok(Vec::new()),
            }
        });
        assert!(err.is_none());
        assert_eq!(seen_cursors, vec![500, 400]);
        assert_eq!(
            rows.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["200", "300", "350", "400", "450", "500"]
        );

        // Non-advancing page stops cleanly without looping forever.
        let mut rounds = 0usize;
        let (rows2, _) = collect_history_pages(vec![mk(10)], 30, 4, |cursor| {
            rounds += 1;
            assert_eq!(cursor, 10);
            Ok(vec![mk(10)])
        });
        assert_eq!(rounds, 1);
        assert_eq!(rows2.len(), 1);
    }

    #[test]
    fn build_attachment_content_uses_tdlib_1867_nested_wrappers_and_webp_as_document() {
        let (doc, doc_kind) = build_attachment_content(r"C:\tmp\setup.exe", "Build **v2**");
        assert_eq!(doc_kind, "document");
        assert_eq!(doc["@type"], "inputMessageDocument");
        assert_eq!(doc["document"]["@type"], "inputDocument");
        assert_eq!(doc["document"]["document"]["@type"], "inputFileLocal");
        assert_eq!(doc["document"]["document"]["path"], r"C:\tmp\setup.exe");
        assert_eq!(doc["caption"]["text"], "Build v2");
        assert_eq!(doc["caption"]["entities"][0]["type"]["@type"], "textEntityTypeBold");

        let (webp, webp_kind) = build_attachment_content(r"C:\tmp\sticker.WEBP", "");
        assert_eq!(webp_kind, "document");
        assert_eq!(webp["@type"], "inputMessageDocument");
        assert_eq!(webp["document"]["@type"], "inputDocument");
        assert_eq!(webp["document"]["document"]["@type"], "inputFileLocal");

        let (photo, photo_kind) = build_attachment_content(r"C:\tmp\shot.PNG", "look");
        assert_eq!(photo_kind, "photo");
        assert_eq!(photo["@type"], "inputMessagePhoto");
        assert_eq!(photo["photo"]["@type"], "inputPhoto");
        assert_eq!(photo["photo"]["photo"]["@type"], "inputFileLocal");
        assert_eq!(photo["photo"]["photo"]["path"], r"C:\tmp\shot.PNG");

        let (anim, anim_kind) = build_attachment_content(r"C:\tmp\cat.gif", "");
        assert_eq!(anim_kind, "animation");
        assert_eq!(anim["@type"], "inputMessageAnimation");
        assert_eq!(anim["animation"]["@type"], "inputAnimation");
        assert_eq!(anim["animation"]["animation"]["@type"], "inputFileLocal");
    }

    #[test]
    fn a_delete_request_without_revoke_is_not_for_everyone() {
        let messages: TelegramDeleteMessagesRequest =
            serde_json::from_str(r#"{"chatId":"1","messageIds":["2"]}"#).unwrap();
        assert!(!messages.revoke);
        let history: TelegramDeleteChatHistoryRequest =
            serde_json::from_str(r#"{"chatId":"1","removeFromChatList":true}"#).unwrap();
        assert!(!history.revoke);
        let asked: TelegramDeleteMessagesRequest =
            serde_json::from_str(r#"{"chatId":"1","messageIds":["2"],"revoke":true}"#).unwrap();
        assert!(asked.revoke);
    }

    #[test]
    fn only_error_code_404_means_no_pinned_message() {
        assert!(is_no_pinned_message_error("404: Message not found"));
        assert!(!is_no_pinned_message_error("400: Chat not found"));
        assert!(!is_no_pinned_message_error("1404: something"));
        assert!(!is_no_pinned_message_error("request timed out"));
    }

    #[test]
    fn pinned_page_size_is_always_bounded() {
        assert_eq!(MAX_PINNED_MESSAGES, 500);
        assert_eq!(clamp_pinned_limit(None), MAX_PINNED_MESSAGES);
        assert_eq!(clamp_pinned_limit(Some(0)), MAX_PINNED_MESSAGES);
        assert_eq!(clamp_pinned_limit(Some(3)), 3);
        assert_eq!(clamp_pinned_limit(Some(500)), MAX_PINNED_MESSAGES);
        assert_eq!(clamp_pinned_limit(Some(501)), MAX_PINNED_MESSAGES);
        assert_eq!(clamp_pinned_limit(Some(u32::MAX)), MAX_PINNED_MESSAGES);
    }

    #[test]
    fn pinned_pagination_continues_past_empty_pages_and_stops_on_stale_cursors() {
        // TDLib quirk: an empty page with a nonzero next cursor must NOT stop
        // the walk — old pins live further back in the history.
        let empty_page = json!({"@type":"foundChatMessages","messages":[],"next_from_message_id":500});
        assert_eq!(next_pinned_cursor(&empty_page, 0), Some(500));
        // Integer and string cursors both parse.
        let str_page = json!({"messages":[],"next_from_message_id":"700"});
        assert_eq!(next_pinned_cursor(&str_page, 500), Some(700));
        // Zero cursor: no more results.
        let last_page = json!({"messages":[],"next_from_message_id":0});
        assert_eq!(next_pinned_cursor(&last_page, 700), None);
        // Non-advancing cursor: stop instead of looping forever.
        let stale = json!({"messages":[],"next_from_message_id":700});
        assert_eq!(next_pinned_cursor(&stale, 700), None);
        // Missing cursor field means stop.
        assert_eq!(next_pinned_cursor(&json!({"messages":[]}), 100), None);
    }

    #[test]
    fn meta_full_extra_round_trips_kind_and_group_id() {
        let extra = meta_full_extra(EXTRA_META_KIND_SUPER, 42);
        let (kind, id) = decode_meta_full_extra(&json!({"@extra": extra})).unwrap();
        assert_eq!(kind, EXTRA_META_KIND_SUPER);
        assert_eq!(id, 42);
        let basic = meta_full_extra(EXTRA_META_KIND_BASIC, 7);
        assert_eq!(decode_meta_full_extra(&json!({"@extra": basic})), Some((EXTRA_META_KIND_BASIC, 7)));
        // Ordinary waiter extras and missing extras are not metadata tags.
        assert!(decode_meta_full_extra(&json!({"@extra": 5})).is_none());
        assert!(decode_meta_full_extra(&json!({"@extra": EXTRA_MY_USER})).is_none());
        assert!(decode_meta_full_extra(&json!({})).is_none());
    }

    #[test]
    fn group_updates_refresh_member_and_online_counts() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        let mut bg_chat = TelegramChat::default();
        bg_chat.id = "-100".into();
        bg_chat.kind = "group".into();
        inner.chats.insert("-100".into(), bg_chat);
        inner.chat_basic_group_ids.insert("-100".into(), 7);
        inner.basic_group_chats.insert(7, "-100".into());

        let mut sg_chat = TelegramChat::default();
        sg_chat.id = "-200".into();
        sg_chat.kind = "supergroup".into();
        inner.chats.insert("-200".into(), sg_chat);
        inner.chat_supergroup_ids.insert("-200".into(), 42);
        inner.supergroup_chats.insert(42, "-200".into());

        inner.handle_update(json!({"@type":"updateBasicGroup","basic_group":{"id":7,"member_count":123}}));
        assert_eq!(inner.basic_group_members.get(&7), Some(&123));
        assert_eq!(inner.chats["-100"].member_count, Some(123));

        inner.handle_update(json!({"@type":"updateSupergroup","supergroup":{"id":42,"is_forum":true,"member_count":456}}));
        assert_eq!(inner.supergroup_members.get(&42), Some(&456));
        assert_eq!(inner.chats["-200"].member_count, Some(456));
        assert_eq!(inner.chats["-200"].is_forum, Some(true));

        inner.handle_update(json!({"@type":"updateSupergroupFullInfo","supergroup_id":42,
            "supergroup_full_info":{"member_count":789}}));
        assert_eq!(inner.supergroup_members.get(&42), Some(&789));
        assert_eq!(inner.chats["-200"].member_count, Some(789));

        inner.handle_update(json!({"@type":"updateChatOnlineMemberCount","chat_id":-200,"online_member_count":17}));
        assert_eq!(inner.chat_online_counts.get("-200"), Some(&17));
        assert_eq!(inner.chats["-200"].online_member_count, Some(17));

        // Direct fire-and-forget replies (no @extra waiter) are handled too.
        inner.handle_update(json!({"@type":"basicGroup","id":7,"member_count":130}));
        assert_eq!(inner.chats["-100"].member_count, Some(130));
        inner.handle_update(json!({"@type":"supergroup","id":42,"member_count":900}));
        assert_eq!(inner.chats["-200"].member_count, Some(900));

        // A direct full-info reply is attributed via the tagged @extra.
        let extra = meta_full_extra(EXTRA_META_KIND_SUPER, 42);
        inner.handle_update(json!({"@type":"supergroupFullInfo","@extra":extra,"member_count":950}));
        assert_eq!(inner.chats["-200"].member_count, Some(950));
    }

    #[test]
    fn basic_group_full_info_member_list_is_only_a_fallback_count() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        let mut chat = TelegramChat::default();
        chat.id = "-100".into();
        inner.chats.insert("-100".into(), chat);
        inner.chat_basic_group_ids.insert("-100".into(), 7);
        inner.basic_group_chats.insert(7, "-100".into());

        inner.handle_update(json!({"@type":"updateBasicGroupFullInfo","basic_group_id":7,
            "basic_group_full_info":{"members":[{},{},{}]}}));
        assert_eq!(inner.basic_group_members.get(&7), Some(&3));
        assert_eq!(inner.chats["-100"].member_count, Some(3));

        // An explicit count wins; later full-info updates must not shrink it.
        inner.handle_update(json!({"@type":"updateBasicGroup","basic_group":{"id":7,"member_count":55}}));
        inner.handle_update(json!({"@type":"updateBasicGroupFullInfo","basic_group_id":7,
            "basic_group_full_info":{"members":[{}]}}));
        assert_eq!(inner.chats["-100"].member_count, Some(55));

        // Empty members array proves nothing.
        let mut inner2 = TelegramInner::mock_with_config(&TelegramConfig::default());
        inner2.handle_update(json!({"@type":"updateBasicGroupFullInfo","basic_group_id":9,
            "basic_group_full_info":{"members":[]}}));
        assert!(inner2.basic_group_members.get(&9).is_none());
    }

    #[test]
    fn user_status_updates_reach_private_chats() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        let mut chat = TelegramChat::default();
        chat.id = "5".into();
        chat.kind = "private".into();
        chat.user_id = Some("99".into());
        inner.chats.insert("5".into(), chat);

        inner.handle_update(json!({"@type":"updateUserStatus","user_id":99,
            "status":{"@type":"userStatusOnline"}}));
        assert_eq!(inner.user_statuses.get(&99).map(String::as_str), Some("online"));
        assert_eq!(inner.chats["5"].status.as_deref(), Some("online"));

        inner.handle_update(json!({"@type":"updateUserStatus","user_id":99,
            "status":{"@type":"userStatusOffline","was_online":1700000000}}));
        assert_eq!(inner.chats["5"].status.as_deref(), Some("was_online:1700000000"));

        // A direct getUser reply refreshes the chat status through cache_user.
        inner.handle_update(json!({"@type":"user","id":99,"first_name":"A",
            "status":{"@type":"userStatusRecently"}}));
        assert_eq!(inner.chats["5"].status.as_deref(), Some("recently"));
    }

    #[test]
    fn chat_snapshots_are_enriched_from_metadata_maps() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        let mut chat = TelegramChat::default();
        chat.id = "-100".into();
        inner.chats.insert("-100".into(), chat);
        inner.chat_basic_group_ids.insert("-100".into(), 7);
        inner.basic_group_members.insert(7, 321);
        inner.chat_online_counts.insert("-100".into(), 12);

        let snap = inner.sorted_snapshot(&inner.chats);
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].member_count, Some(321));
        assert_eq!(snap[0].online_member_count, Some(12));
    }

    #[test]
    fn new_chat_records_group_ids_and_enriches_member_count() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        inner.basic_group_members.insert(7, 88);
        inner.handle_update(json!({"@type":"updateNewChat","chat":{
            "id":-100,"title":"G","type":{"@type":"chatTypeBasicGroup","basic_group_id":7},
            "positions":[],"unread_count":0}}));
        assert_eq!(inner.chat_basic_group_ids.get("-100"), Some(&7));
        assert_eq!(inner.basic_group_chats.get(&7).map(String::as_str), Some("-100"));
        assert_eq!(inner.chats["-100"].member_count, Some(88));

        inner.handle_update(json!({"@type":"updateNewChat","chat":{
            "id":-200,"title":"S","type":{"@type":"chatTypeSupergroup","supergroup_id":42,"is_channel":true},
            "positions":[],"unread_count":0}}));
        assert_eq!(inner.chat_supergroup_ids.get("-200"), Some(&42));
        assert_eq!(inner.supergroup_chats.get(&42).map(String::as_str), Some("-200"));
    }

    #[test]
    fn quote_payload_preserves_utf16_position_and_legacy_replies() {
        let reply = input_message_reply(Some("123"), Some("🧪 example"), Some(17)).unwrap();
        assert_eq!(reply["message_id"], 123);
        assert_eq!(reply["quote"]["position"], 17);
        assert_eq!(reply["quote"]["text"]["text"], "🧪 example");
        assert!(input_message_reply(Some("123"), Some("\0hidden"), Some(0)).unwrap().get("quote").is_none());
        assert!(input_message_reply(Some("123"), None, None).unwrap().get("quote").is_none());
        assert!(input_message_reply(None, Some("abc"), Some(0)).is_none());
    }

    #[test]
    fn forum_topics_carries_offsets_and_stops_on_stale_or_empty_pages() {
        let first = json!({"@type":"forumTopics","topics":[{"info":{"forum_topic_id":12}}],
            "next_offset_date":1700100000,"next_offset_message_id":"123456789012","next_offset_forum_topic_id":12});
        let page = forum_topics_page(first.clone(), None).unwrap();
        let cursor = serde_json::from_value::<ForumTopicsCursor>(page["nextCursor"].clone()).unwrap();
        let req = forum_topics_request(-100123, "test", Some(cursor));
        assert_eq!(req["offset_date"], 1700100000);
        assert_eq!(req["offset_message_id"], 123456789012i64);
        assert_eq!(req["offset_forum_topic_id"], 12);
        assert_eq!(req["query"], "test");
        assert!(forum_topics_page(first.clone(), Some(cursor)).unwrap()["nextCursor"].is_null());
        let mut empty = first;
        empty["topics"] = json!([]);
        assert!(forum_topics_page(empty, None).unwrap()["nextCursor"].is_null());
        assert!(forum_topics_page(json!({"@type":"error","topics":[]}), None).is_err());
    }

    #[test]
    fn forum_updates_use_typed_id_before_sidebar_metadata_arrives() {
        let forum = json!({"topic_id":{"@type":"messageTopicForum","forum_topic_id":42}});
        let other = json!({"topic_id":{"@type":"messageTopicDirectMessages","forum_topic_id":42},"message_thread_id":42});
        assert_eq!(forum_thread_for_update(&forum, None), Some(42));
        assert_eq!(forum_thread_for_update(&other, None), None);
        assert_eq!(forum_thread_for_update(&json!({"message_thread_id":42}), None), None);
    }

    #[test]
    fn community_full_updates_read_only_explicit_peer_ids() {
        let event = json!({"@type":"updateCommunityFullInfo","community_id":"42",
            "community_full_info":{"chats":[{"@type":"communityChat","chat_id":"-10051","title":"different"},
                {"chat_id":-10051},{"chat_id":0},{"title":"same name"},
                {"chat_id":-10052,"is_hidden":true},{"chat_id":-10053,"can_view_history":false}]}});
        assert_eq!(group_full_links(&json!({"community_id":42,"linked_chat_id":"-10051","direct_messages_chat_id":-10056})), (Some(42), Some(-10051)));
        assert_eq!(community_full_update(&event), Some((42, vec![-10051])));
        assert!(community_full_update(&json!({"community_id":42,"community_full_info":{"title":"fake"}})).is_none());
    }

    #[test]
    fn forum_capability_is_not_cleared_by_the_view_as_messages_setting() {
        let parsed = parse_chat(&json!({
            "id":-10042,"type":{"@type":"chatTypeSupergroup","supergroup_id":42,"is_forum":true},
            "view_as_topics":false,"title":"Fixture"}));
        assert_eq!(parsed.is_forum, Some(true));
        assert_eq!(parsed.kind, "supergroup");
    }

    #[test]
    fn the_my_user_marker_is_outside_the_request_counter() {
        // The counter starts at 1; the marker used to be 1001 and collided after 1000 requests.
        assert!(EXTRA_MY_USER > 1_000_000_000);
        assert!(EXTRA_MY_USER < (1u64 << 53), "must survive a JSON number round trip");
    }

    #[test]
    fn legacy_config_survives_a_failed_database_write() {
        let path = legacy_file("failed");
        migrate_legacy_config(&path, true, &TelegramConfig::default(), |_| Err("disk full".into()));
        assert!(path.exists(), "the only copy must stay when the database write fails");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_config_is_removed_after_a_successful_database_write() {
        let path = legacy_file("saved");
        migrate_legacy_config(&path, true, &TelegramConfig::default(), |_| Ok(()));
        assert!(!path.exists());
    }

    #[test]
    fn legacy_config_is_the_store_when_there_is_no_database() {
        let path = legacy_file("nodb");
        migrate_legacy_config(&path, false, &TelegramConfig::default(), |_| panic!("must not save"));
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn proxy_mode_defaults_to_none_and_migrates_legacy_managed_modes() {
        assert_eq!(normalize_proxy_type(None), "none");
        assert_eq!(normalize_proxy_type(Some("")), "none");
        assert_eq!(normalize_proxy_type(Some("byedpi")), "none");
        assert_eq!(normalize_proxy_type(Some("ByeDPI")), "none");
        assert_eq!(normalize_proxy_type(Some("vless")), "none");
        assert_eq!(normalize_proxy_type(Some("VLESS")), "none");
        assert_eq!(normalize_proxy_type(Some("none")), "none");
        assert_eq!(normalize_proxy_type(Some("socks")), "socks5");
        assert_eq!(normalize_proxy_type(Some("socks5")), "socks5");
        assert_eq!(normalize_proxy_type(Some("http")), "http");

        let legacy_byedpi = with_config_defaults(TelegramConfig {
            proxy_type: Some("byedpi".into()),
            ..TelegramConfig::default()
        });
        assert_eq!(legacy_byedpi.proxy_type.as_deref(), Some("none"));

        let legacy_vless = with_config_defaults(TelegramConfig {
            proxy_type: Some("vless".into()),
            ..TelegramConfig::default()
        });
        assert_eq!(legacy_vless.proxy_type.as_deref(), Some("none"));

        let manual = with_config_defaults(TelegramConfig {
            proxy_type: Some("socks5".into()),
            ..TelegramConfig::default()
        });
        assert_eq!(manual.proxy_type.as_deref(), Some("socks5"));
    }

    #[test]
    fn add_proxy_request_uses_modern_nested_schema() {
        // Regression guard: the legacy flat shape (`server`/`port`/`type` at the
        // top level) is rejected by TDLib with `400 Proxy must be non-empty`.
        let request = add_proxy_request("127.0.0.1", 1080, socks5_proxy_type("", ""), true);
        assert_eq!(request["@type"], "addProxy");
        assert_eq!(request["enable"], true);
        assert_eq!(request["comment"], "");
        assert_eq!(request["proxy"]["@type"], "proxy");
        assert_eq!(request["proxy"]["server"], "127.0.0.1");
        assert_eq!(request["proxy"]["port"], 1080);
        assert_eq!(request["proxy"]["type"]["@type"], "proxyTypeSocks5");
        assert_eq!(request["proxy"]["type"]["username"], "");
        assert!(request.get("server").is_none(), "flat legacy shape must not return");
        assert!(request.get("port").is_none(), "flat legacy shape must not return");
        assert!(request.get("type").is_none(), "flat legacy shape must not return");

        let http = add_proxy_request("10.0.0.5", 8080, http_proxy_type("u", "p"), false);
        assert_eq!(http["proxy"]["type"]["@type"], "proxyTypeHttp");
        assert_eq!(http["proxy"]["type"]["http_only"], false);
        assert_eq!(http["proxy"]["type"]["username"], "u");
        assert_eq!(http["enable"], false);
    }

    #[test]
    fn connection_states_are_normalized() {
        // TDLib reports PascalCase names after the `connectionState` prefix;
        // comparing them against `online`/`connecting`/`waitingForNetwork` kept
        // the stuck-connection heal dead.
        assert_eq!(normalize_connection_state("Ready"), "ready");
        assert_eq!(
            normalize_connection_state("connectionStateConnecting"),
            "connecting"
        );
        assert_eq!(
            normalize_connection_state("ConnectingToProxy"),
            "connecting_to_proxy"
        );
        assert_eq!(normalize_connection_state("Updating"), "updating");
        assert_eq!(
            normalize_connection_state("WaitingForNetwork"),
            "waiting_for_network"
        );
        assert_eq!(normalize_connection_state("online"), "ready");
        assert_eq!(normalize_connection_state("???"), "unknown");
    }

    #[test]
    fn added_proxy_reply_yields_id_and_endpoint_key() {
        let reply = json!({
            "@type": "addedProxy",
            "id": 2,
            "is_enabled": true,
            "comment": "",
            "proxy": {
                "@type": "proxy",
                "server": "127.0.0.1",
                "port": 1080,
                "type": {"@type": "proxyTypeSocks5", "username": "", "password": ""}
            }
        });
        let (id, key) = parse_added_proxy(&reply).expect("addedProxy must parse");
        assert_eq!(id, 2);
        // Must equal the key built by apply_proxy_config for manual socks5,
        // otherwise `enableProxy(id)` would never be chosen over `addProxy`.
        assert_eq!(key, proxy_endpoint_key("socks5", "", "127.0.0.1", 1080));
        assert_eq!(key, "socks5://@127.0.0.1:1080");
    }

    #[test]
    fn auth_wait_state_detection_matches_interactive_prompts() {
        assert!(is_waiting_user_auth("WaitCode"));
        assert!(!is_waiting_user_auth("starting"));
    }

    #[test]
    fn cached_chats_snapshot_round_trips_and_defaults_missing_fields() {
        let sample = TelegramChat {
            id: "123".into(),
            title: "Test Chat".into(),
            initials: "TC".into(),
            favorite: true,
            order: 99,
            unread: 2,
            kind: "private".into(),
            preview: "Hello".into(),
            time: "1700000000".into(),
            muted: false,
            photo_file_id: Some(7),
            photo_path: None,
            last_message_id: Some("42".into()),
            user_id: Some("123".into()),
            status: None,
            is_forum: None,
            member_count: None,
            online_member_count: None,
            linked_community_id: None,
            has_subchats: None,
            pinned_message_id: None,
            last_read_outbox_message_id: None,
            last_read_inbox_message_id: None,
            has_protected_content: false,
            is_marked_unread: false,
        };
        let snap = CachedChatsSnapshot {
            account_id: "default".into(),
            chats: vec![sample],
        };
        let bytes = serde_json::to_vec(&snap).unwrap();
        let decoded: CachedChatsSnapshot = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.account_id, "default");
        assert_eq!(decoded.chats.len(), 1);
        assert_eq!(decoded.chats[0].title, "Test Chat");
        assert_eq!(decoded.chats[0].photo_file_id, Some(7));
    }

    #[test]
    fn prune_unconfirmed_cached_chats_removes_stale_foreign_entries_but_keeps_live_ones() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        let mk = |id: &str, title: &str| TelegramChat {
            id: id.into(),
            title: title.into(),
            initials: "T".into(),
            favorite: false,
            order: 10,
            unread: 0,
            kind: "private".into(),
            preview: String::new(),
            time: String::new(),
            muted: false,
            photo_file_id: None,
            photo_path: None,
            last_message_id: None,
            user_id: None,
            status: None,
            is_forum: None,
            member_count: None,
            online_member_count: None,
            linked_community_id: None,
            has_subchats: None,
            pinned_message_id: None,
            last_read_outbox_message_id: None,
            last_read_inbox_message_id: None,
            has_protected_content: false,
            is_marked_unread: false,
        };
        inner.chats.insert("101".into(), mk("101", "Live Chat"));
        inner.chats.insert("202".into(), mk("202", "Foreign Cached Chat"));
        inner.chat_titles_by_id.insert(101, "Live Chat".into());
        inner.chat_titles_by_id.insert(202, "Foreign Cached Chat".into());
        inner.cached_only_ids.insert("202".into());
        inner.chats_cache_dirty = false;

        let removed = prune_unconfirmed_cached_chats(&mut inner);
        assert_eq!(removed, 1);
        assert!(inner.cached_only_ids.is_empty());
        assert!(inner.chats.contains_key("101"));
        assert!(!inner.chats.contains_key("202"));
        assert!(!inner.chat_titles_by_id.contains_key(&202));
        assert!(inner.chats_cache_dirty);
    }

    #[test]
    fn parse_chat_folders_update_handles_modern_and_legacy_shapes() {
        let payload = json!({
            "@type": "updateChatFolders",
            "main_chat_list_position": 1,
            "chat_folders": [
                {
                    "id": 2,
                    "name": { "@type": "chatFolderName", "text": { "@type": "formattedText", "text": "Работа" } },
                    "icon": { "@type": "chatFolderIcon", "name": "Custom" }
                },
                {
                    "id": 5,
                    "title": "Учеба"
                },
                {
                    "id": 0,
                    "title": "Invalid"
                }
            ]
        });
        let snap = parse_chat_folders_update(&payload);
        assert_eq!(snap.main_chat_list_position, 1);
        assert_eq!(snap.folders.len(), 2);
        assert_eq!(snap.folders[0].id, 2);
        assert_eq!(snap.folders[0].title, "Работа");
        assert_eq!(snap.folders[0].icon.as_deref(), Some("Custom"));
        assert_eq!(snap.folders[1].id, 5);
        assert_eq!(snap.folders[1].title, "Учеба");
        assert_eq!(snap.folders[1].icon, None);
    }

    #[test]
    fn record_single_folder_position_tracks_and_removes_members() {
        let mut inner = TelegramInner::mock_with_config(&TelegramConfig::default());
        inner.record_single_folder_position(
            "100",
            &json!({
                "list": { "@type": "chatListFolder", "chat_folder_id": 7 },
                "order": "500",
                "is_pinned": true
            }),
        );
        assert_eq!(inner.folder_positions[&7].get("100"), Some(&(500, true)));
        inner.record_single_folder_position(
            "100",
            &json!({
                "list": { "@type": "chatListFolder", "chat_folder_id": 7 },
                "order": "0",
                "is_pinned": false
            }),
        );
        assert!(!inner.folder_positions[&7].contains_key("100"));
    }
}

impl unidtk_api::Module for TelegramModule {
    fn id(&self) -> &'static str {
        "telegram"
    }

    fn dependencies(&self) -> &'static [unidtk_api::manifest::ModuleDependency] {
        TELEGRAM_DEPENDENCIES
    }

    /// Telegram starts after VPN so auto-connect TUN is brought up first and
    /// torn down after TDLib exits.
    fn starts_after(&self) -> &'static [&'static str] {
        &["vpn"]
    }

    // On non-Windows the Stage-5 early return makes the Windows-only init
    // body unreachable by design; the lint is silenced for that cfg only in
    // spirit — on Windows nothing here is unreachable.
    #[cfg_attr(not(windows), allow(unreachable_code))]
    fn init(&self, ctx: unidtk_api::ModuleContext) -> Result<(), String> {
        if ctx.is_diagnostic() {
            self.diagnostic.store(true, Ordering::Release);
            // In diagnostics mode, check the config from the database without starting the C++ TDLib
            let _cfg = load_config_from_db(&*ctx.db());
            return Ok(());
        }
        // Android: TDLib (arm64) is deferred to Stage 5. The module stays
        // inert — no runtime, no worker, no TDLib load attempts — and
        // `dispatch` answers the honest Stage-5 snapshot and refusals.
        #[cfg(not(windows))]
        {
            unidtk_api::log(
                "telegram: TDLib (arm64) on Android is scheduled for Stage 5 — module inert",
            );
            return Ok(());
        }

        let _ = TELEGRAM_DB.set(ctx.db());
        // Read config ONCE for migration, runtime init, and readiness check.
        // If a stored DB row still references a removed managed proxy mode
        // (`byedpi`/`vless`), persist the normalized `none` choice once.
        let had_legacy_proxy = ctx
            .db()
            .kv_get("config")
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<TelegramConfig>(&bytes).ok())
            .and_then(|raw| raw.proxy_type)
            .map(|p| matches!(p.trim().to_ascii_lowercase().as_str(), "byedpi" | "vless"))
            .unwrap_or(false);
        let config = load_config();
        if had_legacy_proxy {
            let _ = save_raw_config(&config);
        }
        // Before the switched-off gate, so a disabled module's setting moves too.
        // The parent process already owns declared settings; the lazy worker process runs without them.
        #[cfg(windows)]
        let in_worker = worker_host::IN_WORKER_PROCESS.load(Ordering::Acquire);
        #[cfg(not(windows))]
        let in_worker = false;
        if !in_worker {
            match ctx.settings() {
                Ok(declared) => {
                    migrate_settings(declared.as_ref(), &config);
                    let _ = DECLARED.set(declared);
                }
                Err(error) => unidtk_api::log(error),
            }
        }
        let runtime = TelegramRuntime::from_config(&config);
        let ready = is_config_tdlib_ready(&config);
        if !ctx.enabled() {
            mark_cache_restored();
            unidtk_api::log("telegram: disabled — TDLib runtime kept inert");
        } else {
            #[cfg(windows)]
            let lazy_exe = (!worker_host::IN_WORKER_PROCESS.load(Ordering::Acquire))
                .then(worker_host::resolve_worker_exe)
                .flatten();
            #[cfg(not(windows))]
            let lazy_exe: Option<std::path::PathBuf> = None;

            #[cfg(windows)]
            if let Some(worker_exe) = lazy_exe {
                {
                    let mut g = runtime.inner.lock().unwrap();
                    let phase = if ready { "sleeping" } else { "mock" };
                    g.mode = if ready { "lazy" } else { "mock" }.into();
                    g.auth_state = phase.into();
                    g.connection_state = phase.into();
                }
                let host = worker_host::WorkerHost::new(
                    worker_exe,
                    ctx.db(),
                    Arc::clone(&runtime.inner),
                );
                *self.worker.lock().expect("telegram worker lock") = Some(host);
                restore_cached_chats_async(Arc::clone(&runtime.inner));
                unidtk_api::log(
                    "telegram: lazy out-of-process worker armed (tdjson deferred until panel opens)",
                );
            } else {
                restore_cached_chats_async(Arc::clone(&runtime.inner));
                if ready {
                    prestart_tdlib_async(Arc::clone(&runtime.inner));
                }
            }
            #[cfg(not(windows))]
            {
                let _ = lazy_exe;
                restore_cached_chats_async(Arc::clone(&runtime.inner));
                if ready {
                    prestart_tdlib_async(Arc::clone(&runtime.inner));
                }
            }
        }
        *self.runtime.lock().expect("telegram module lock") = Some(runtime);
        Ok(())
    }

    fn begin_shutdown(&self) {
        if self.diagnostic.load(Ordering::Acquire) {
            return;
        }
        #[cfg(windows)]
        if let Some(host) = self.worker_host() {
            host.shutdown(Duration::from_millis(600));
            return;
        }
        begin_shutdown();
    }

    fn shutdown(&self, budget: std::time::Duration) -> Result<(), String> {
        if self.diagnostic.load(Ordering::Acquire) {
            return Ok(());
        }
        #[cfg(windows)]
        if let Some(host) = self.worker_host() {
            host.shutdown(budget);
            return Ok(());
        }
        let _ = budget;
        begin_shutdown();
        Ok(())
    }

    fn suspend(&self) -> Result<(), String> {
        if self.diagnostic.load(Ordering::Acquire) {
            return Ok(());
        }
        SUSPENDED.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        if let Some(host) = self.worker_host() {
            host.stop_graceful(Duration::from_secs(2));
            return Ok(());
        }
        if let Some(inner) = TELEGRAM_RUNTIME_INNER.get() {
            let _load_guard = TD_LOAD_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            shutdown_client(inner);
        }
        Ok(())
    }

    /// The runtime stays with the module; in lazy worker mode TDLib remains unloaded until opened.
    fn resume(&self, ctx: unidtk_api::ModuleContext) -> Result<(), String> {
        SUSPENDED.store(false, Ordering::SeqCst);
        #[cfg(windows)]
        if self.worker_host().is_some() {
            return Ok(());
        }
        if ctx.enabled() && configured_tdlib_ready() {
            if let Ok(rt) = self.rt() {
                prestart_tdlib_async(Arc::clone(&rt.inner));
            }
        }
        Ok(())
    }

    fn commands(&self) -> &'static [unidtk_api::commands::CommandSpec] {
        Self::COMMANDS
    }

    fn dispatch(&self, cmd: &str, args: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
        // Android: no TDLib yet (Stage 5). Answer the status snapshot from here
        // and refuse everything else honestly, without touching the machinery.
        #[cfg(not(windows))]
        {
            let _ = args;
            if !Self::COMMANDS.iter().any(|spec| spec.name == cmd) {
                return None;
            }
            if cmd == "telegram_status" {
                return Some(Ok(telegram_android_status()));
            }
            return Some(Err(TELEGRAM_STAGE5_ERROR.into()));
        }
        #[cfg(windows)]
        if let Some(host) = self.worker_host() {
            if !Self::COMMANDS.iter().any(|spec| spec.name == cmd) {
                return None;
            }
            return match cmd {
                "telegram_set_ui_open"
                | "telegram_get_config"
                | "telegram_list_accounts"
                | "telegram_open_file"
                | "telegram_reveal_file" => self.dispatch_command(cmd, args),
                "telegram_send_chat_action" => {
                    if let Some(res) = host.try_call_if_running(cmd, args, Duration::from_secs(3), false) {
                        Some(res)
                    } else {
                        Some(Ok(Value::Null))
                    }
                }
                "telegram_status" => {
                    if let Some(Ok(val)) = host.try_call_if_running(cmd, args, Duration::from_secs(5), false) {
                        Some(Ok(val))
                    } else {
                        Some(serde_json::to_value(host.local_status(None)).map_err(|e| e.to_string()))
                    }
                }
                "telegram_chats" => {
                    if let Some(Ok(val)) = host.try_call_if_running(cmd, args, Duration::from_secs(12), false) {
                        Some(Ok(val))
                    } else {
                        Some(
                            serde_json::to_value(self.cached_chats_snapshot())
                                .map_err(|e| e.to_string()),
                        )
                    }
                }
                "telegram_chats_archive" => {
                    if let Some(Ok(val)) = host.try_call_if_running(cmd, args, Duration::from_secs(12), true) {
                        Some(Ok(val))
                    } else {
                        Some(Ok(json!([])))
                    }
                }
                "telegram_folders" => {
                    if let Some(Ok(val)) = host.try_call_if_running(cmd, args, Duration::from_secs(5), false) {
                        Some(Ok(val))
                    } else {
                        Some(
                            serde_json::to_value(self.cached_folders_snapshot())
                                .map_err(|e| e.to_string()),
                        )
                    }
                }
                "telegram_close_chat" => {
                    host.set_open_chat(false);
                    if let Some(res) = host.try_call_if_running(cmd, args, Duration::from_secs(5), false) {
                        Some(res)
                    } else {
                        Some(Ok(Value::Null))
                    }
                }
                "telegram_save_config" => {
                    if let Some(res) = host.try_call_if_running(cmd, args, Duration::from_secs(10), true) {
                        Some(res)
                    } else {
                        self.dispatch_command(cmd, args)
                    }
                }
                "telegram_get_chat_pinned_messages" => {
                    // Multi-page server walk: up to 25s of search pages plus a
                    // getChatPinnedMessage fallback can outlast the default 30s
                    // RPC timeout, so this command gets a longer leash.
                    Some(host.call_rpc_with_timeout(cmd, args, Duration::from_secs(90)))
                }
                _ => {
                    if cmd == "telegram_open_chat" {
                        host.set_open_chat(true);
                    }
                    Some(host.call_rpc(cmd, args))
                }
            };
        }
        #[cfg(windows)]
        return self.dispatch_command(cmd, args);
    }

    /// The connection state, not a log of transitions.
    fn state_events(&self) -> &'static [&'static str] {
        &["telegram-connection-state"]
    }

    fn settings(&self) -> &'static [SettingSpec] {
        DECLARED_SETTINGS
    }

    /// API id is a number, the hash no whitespace, the proxy choice one of the three, a port in
    /// range, and a proxy host/port only for SOCKS5 and HTTP.
    fn check_setting(&self, key: &str, old: &serde_json::Value, new: serde_json::Value) -> Result<serde_json::Value, String> {
        match key {
            "api_id" => {
                let text = new.as_str().unwrap_or_default().trim();
                if text.is_empty() { return Ok(new); }
                text.parse::<i32>().map_err(|_| "«API ID»: нужно число".to_string())?;
                Ok(json!(text))
            }
            "api_hash" => {
                let text = new.as_str().unwrap_or_default().trim();
                if text.is_empty() { return Ok(new); }
                if !text.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return Err("«API hash»: только буквы и цифры".into());
                }
                Ok(json!(text))
            }
            "proxy_type" => {
                let choice = new.as_str().unwrap_or_default();
                if !matches!(choice, "none" | "socks5" | "http") {
                    return Err("«Прокси»: нет такого варианта".into());
                }
                Ok(new)
            }
            "proxy_port" => {
                let port = new.as_i64().ok_or_else(|| "«Порт прокси»: нужно число".to_string())?;
                if !(1..=65535).contains(&port) { return Err("«Порт прокси»: 1–65535".into()); }
                Ok(new)
            }
            "proxy_host" => {
                let text = new.as_str().unwrap_or_default().trim();
                if text.chars().any(|c| c.is_whitespace()) {
                    return Err("«Хост прокси»: без пробелов".into());
                }
                Ok(json!(text))
            }
            _ => {
                let _ = old;
                Ok(new)
            }
        }
    }

    /// A stored setting is applied to the config at once; TDLib restarts on the next request.
    fn setting_changed(&self, key: &str, _version: u64) {
        let Some(declared) = DECLARED.get() else { return };
        let Ok(stored) = declared.get(key) else { return };
        let mut config = load_config();
        match key {
            "api_id" => config.api_id = stored.value.as_str().unwrap_or_default().to_string(),
            "api_hash" => config.api_hash = stored.value.as_str().unwrap_or_default().to_string(),
            "tdjson_path" => config.tdjson_path = stored.value.as_str().unwrap_or_default().to_string(),
            "proxy_type" => config.proxy_type = Some(stored.value.as_str().unwrap_or_default().to_string()),
            "proxy_host" => config.proxy_host = stored.value.as_str().map(str::to_string).filter(|s| !s.is_empty()),
            "proxy_port" => config.proxy_port = stored.value.as_i64().and_then(|p| u16::try_from(p).ok()),
            _ => return,
        }
        if let Err(error) = save_raw_config(&config) {
            unidtk_api::log(format!("telegram: setting '{key}' not saved: {error}"));
        } else {
            #[cfg(windows)]
            if let Some(host) = self.worker_host() {
                if let Ok(bytes) = serde_json::to_vec(&config) {
                    host.sync_kv("config", Some(&bytes));
                }
            }
        }
    }
}

/// Moves the legacy `telegram_config.json` values into the contract once each (a stored
/// version means the field moved, or the person has set it since).
fn migrate_settings(declared: &dyn ModuleSettings, config: &TelegramConfig) {
    let mut moved = Vec::new();
    let mut move_value = |key: &str, value: serde_json::Value| match declared.get(key) {
        Ok(current) if current.version == 0 => match declared.set(key, value, Some(0)) {
            Ok(_) => moved.push(key.to_string()),
            Err(error) => unidtk_api::log(format!("telegram: {key} not moved into the settings contract: {error}")),
        },
        Ok(_) => {}
        Err(error) => unidtk_api::log(format!("telegram: {key} not moved into the settings contract: {error}")),
    };
    if !config.api_id.trim().is_empty() {
        move_value("api_id", json!(config.api_id));
    }
    if !config.api_hash.trim().is_empty() {
        move_value("api_hash", json!(config.api_hash));
    }
    if !config.tdjson_path.trim().is_empty() {
        move_value("tdjson_path", json!(config.tdjson_path));
    }
    if let Some(kind) = config.proxy_type.as_deref().filter(|kind| matches!(*kind, "none" | "socks5" | "http")) {
        move_value("proxy_type", json!(kind));
    }
    if let Some(host) = config.proxy_host.as_deref().filter(|host| !host.trim().is_empty()) {
        move_value("proxy_host", json!(host));
    }
    if let Some(port) = config.proxy_port {
        move_value("proxy_port", json!(port));
    }
    if !moved.is_empty() {
        unidtk_api::log(format!("telegram: settings moved into the contract: {}", moved.join(", ")));
    }
}

