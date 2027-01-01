//! Reactive state for the native two-pane Telegram widget (`r[modules.vertical-slice]`).

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde_json::Value;
use unidtk_ui::desk::LocalTime;

pub const MAX_MESSAGES: usize = 500;
pub const MAX_DRAFTS: usize = 16;

const MONTHS_SHORT: [&str; 12] = [
    "янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
];

/// Active sidebar chat list tab: "Все", a user's real TDLib folder (`id`), or "Архив".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChatListTab {
    #[default]
    All,
    Folder(i32),
    Archive,
}

/// Real Telegram chat folder synchronized from TDLib `updateChatFolders`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatFolder {
    pub id: i32,
    pub title: String,
    pub icon: Option<String>,
    pub unread: u32,
}

/// Active proxy kind mirrored in the settings pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProxyKind {
    #[default]
    None,
    Socks5,
    Http,
}

impl ProxyKind {
    pub const ALL: [ProxyKind; 3] = [ProxyKind::None, ProxyKind::Socks5, ProxyKind::Http];

    pub fn from_str(raw: Option<&str>) -> Self {
        match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "socks5" | "socks" => ProxyKind::Socks5,
            "http" => ProxyKind::Http,
            _ => ProxyKind::None,
        }
    }

    pub fn as_config_str(self) -> Option<&'static str> {
        match self {
            ProxyKind::None => Some("none"),
            ProxyKind::Socks5 => Some("socks5"),
            ProxyKind::Http => Some("http"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProxyKind::None => "Нет",
            ProxyKind::Socks5 => "SOCKS5",
            ProxyKind::Http => "HTTP",
        }
    }
}

/// In-card confirmation state for destructive actions (`r[desk.no-blocking-dialogs]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    Delete { account: String, chat_id: String, message: String, route: u64, revoke: bool },
    Forward { account: String, chat_id: String, message: String, route: u64, to: String, title: String },
    ClearHistory { chat_id: String, title: String },
    Logout,
}

/// Signed-in account summary returned by `telegram_status`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub phone: Option<String>,
    pub username: Option<String>,
    pub avatar_path: Option<String>,
    pub is_active: bool,
}

/// One reaction counter rendered under a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reaction {
    pub emoji: Option<String>,
    pub path: Option<String>,
    pub count: u32,
    pub chosen: bool,
    pub custom: bool,
    pub custom_id: Option<String>,
}

/// One button inside a TDLib `replyMarkupInlineKeyboard`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineButton {
    pub text: String,
    pub callback_data: Option<String>,
    pub url: Option<String>,
}

/// One forum topic (or linked community subchat) returned by `telegram_get_forum_topics`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForumTopic {
    pub thread_id: i64,
    pub subchat_id: Option<String>,
    pub is_forum: bool,
    pub closed: bool,
    pub pinned: bool,
    pub latest: Option<String>,
    pub name: String,
    pub unread: u32,
    pub preview: String,
}

#[derive(Clone, Debug)]
pub struct TopicReturn {
    account: String,
    parent_chat: String,
    parent_title: String,
    linked_chat: String,
    topics: Vec<ForumTopic>,
    next_cursor: Option<Value>,
    linked_only: bool,
    query: String,
    offset: (f32, f32),
}

/// One member entry returned by `telegram_chat_members` for `@mention` completion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    pub user_id: String,
    pub name: String,
    pub username: String,
}

/// Stored mention range (`UTF-16` offsets built right before `telegram_send_message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMention {
    pub display: String,
    pub user_id: String,
    pub has_username: bool,
}

/// Fast disk cache metrics from `telegram_storage_stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageStats {
    pub files_size: i64,
    pub file_count: i64,
    pub database_size: i64,
}

/// In-panel enlarged preview for images and stickers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lightbox {
    pub path: String,
    pub caption: String,
    pub message_id: String,
}

/// One chat row in the sidebar or search results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chat {
    pub id: String,
    pub title: String,
    pub initials: String,
    pub favorite: bool,
    pub unread: u32,
    pub is_marked_unread: bool,
    pub muted: bool,
    pub kind: String,
    pub photo_path: Option<String>,
    pub preview: String,
    pub time: String,
    pub last_message_id: Option<String>,
    pub user_id: Option<String>,
    pub status: Option<String>,
    pub is_forum: bool,
    pub has_subchats: bool,
    pub member_count: Option<i32>,
    pub online_member_count: Option<i32>,
    pub pinned_id: Option<String>,
    pub last_read_outbox_id: Option<String>,
    pub last_read_inbox_id: Option<String>,
    pub protected: bool,
}

/// One message in the open thread or in-chat search results.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    pub id: String,
    pub from: String,
    pub author_signature: Option<String>,
    pub text: String,
    pub time: String,
    pub outgoing: bool,
    pub can_save: bool,
    pub can_retry: bool,
    pub entities: Option<Vec<Value>>,
    pub reactions: Vec<Reaction>,
    pub reply_to_id: Option<String>,
    pub reply_to_sender: Option<String>,
    pub reply_to_text: Option<String>,
    pub album: Option<String>,
    pub attachment: Option<String>,
    pub attachment_kind: Option<String>,
    pub attachment_file_id: Option<i32>,
    pub attachment_path: Option<String>,
    pub attachment_width: Option<i32>,
    pub attachment_height: Option<i32>,
    pub attachment_duration: Option<i32>,
    pub attachment_size: Option<i64>,
    pub attachment_performer: Option<String>,
    pub attachment_title: Option<String>,
    pub attachment_waveform: Option<String>,
    pub thumbnail_file_id: Option<i32>,
    pub thumbnail_path: Option<String>,
    pub reply_markup: Vec<Vec<InlineButton>>,
    pub pinned: bool,
    pub is_edited: bool,
    pub sending_state: Option<String>,
    pub forward_from: Option<String>,
    pub views: Option<i64>,
}

/// One virtualized item inside the message timeline.
#[derive(Clone, Debug)]
pub enum ThreadItem {
    Day { date: (i32, u32, u32), label: String },
    Message { msg: Message, grouped_with_prev: bool },
    Album(Vec<Message>),
}

impl Message {
    pub fn timeline_row_key(&self) -> String {
        self.album.as_ref().map_or_else(|| self.id.clone(), |album| format!("alb:{album}"))
    }
}

impl ThreadItem {
    pub fn row_key(&self) -> String {
        match self {
            Self::Day { date: (y, m, d), .. } => format!("day:{y}:{m}:{d}"),
            Self::Message { msg, .. } => msg.timeline_row_key(),
            Self::Album(group) => group.first().map_or_else(String::new, Message::timeline_row_key),
        }
    }
}

/// Transient live peer action (`typing`, `uploading_photo`, …).
#[derive(Clone, Debug)]
pub struct ChatActivity {
    pub sender: String,
    pub action: String,
    pub expires_at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DraftKey {
    account: String,
    chat: String,
    thread: Option<i64>,
}

#[derive(Clone, Default)]
pub struct Model {
    pub connection: String,
    pub account: Option<String>,
    pub account_username: Option<String>,
    pub active_account_id: String,
    pub my_user_id: Option<String>,
    pub accounts: Vec<Account>,
    pub authorized: bool,
    pub auth_state: String,
    pub auth_hint: String,
    pub chats: Vec<Chat>,
    pub archived_chats: Vec<Chat>,
    pub server_chats: Vec<Chat>,
    pub folders: Vec<ChatFolder>,
    pub main_chat_list_position: usize,
    pub folder_chats: HashMap<i32, Vec<Chat>>,
    pub active_tab: ChatListTab,
    pub open_chat: Option<String>,
    pub open_title: String,
    pub open_thread_id: Option<i64>,
    pub open_thread_title: Option<String>,
    pub topics: Vec<ForumTopic>,
    pub topic_return: Option<TopicReturn>,
    pub show_topics: bool,
    pub loading_topics: bool,
    pub next_cursor: Option<Value>,
    pub linked_only: bool,
    pub topic_query: String,
    pub topics_error: Option<String>,
    pub first_unread: Option<String>,
    pub messages: Vec<Message>,
    pub detached_history: bool,
    drafts: Vec<(DraftKey, String)>,
    pub loading_chats: bool,
    pub loading_archive: bool,
    pub loading_folder: Option<i32>,
    pub loading_messages: bool,
    pub initial_history_failed: bool,
    pub can_post: Option<bool>,
    pub can_edit_existing: Option<bool>,
    pub loading_older: bool,
    pub searching_chats: bool,
    pub searching_messages: bool,
    pub has_more_older: bool,
    pub error: Option<String>,
    pub show_settings: bool,
    pub show_accounts: bool,
    pub show_in_chat_search: bool,
    pub search_results: Vec<Message>,
    pub search_cursor: usize,
    pub highlighted_msg: Option<String>,
    /// Every pinned message of the open chat or topic, newest first, and which one the pin
    /// bar shows. `pinned` mirrors `pins[pin_index]` so a single pin needs no special case.
    pub pins: Vec<Message>,
    pub pin_index: usize,
    pub pinned: Option<Message>,
    pub reply_to: Option<String>,
    pub reply_quote: Option<(String, usize)>,
    pub editing: Option<String>,
    pub pending_attachment: Option<String>,
    pub pending_mentions: Vec<PendingMention>,
    pub menu_for: Option<String>,
    pub chat_menu_for: Option<String>,
    pub forward_for: Option<String>,
    pub lightbox: Option<Lightbox>,
    pub confirm: Option<ConfirmAction>,
    pub members: Vec<Member>,
    pub mention_query: Option<(usize, String)>,
    pub chat_actions: HashMap<String, ChatActivity>,
    pub revealed_spoilers: HashSet<String>,
    pub downloading_ids: HashSet<i32>,
    pub download_requested: HashSet<i32>,
    pub reply_fetch_requested: HashSet<String>,
    pub mark_read_sent: HashMap<String, String>,
    pub proxy_kind: ProxyKind,
    pub config_loaded: bool,
    pub api_hash_configured: bool,
    pub storage: Option<StorageStats>,
    pub optimizing_storage: bool,
    pub revision: u64,
}

impl Model {
    /// Lightweight snapshot of only the active main-pane state for rendering the inert underlay
    /// during an `open_unfold` transition (`r[motion.clip-morph]`), avoiding cloning the full
    /// sidebar/folder/archive chat lists, drafts, accounts, and member tables on every click.
    pub fn snapshot_main_pane(&self) -> Model {
        let open_chat_record = self
            .open_chat
            .as_deref()
            .and_then(|cid| self.find_chat(cid))
            .cloned()
            .into_iter()
            .collect();
        let messages = if !self.show_settings && !self.show_topics && self.open_chat.is_some() {
            self.messages.clone()
        } else {
            Vec::new()
        };
        let topics = if !self.show_settings && self.show_topics {
            self.topics.clone()
        } else {
            Vec::new()
        };
        Model {
            connection: self.connection.clone(),
            account: self.account.clone(),
            active_account_id: self.active_account_id.clone(),
            my_user_id: self.my_user_id.clone(),
            authorized: self.authorized,
            chats: open_chat_record,
            open_chat: self.open_chat.clone(),
            open_title: self.open_title.clone(),
            open_thread_id: self.open_thread_id,
            open_thread_title: self.open_thread_title.clone(),
            topics,
            topic_return: self.topic_return.clone(),
            show_topics: self.show_topics,
            loading_topics: self.loading_topics,
            next_cursor: self.next_cursor.clone(),
            linked_only: self.linked_only,
            topic_query: self.topic_query.clone(),
            topics_error: self.topics_error.clone(),
            first_unread: self.first_unread.clone(),
            messages,
            detached_history: self.detached_history,
            loading_messages: self.loading_messages,
            initial_history_failed: self.initial_history_failed,
            can_post: self.can_post,
            can_edit_existing: self.can_edit_existing,
            loading_older: self.loading_older,
            has_more_older: self.has_more_older,
            error: self.error.clone(),
            show_settings: self.show_settings,
            show_in_chat_search: self.show_in_chat_search,
            search_cursor: self.search_cursor,
            searching_messages: self.searching_messages,
            highlighted_msg: self.highlighted_msg.clone(),
            pins: self.pins.clone(),
            pin_index: self.pin_index,
            pinned: self.pinned.clone(),
            reply_to: self.reply_to.clone(),
            reply_quote: self.reply_quote.clone(),
            editing: self.editing.clone(),
            pending_attachment: self.pending_attachment.clone(),
            revealed_spoilers: self.revealed_spoilers.clone(),
            downloading_ids: self.downloading_ids.clone(),
            proxy_kind: self.proxy_kind,
            api_hash_configured: self.api_hash_configured,
            storage: self.storage,
            optimizing_storage: self.optimizing_storage,
            revision: self.revision,
            ..Model::default()
        }
    }

    pub fn is_lazy_booting(&self) -> bool {
        matches!(self.connection.as_str(), "sleeping" | "starting")
            || matches!(self.auth_state.as_str(), "sleeping" | "starting")
    }

    pub fn needs_auth(&self) -> bool {
        matches!(
            self.auth_state.as_str(),
            "WaitPhoneNumber"
                | "waitPhoneNumber"
                | "WaitCode"
                | "waitCode"
                | "WaitPassword"
                | "waitPassword"
                | "WaitEmailAddress"
                | "waitEmailAddress"
                | "WaitEmailCode"
                | "waitEmailCode"
                | "WaitRegistration"
                | "waitRegistration"
                | "WaitTdlibParameters"
        )
    }

    pub fn is_saved_chat(&self, chat_id: &str) -> bool {
        self.my_user_id.as_deref() == Some(chat_id)
    }

    pub fn saved_chat_id(&self) -> Option<String> {
        self.my_user_id.clone()
    }

    pub fn find_chat(&self, id: &str) -> Option<&Chat> {
        self.chats
            .iter()
            .chain(self.archived_chats.iter())
            .chain(self.server_chats.iter())
            .chain(self.folder_chats.values().flat_map(|v| v.iter()))
            .find(|c| c.id == id)
    }

    pub fn find_chat_mut(&mut self, id: &str) -> Option<&mut Chat> {
        if let Some(c) = self.chats.iter_mut().find(|c| c.id == id) {
            return Some(c);
        }
        if let Some(c) = self.archived_chats.iter_mut().find(|c| c.id == id) {
            return Some(c);
        }
        if let Some(c) = self.server_chats.iter_mut().find(|c| c.id == id) {
            return Some(c);
        }
        for list in self.folder_chats.values_mut() {
            if let Some(c) = list.iter_mut().find(|c| c.id == id) {
                return Some(c);
            }
        }
        None
    }

    /// Updates every cached copy of `id` across Main, Archive, Search and Folders so
    /// read/mute state never stays stale inside folder tabs.
    pub fn update_chat_all(&mut self, id: &str, mut f: impl FnMut(&mut Chat)) -> bool {
        let mut touched = false;
        for chat in self
            .chats
            .iter_mut()
            .chain(self.archived_chats.iter_mut())
            .chain(self.server_chats.iter_mut())
            .chain(self.folder_chats.values_mut().flat_map(|v| v.iter_mut()))
        {
            if chat.id == id {
                f(chat);
                touched = true;
            }
        }
        if touched {
            self.revision += 1;
        }
        touched
    }

    pub fn is_chat_archived(&self, id: &str) -> bool {
        self.archived_chats.iter().any(|c| c.id == id) && !self.chats.iter().any(|c| c.id == id)
    }

    pub fn display_chat_title<'a>(&self, chat: &'a Chat) -> &'a str {
        if self.is_saved_chat(&chat.id) {
            "Избранное"
        } else {
            chat.title.as_str()
        }
    }

    pub fn active_peer_action(&self, chat_id: &str, now: Instant) -> Option<(&str, &str)> {
        let act = self.chat_actions.get(chat_id)?;
        if act.expires_at > now && act.action != "cancel" {
            Some((act.sender.as_str(), act.action.as_str()))
        } else {
            None
        }
    }

    pub fn message(&self, id: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.id == id)
    }

    pub fn last_outgoing_text_message(&self) -> Option<&Message> {
        self.messages.iter().rev().find(|m| m.outgoing && m.attachment_kind.is_none() && !m.text.trim().is_empty())
    }

    pub fn take_status(&mut self, value: &Value) {
        if let Some(state) = value["authState"].as_str() {
            self.auth_state = state.to_string();
        }
        if let Some(hint) = value["authHint"].as_str() {
            self.auth_hint = hint.to_string();
        }
        if let Some(auth) = value["authorized"].as_bool() {
            self.authorized = auth;
        }
        if let Some(conn) = value["connectionState"].as_str() {
            if !conn.is_empty() {
                self.connection = conn.to_string();
            }
        }
        if let Some(active) = value["activeAccountId"].as_str() {
            if !self.active_account_id.is_empty() && active != self.active_account_id {
                self.clear_chat();
                self.account = None;
                self.account_username = None;
                self.chats.clear();
                self.archived_chats.clear();
                self.server_chats.clear();
                self.folder_chats.clear();
                self.folders.clear();
                self.active_tab = ChatListTab::All;
                self.loading_chats = false;
                self.loading_archive = false;
                self.loading_folder = None;
                self.searching_chats = false;
                self.chat_menu_for = None;
                self.show_accounts = false;
                self.storage = None;
            }
            if self.active_account_id != active {
                self.my_user_id = None;
                self.mark_read_sent.clear();
                self.chat_actions.clear();
            }
            self.active_account_id = active.to_string();
        }
        if let Some(uid) = value["myUserId"].as_str().filter(|s| s.parse::<i64>().is_ok_and(|id| id > 0)) {
            self.my_user_id = Some(uid.to_string());
        }
        if let Some(arr) = value["accounts"].as_array() {
            self.accounts = arr.iter().filter_map(account_of).collect();
            if let Some(active) = self.accounts.iter().find(|a| a.is_active).or_else(|| self.accounts.first()) {
                self.account = Some(active.name.clone());
                self.account_username = active.username.clone();
            }
        }
        self.revision += 1;
    }

    pub fn take_chats(&mut self, value: &Value) {
        self.loading_chats = false;
        let Some(arr) = value.as_array() else { return };
        self.chats = arr.iter().filter_map(chat_of).collect();
        self.revision += 1;
    }

    pub fn take_archived_chats(&mut self, value: &Value) {
        self.loading_archive = false;
        let Some(arr) = value.as_array() else { return };
        self.archived_chats = arr.iter().filter_map(chat_of).collect();
        self.revision += 1;
    }

    pub fn take_folders(&mut self, value: &Value) {
        let Some(arr) = value["folders"].as_array() else { return };
        self.folders = arr
            .iter()
            .filter_map(|item| {
                let id = item["id"].as_i64().map(|v| v as i32)?;
                let title = flatten_line_breaks(item["title"].as_str().unwrap_or_default());
                if id == 0 || title.is_empty() {
                    return None;
                }
                Some(ChatFolder {
                    id,
                    title,
                    icon: item["icon"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
                    unread: item["unread"].as_u64().unwrap_or(0) as u32,
                })
            })
            .collect();
        self.main_chat_list_position = value["mainChatListPosition"].as_u64().unwrap_or(0) as usize;
        if let ChatListTab::Folder(active_id) = self.active_tab {
            if !self.folders.iter().any(|f| f.id == active_id) {
                self.active_tab = ChatListTab::All;
            }
        }
        self.revision += 1;
    }

    pub fn take_folder_chats(&mut self, folder_id: i32, value: &Value) {
        if self.loading_folder == Some(folder_id) {
            self.loading_folder = None;
        }
        let Some(arr) = value.as_array() else { return };
        let parsed: Vec<Chat> = arr.iter().filter_map(chat_of).collect();
        self.folder_chats.insert(folder_id, parsed);
        self.revision += 1;
    }

    /// Returns sidebar tabs in Telegram's exact order: real TDLib folders with "Все" at
    /// `main_chat_list_position`, followed by "Архив".
    pub fn ordered_tabs(&self) -> Vec<(String, ChatListTab, u32)> {
        let mut out = Vec::with_capacity(self.folders.len() + 2);
        let main_pos = self.main_chat_list_position.min(self.folders.len());
        let all_unread = self.unread_total();
        for (idx, folder) in self.folders.iter().enumerate() {
            if idx == main_pos {
                out.push(("Все".into(), ChatListTab::All, all_unread));
            }
            out.push((folder.title.clone(), ChatListTab::Folder(folder.id), folder.unread));
        }
        if main_pos == self.folders.len() {
            out.push(("Все".into(), ChatListTab::All, all_unread));
        }
        out.push(("Архив".into(), ChatListTab::Archive, 0));
        out
    }

    pub fn take_server_chats(&mut self, value: &Value) {
        self.searching_chats = false;
        let Some(arr) = value.as_array() else { return };
        self.server_chats = arr.iter().filter_map(chat_of).collect();
        self.revision += 1;
    }

    pub fn take_topics(&mut self, value: &Value) {
        self.topics.clear();
        self.next_cursor = None;
        self.append_topics(value);
    }

    pub fn append_topics(&mut self, value: &Value) {
        self.loading_topics = false;
        self.topics_error = None;
        let arr = value["topics"].as_array().or_else(|| value.as_array());
        for entry in arr.into_iter().flatten() {
            let Some(topic) = topic_of(entry) else { continue };
            if let Some(peer) = chat_of(&entry["peer"]) {
                if topic.subchat_id.as_deref() == Some(&peer.id) && self.find_chat(&peer.id).is_none() {
                    self.server_chats.push(peer);
                }
            }
            if let Some(old) = self.topics.iter_mut().find(|old|
                old.subchat_id == topic.subchat_id && old.thread_id == topic.thread_id)
            {
                *old = topic;
            } else {
                self.topics.push(topic);
            }
        }
        let next = value.get("nextCursor").filter(|c| c.is_object()).cloned();
        self.next_cursor = next.filter(|cursor| Some(cursor) != self.next_cursor.as_ref());
        self.revision += 1;
    }

    /// The marker belongs to this history snapshot. Live read receipts must not move it.
    pub fn initial_unread(&self) -> Option<String> {
        if !self.allows_chat_wide_auto_read() { return None; }
        let chat = self.find_chat(self.open_chat.as_deref()?)?;
        if chat.unread == 0 { return None; }
        let incoming = self.messages.iter().filter(|msg| !msg.outgoing);
        if let Some(last) = chat.last_read_inbox_id.as_deref().and_then(|id| id.parse::<i64>().ok()) {
            return incoming.filter(|msg| msg.id.parse::<i64>().is_ok_and(|id| id > last))
                .map(|msg| msg.id.clone()).next();
        }
        incoming.clone().rev().nth(chat.unread.saturating_sub(1) as usize)
            .or_else(|| incoming.into_iter().next()).map(|msg| msg.id.clone())
    }

    pub fn take_members(&mut self, value: &Value) {
        let Some(arr) = value.as_array() else {
            self.members.clear();
            return;
        };
        self.members = arr.iter().filter_map(member_of).collect();
        self.revision += 1;
    }

    pub fn take_messages(&mut self, value: &Value) {
        self.loading_messages = false;
        self.loading_older = false;
        self.detached_history = false;
        let Some(arr) = value.as_array() else { return };
        let mut parsed: Vec<Message> = arr.iter().filter_map(message_of).collect();
        self.has_more_older = parsed.len() >= 15;
        if parsed.len() > MAX_MESSAGES {
            let drop_n = parsed.len() - MAX_MESSAGES;
            parsed.drain(..drop_n);
        }
        self.messages = parsed;
        self.revision += 1;
    }

    /// During an initial history RPC, live events can arrive first. Keep the live variant of
    /// any duplicates, and keep the newer events rather than replacing them with an old snapshot.
    pub fn merge_initial_history(&mut self, value: &Value) {
        let live = std::mem::take(&mut self.messages);
        self.take_messages(value);
        for message in live {
            if let Some(slot) = self.messages.iter_mut().find(|other| other.id == message.id) {
                *slot = message;
            } else {
                self.messages.push(message);
            }
        }
        self.messages.sort_by(|a, b| {
            match (a.id.parse::<i64>(), b.id.parse::<i64>()) {
                (Ok(a), Ok(b)) => a.cmp(&b),
                (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                (Err(_), Err(_)) => std::cmp::Ordering::Equal,
            }
        });
        let extra = self.messages.len().saturating_sub(MAX_MESSAGES);
        self.messages.drain(..extra);
    }

    pub fn take_messages_window(&mut self, value: &Value, highlight_id: String) -> bool {
        self.loading_messages = false;
        let Some(arr) = value.as_array() else { return false };
        let parsed: Vec<Message> = arr.iter().filter_map(message_of).collect();
        if !parsed.iter().any(|message| message.id == highlight_id) {
            return false;
        }
        self.loading_older = false;
        self.messages = parsed;
        self.has_more_older = true;
        self.detached_history = true;
        self.highlighted_msg = Some(highlight_id);
        self.revision += 1;
        true
    }

    pub fn prepend_older_messages(&mut self, value: &Value) -> usize {
        self.loading_older = false;
        let Some(arr) = value.as_array() else {
            self.has_more_older = false;
            return 0;
        };
        let mut existing: HashSet<String> = self.messages.iter().map(|m| m.id.clone()).collect();
        let mut fresh: Vec<Message> = arr
            .iter()
            .filter_map(message_of)
            .filter(|m| !m.id.is_empty() && existing.insert(m.id.clone()))
            .collect();
        fresh.sort_by_key(|message| message.id.parse::<i64>().unwrap_or_default());
        let added = fresh.len();
        if added == 0 {
            self.has_more_older = false;
            self.revision += 1;
            return 0;
        }
        fresh.append(&mut self.messages);
        if fresh.len() > MAX_MESSAGES {
            fresh.truncate(MAX_MESSAGES);
            self.detached_history = true;
        }
        self.messages = fresh;
        self.revision += 1;
        added
    }

    pub fn push_message(&mut self, value: &Value) {
        let Some(message) = message_of(value) else { return };
        if message.id.is_empty() {
            return;
        }
        if let Some(slot) = self.messages.iter_mut().find(|m| m.id == message.id) {
            *slot = message;
            self.revision += 1;
            return;
        }
        self.messages.push(message);
        if self.messages.len() > MAX_MESSAGES {
            let drop_n = self.messages.len() - MAX_MESSAGES;
            self.messages.drain(..drop_n);
        }
        self.revision += 1;
    }

    pub fn replace_message(&mut self, old_id: &str, value: &Value) {
        let Some(message) = message_of(value) else { return };
        if let Some(pos) = self.messages.iter().position(|m| m.id == old_id) {
            // If updateNewMessage already inserted the confirmed message id, drop the temp row.
            if message.id != old_id && self.messages.iter().any(|m| m.id == message.id) {
                self.messages.remove(pos);
            } else {
                self.messages[pos] = message;
            }
            self.revision += 1;
        }
    }

    pub fn remove_message(&mut self, id: &str) {
        let before = self.messages.len();
        self.messages.retain(|m| m.id != id);
        self.forget_pin(id);
        if self.menu_for.as_deref() == Some(id) {
            self.menu_for = None;
        }
        if self.forward_for.as_deref() == Some(id) {
            self.forward_for = None;
        }
        if matches!(&self.confirm, Some(ConfirmAction::Delete { message, .. } |
            ConfirmAction::Forward { message, .. }) if message == id) { self.confirm = None; }
        if self.reply_to.as_deref() == Some(id) {
            self.reply_quote = None;
            self.reply_to = None;
        }
        if self.editing.as_deref() == Some(id) {
            self.editing = None;
        }
        if self.messages.len() != before {
            self.revision += 1;
        }
    }

    pub fn apply_reply_preview(&mut self, target_id: &str, sender: &str, preview_text: &str) {
        let mut changed = false;
        let flat = flatten_line_breaks(preview_text);
        let sender_label = if sender == "me" { "Вы" } else { sender };
        for msg in &mut self.messages {
            if msg.reply_to_id.as_deref() == Some(target_id)
                && (msg.reply_to_sender.is_none() || msg.reply_to_text.is_none())
            {
                if msg.reply_to_sender.is_none() && !sender_label.is_empty() {
                    msg.reply_to_sender = Some(sender_label.to_string());
                    changed = true;
                }
                if msg.reply_to_text.is_none() && !flat.is_empty() {
                    msg.reply_to_text = Some(flat.clone());
                    changed = true;
                }
            }
        }
        if changed {
            self.revision += 1;
        }
    }

    /// Partial TDLib updates must not erase the existing preview, order or unread count.
    pub fn update_topic_info(&mut self, payload: &Value) -> bool {
        if self.open_chat.as_deref() != payload["chatId"].as_str() || self.linked_only
            || self.active_account_id != payload["accountId"].as_str().unwrap_or_default()
        { return false; }
        let Some(id) = payload["topicId"].as_i64().filter(|&id| id > 0) else { return false };
        let Some(row) = self.topics.iter_mut().find(|row| row.thread_id == id && row.subchat_id.is_none())
            else { return false };
        if let Some(name) = payload["name"].as_str().filter(|s| !s.trim().is_empty()) {
            row.name = flatten_line_breaks(name);
            if self.open_thread_id == Some(id) { self.open_thread_title = Some(row.name.clone()); }
        }
        if let Some(closed) = payload["closed"].as_bool() { row.closed = closed; }
        if let Some(pinned) = payload["pinned"].as_bool() { row.pinned = pinned; }
        if payload["hidden"] == true {
            self.topics.retain(|row| row.subchat_id.is_some() || row.thread_id != id);
        }
        self.revision += 1;
        true
    }

    pub fn update_topic_preview(&mut self, chat_id: &str, thread: Option<i64>, message: &Value) {
        let Some(id) = message["id"].as_str().filter(|s| !s.is_empty()) else { return };
        let source = self.open_chat.as_deref();
        let update = |row: &mut ForumTopic| {
            let linked = row.subchat_id.as_deref() == Some(chat_id);
            let topic = row.subchat_id.is_none() && source == Some(chat_id)
                && thread.is_some_and(|tid| tid > 0 && tid == row.thread_id);
            if !linked && !topic { return; }
            if row.latest.as_deref() == Some(id) { return; }
            if let Some(previous) = row.latest.as_deref().and_then(|s| s.parse::<u64>().ok()) {
                if id.parse::<u64>().is_ok_and(|new| new < previous) { return; }
            }
            row.latest = Some(id.to_string());
            let text = message["text"].as_str().filter(|s| !s.is_empty())
                .or_else(|| message["attachment"].as_str()).unwrap_or("Вложение");
            row.preview = flatten_line_breaks(text);
            if message["from"].as_str() != Some("me") { row.unread = row.unread.saturating_add(1); }
        };
        self.topics.iter_mut().for_each(&update);
        if let Some(parent) = self.topic_return.as_mut() {
            if parent.account == self.active_account_id {
                parent.topics.iter_mut().filter(|r| r.subchat_id.is_some()).for_each(update);
            }
        }
    }

    pub fn on_message_new_chat_update(&mut self, chat_id: &str, value: &Value) {
        let Some(message) = message_of(value) else { return };
        let preview = if !message.text.is_empty() {
            flatten_line_breaks(&message.text)
        } else {
            message.attachment.clone().unwrap_or_default()
        };
        let mut updated_any = false;
        for chat in self
            .chats
            .iter_mut()
            .chain(self.archived_chats.iter_mut())
            .chain(self.folder_chats.values_mut().flat_map(|v| v.iter_mut()))
        {
            if chat.id != chat_id {
                continue;
            }
            let new_num = message.id.parse::<u64>().ok();
            let prev_num = chat
                .last_message_id
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok());
            // Out-of-order catch-up events must not overwrite a newer preview or inflate unread counts.
            if let (Some(new_id), Some(prev_id)) = (new_num, prev_num) {
                if new_id < prev_id {
                    continue;
                }
            }
            let same = chat.last_message_id.as_deref() == Some(message.id.as_str());
            if !preview.is_empty() {
                chat.preview = preview.clone();
            }
            if !message.time.is_empty() {
                chat.time = message.time.clone();
            }
            if !message.id.is_empty() {
                chat.last_message_id = Some(message.id.clone());
            }
            let already_read = match (
                new_num,
                chat.last_read_inbox_id
                    .as_deref()
                    .and_then(|s| s.parse::<u64>().ok()),
            ) {
                (Some(new_id), Some(read_id)) => new_id <= read_id,
                _ => false,
            };
            if !same && !message.outgoing && !already_read {
                chat.unread = chat.unread.saturating_add(1);
            }
            updated_any = true;
        }
        if updated_any {
            self.revision += 1;
        }
        // A message from the peer supersedes their typing indicator.
        if !message.outgoing {
            self.chat_actions.remove(chat_id);
        }
    }

    /// Replaces the pinned list with the backend's answer (newest first). The bar keeps its
    /// cursor when that pin is still there, so a refresh after a new pin or a reaction does
    /// not jump the user to a different message.
    pub fn take_pins(&mut self, value: &Value) {
        let shown = self.pinned.as_ref().map(|pin| pin.id.clone());
        let seen = self.pins.get(self.pin_index).map(|pin| pin.id.clone()).or(shown);
        self.pins = value
            .as_array()
            .map(|list| list.iter().filter_map(message_of).collect())
            .unwrap_or_default();
        self.pin_index = seen
            .and_then(|id| self.pins.iter().position(|pin| pin.id == id))
            .unwrap_or(0)
            .min(self.pins.len().saturating_sub(1));
        self.pinned = self.pins.get(self.pin_index).cloned();
        let complete = self.pins.len() < crate::PIN_LIMIT as usize;
        for msg in &mut self.messages {
            let in_list = self.pins.iter().any(|pin| pin.id == msg.id);
            if in_list {
                msg.pinned = true;
            } else if complete {
                msg.pinned = false;
            }
        }
        self.revision += 1;
    }

    /// True if `id` is anywhere in the open chat's pinned list (or its active slot).
    pub fn is_pinned(&self, id: &str) -> bool {
        self.pins.iter().any(|pin| pin.id == id)
            || self.pinned.as_ref().is_some_and(|pin| pin.id == id)
    }

    /// Optimistically adds `id` to the pinned list and marks the loaded message as pinned so the
    /// pin strip and the context menu switch to "Открепить" immediately.
    pub fn remember_pin(&mut self, id: &str) {
        let mut msg_clone = None;
        if let Some(msg) = self.messages.iter_mut().find(|m| m.id == id) {
            msg.pinned = true;
            msg_clone = Some(msg.clone());
        }
        if let Some(pos) = self.pins.iter().position(|pin| pin.id == id) {
            self.pin_index = pos;
            self.pinned = self.pins.get(pos).cloned();
            self.revision += 1;
            return;
        }
        if let Some(msg) = msg_clone {
            self.pins.insert(0, msg);
            self.pins.truncate(crate::PIN_LIMIT as usize);
            self.pin_index = 0;
            self.pinned = self.pins.first().cloned();
            self.revision += 1;
        }
    }

    /// Applies an incremental TDLib `updateMessageIsPinned` event to loaded history and the pin strip.
    pub fn set_message_pinned(&mut self, id: &str, pinned: bool) {
        if pinned {
            self.remember_pin(id);
        } else {
            self.forget_pin(id);
        }
    }

    /// Steps the pin bar to the next or previous pinned message (wrapping) and returns it.
    pub fn step_pin(&mut self, step: isize) -> Option<Message> {
        if self.pins.is_empty() {
            return None;
        }
        let len = self.pins.len() as isize;
        self.pin_index = (self.pin_index as isize + step).rem_euclid(len) as usize;
        self.pinned = self.pins.get(self.pin_index).cloned();
        self.revision += 1;
        self.pinned.clone()
    }

    /// Blanks the pin bar when the conversation changes or its history is gone.
    pub fn clear_pins(&mut self) {
        self.pins.clear();
        self.pin_index = 0;
        self.pinned = None;
    }

    /// Drops one pinned message after an unpin, keeping the bar on a neighbour instead of
    /// blanking it until the next server answer arrives.
    pub fn forget_pin(&mut self, id: &str) {
        let mut msg_cleared = false;
        if let Some(msg) = self.messages.iter_mut().find(|m| m.id == id) {
            if msg.pinned {
                msg.pinned = false;
                msg_cleared = true;
            }
        }
        let before = self.pins.len();
        self.pins.retain(|pin| pin.id != id);
        let shown_removed = self.pinned.as_ref().is_some_and(|pin| pin.id == id);
        if self.pins.len() == before && !shown_removed && !msg_cleared {
            return;
        }
        self.pin_index = self.pin_index.min(self.pins.len().saturating_sub(1));
        self.pinned = self.pins.get(self.pin_index).cloned();
        self.revision += 1;
    }

    pub fn take_reactions(&mut self, message_id: &str, payload: &Value) {
        let items = payload["reactionItems"]
            .as_array()
            .map(|list| list.iter().filter_map(reaction_of).collect())
            .unwrap_or_default();
        if let Some(slot) = self.messages.iter_mut().find(|m| m.id == message_id) {
            slot.reactions = items;
            self.revision += 1;
        }
    }

    pub fn set_attachment_path(&mut self, message_id: Option<&str>, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        let mut changed = false;
        for msg in &mut self.messages {
            if message_id.is_none_or(|id| msg.id == id) && msg.attachment_path.as_deref() != Some(path) {
                if message_id.is_some() {
                    msg.attachment_path = Some(path.to_string());
                    changed = true;
                }
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn set_thumbnail_path(&mut self, message_id: Option<&str>, path: &str) -> bool {
        if path.is_empty() {
            return false;
        }
        let mut changed = false;
        for msg in &mut self.messages {
            if message_id.is_some_and(|id| msg.id == id) && msg.thumbnail_path.as_deref() != Some(path) {
                msg.thumbnail_path = Some(path.to_string());
                changed = true;
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// Applies a `telegram-chat-meta` event to every cached copy of the chat (Main, Archive,
/// Search and Folder lists) so the header subtitle never stays stale inside a folder tab.
/// Returns whether anything changed.
pub fn set_chat_meta(
        &mut self,
        chat_id: &str,
        member_count: Option<i32>,
        online_member_count: Option<i32>,
    ) -> bool {
        let mut changed = false;
        for chat in self
            .chats
            .iter_mut()
            .chain(self.archived_chats.iter_mut())
            .chain(self.server_chats.iter_mut())
            .chain(self.folder_chats.values_mut().flat_map(|v| v.iter_mut()))
        {
            if chat.id != chat_id {
                continue;
            }
            if chat.member_count != member_count {
                chat.member_count = member_count;
                changed = true;
            }
            if chat.online_member_count != online_member_count {
                chat.online_member_count = online_member_count;
                changed = true;
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn on_user_status(&mut self, user_id: &str, status: &str) -> bool {
        let mut changed = false;
        for chat in self
            .chats
            .iter_mut()
            .chain(self.archived_chats.iter_mut())
            .chain(self.folder_chats.values_mut().flat_map(|v| v.iter_mut()))
        {
            if chat.user_id.as_deref() == Some(user_id) && chat.status.as_deref() != Some(status) {
                chat.status = Some(status.to_string());
                changed = true;
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub fn on_read_outbox(&mut self, chat_id: &str, last_read_id: &str) -> bool {
        if let Some(chat) = self.find_chat_mut(chat_id) {
            if chat.last_read_outbox_id.as_deref() != Some(last_read_id) {
                chat.last_read_outbox_id = Some(last_read_id.to_string());
                self.revision += 1;
                return true;
            }
        }
        false
    }

    pub fn on_chat_action(&mut self, chat_id: &str, sender: &str, action: &str, expires_at: Instant) {
        if action == "cancel" {
            self.chat_actions.remove(chat_id);
        } else {
            self.chat_actions.insert(
                chat_id.to_string(),
                ChatActivity {
                    sender: sender.to_string(),
                    action: action.to_string(),
                    expires_at,
                },
            );
        }
        self.revision += 1;
    }

    pub fn prune_expired_actions(&mut self, now: Instant) -> bool {
        let before = self.chat_actions.len();
        self.chat_actions.retain(|_, act| act.expires_at > now);
        if self.chat_actions.len() != before {
            self.revision += 1;
            true
        } else {
            false
        }
    }

    pub fn save_draft(&mut self, chat_id: &str, thread: Option<i64>, text: &str) {
        let key = DraftKey { account: self.active_account_id.clone(), chat: chat_id.into(), thread };
        self.drafts.retain(|(id, _)| id != &key);
        if !text.trim().is_empty() {
            if self.drafts.len() >= MAX_DRAFTS {
                self.drafts.remove(0);
            }
            self.drafts.push((key, text.to_string()));
        }
    }

    pub fn take_draft(&self, chat_id: &str, thread: Option<i64>) -> String {
        self.drafts
            .iter()
            .find(|(key, _)| key.account == self.active_account_id && key.chat == chat_id && key.thread == thread)
            .map(|(_, text)| text.clone())
            .unwrap_or_default()
    }

    pub fn allows_chat_wide_auto_read(&self) -> bool {
        !self.show_topics && self.open_thread_id.is_none() && self.open_thread_title.is_none()
            && !self.detached_history
    }

    pub fn composer_read_only(&self) -> bool {
        self.can_post == Some(false)
            && !(self.editing.is_some() && self.can_edit_existing != Some(false))
    }

    pub fn topic_return_target(&self, linked_chat: &str, offset: (f32, f32)) -> Option<TopicReturn> {
        let parent_chat = self.open_chat.as_ref()?;
        if !self.show_topics || parent_chat == linked_chat { return None; }
        Some(TopicReturn {
            account: self.active_account_id.clone(),
            parent_chat: parent_chat.clone(),
            parent_title: self.open_title.clone(),
            linked_chat: linked_chat.to_string(),
            topics: self.topics.clone(),
            next_cursor: self.next_cursor.clone(),
            linked_only: self.linked_only,
            query: self.topic_query.clone(),
            offset,
        })
    }

    fn linked_topic_parent(&self) -> Option<&TopicReturn> {
        self.topic_return.as_ref().filter(|target| {
            target.account == self.active_account_id
                && self.open_chat.as_deref() == Some(target.linked_chat.as_str())
        })
    }

    pub fn can_return_to_topics(&self) -> bool {
        (!self.show_topics && self.open_thread_title.is_some()) || self.linked_topic_parent().is_some()
    }

    pub fn restore_linked_topic_parent(&mut self) -> Option<(String, (f32, f32))> {
        self.linked_topic_parent()?;
        let target = self.topic_return.take()?;
        self.topics = target.topics;
        self.next_cursor = target.next_cursor;
        self.linked_only = target.linked_only;
        self.topic_query = target.query;
        self.topics_error = None;
        self.loading_topics = false;
        self.can_post = None;
        self.can_edit_existing = None;
        self.open_chat = Some(target.parent_chat.clone());
        self.open_title = target.parent_title;
        Some((target.parent_chat, target.offset))
    }

    pub fn clear_chat(&mut self) {
        self.topic_return = None;
        self.open_chat = None;
        self.open_title.clear();
        self.open_thread_id = None;
        self.open_thread_title = None;
        self.show_topics = false;
        self.loading_topics = false;
        self.next_cursor = None;
        self.linked_only = false;
        self.topic_query.clear();
        self.topics_error = None;
        self.first_unread = None;
        self.confirm = None;
        self.reply_quote = None;
        self.topics.clear();
        self.topics.shrink_to_fit();
        self.messages.clear();
        self.messages.shrink_to_fit();
        self.detached_history = false;
        self.loading_messages = false;
        self.initial_history_failed = false;
        self.can_post = None;
        self.can_edit_existing = None;
        self.loading_older = false;
        self.has_more_older = false;
        self.clear_pins();
        self.reply_to = None;
        self.editing = None;
        self.pending_attachment = None;
        self.pending_mentions.clear();
        self.menu_for = None;
        self.forward_for = None;
        self.lightbox = None;
        self.show_in_chat_search = false;
        self.searching_messages = false;
        self.search_results.clear();
        self.search_results.shrink_to_fit();
        self.search_cursor = 0;
        self.highlighted_msg = None;
        self.members.clear();
        self.members.shrink_to_fit();
        self.mention_query = None;
        self.revealed_spoilers.clear();
        self.downloading_ids.clear();
        self.download_requested.clear();
        self.reply_fetch_requested.clear();
        self.revision += 1;
    }

    /// Drops caches unneeded while collapsed to the avatar strip so heap usage stays tight.
    pub fn clear_transient_on_collapse(&mut self) {
        self.clear_chat();
        self.chat_menu_for = None;
        self.show_accounts = false;
        self.show_settings = false;
        self.confirm = None;
        self.server_chats.clear();
        self.server_chats.shrink_to_fit();
        self.archived_chats.clear();
        self.archived_chats.shrink_to_fit();
        self.folder_chats.clear();
        self.folder_chats.shrink_to_fit();
        self.loading_folder = None;
        self.chat_actions.clear();
        if self.active_tab != ChatListTab::All {
            self.active_tab = ChatListTab::All;
        }
    }

    /// Builds grouped timeline entries with day dividers and collapsed albums.
    pub fn timeline_items(&self, now: LocalTime) -> Vec<ThreadItem> {
        let start = self.messages.len().saturating_sub(MAX_MESSAGES);
        let visible = &self.messages[start..];
        let mut out = Vec::with_capacity(visible.len() + 8);
        let mut last_day: Option<(i32, u32, u32)> = None;
        let mut prev_sender: Option<&str> = None;
        let mut i = 0;
        while i < visible.len() {
            let msg = &visible[i];
            let cur_day = day_key(&msg.time);
            if let Some(date) = cur_day.filter(|day| Some(*day) != last_day) {
                let label = format_day_label(&msg.time, now);
                if !label.is_empty() {
                    out.push(ThreadItem::Day { date, label });
                }
                last_day = Some(date);
                prev_sender = None;
            }
            if let Some(album) = msg.album.as_deref() {
                let mut group = Vec::new();
                while i < visible.len() && visible[i].album.as_deref() == Some(album) {
                    group.push(visible[i].clone());
                    i += 1;
                }
                if group.len() > 1 {
                    prev_sender = None;
                    out.push(ThreadItem::Album(group));
                    continue;
                }
                let single = group.into_iter().next().unwrap();
                let grouped = prev_sender == Some(single.from.as_str());
                prev_sender = Some(visible[i - 1].from.as_str());
                out.push(ThreadItem::Message { msg: single, grouped_with_prev: grouped });
                continue;
            }
            let grouped = prev_sender == Some(msg.from.as_str());
            prev_sender = Some(msg.from.as_str());
            out.push(ThreadItem::Message { msg: msg.clone(), grouped_with_prev: grouped });
            i += 1;
        }
        out
    }

    pub fn unread_total(&self) -> u32 {
        self.chats
            .iter()
            .filter(|c| !c.muted)
            .map(|c| if c.unread > 0 { c.unread } else if c.is_marked_unread { 1 } else { 0 })
            .sum()
    }
}

/// Collapses `\r` / `\n` runs to a single space so single-line previews and titles never grow vertically.
pub fn flatten_line_breaks(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_break = false;
    for ch in raw.chars() {
        if ch == '\r' || ch == '\n' {
            if !prev_break && !out.is_empty() {
                out.push(' ');
            }
            prev_break = true;
        } else {
            out.push(ch);
            prev_break = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Formats a TDLib Unix-seconds string into `HH:MM` (today), `DD.MM` (this year), or `DD.MM.YY`.
pub fn format_timestamp(raw: &str, now: LocalTime) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(secs) = trimmed.parse::<i64>() else {
        return trimmed.to_string();
    };
    if secs <= 0 {
        return String::new();
    }
    let Some(dt) = LocalTime::from_unix_secs(secs) else {
        return trimmed.to_string();
    };
    if dt.year == now.year && dt.month == now.month && dt.day == now.day {
        format!("{:02}:{:02}", dt.h, dt.m)
    } else if dt.year == now.year {
        format!("{:02}.{:02}", dt.day, dt.month)
    } else {
        format!("{:02}.{:02}.{:02}", dt.day, dt.month, dt.year.rem_euclid(100))
    }
}

/// Formats a message timestamp inside a bubble as `HH:MM`.
pub fn format_message_time(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(secs) = trimmed.parse::<i64>() else {
        return if trimmed == "now" { "сейчас".into() } else { trimmed.to_string() };
    };
    let Some(dt) = LocalTime::from_unix_secs(secs) else {
        return trimmed.to_string();
    };
    format!("{:02}:{:02}", dt.h, dt.m)
}

pub fn day_key(raw: &str) -> Option<(i32, u32, u32)> {
    let secs = raw.trim().parse::<i64>().ok()?;
    if secs <= 0 {
        return None;
    }
    let dt = LocalTime::from_unix_secs(secs)?;
    Some((dt.year as i32, dt.month as u32, dt.day as u32))
}

pub fn format_day_label(raw: &str, now: LocalTime) -> String {
    let Ok(secs) = raw.trim().parse::<i64>() else {
        return String::new();
    };
    let Some(dt) = LocalTime::from_unix_secs(secs) else {
        return String::new();
    };
    if dt.year == now.year && dt.month == now.month && dt.day == now.day {
        return "Сегодня".into();
    }
    if let Some(next) = LocalTime::from_unix_secs(secs + 86_400) {
        if next.year == now.year && next.month == now.month && next.day == now.day {
            return "Вчера".into();
        }
    }
    let month = MONTHS_SHORT.get((dt.month as usize).saturating_sub(1)).copied().unwrap_or("");
    if dt.year == now.year {
        format!("{} {month}", dt.day)
    } else {
        format!("{} {month} {}", dt.day, dt.year)
    }
}

pub fn format_user_status(raw: &str, now: LocalTime) -> (String, bool) {
    match raw {
        "online" => ("в сети".into(), true),
        "recently" => ("был(а) недавно".into(), false),
        "last_week" => ("был(а) на этой неделе".into(), false),
        "last_month" => ("был(а) в этом месяце".into(), false),
        other => {
            if let Some(ts) = other.strip_prefix("was_online:") {
                let label = format_timestamp(ts, now);
                if label.is_empty() {
                    ("не в сети".into(), false)
                } else {
                    (format!("был(а) {label}"), false)
                }
            } else {
                (String::new(), false)
            }
        }
    }
}

pub fn format_chat_action(sender: &str, action: &str, is_private: bool) -> String {
    let verb = match action {
        "typing" => "печатает…",
        "recording_voice" => "записывает голосовое…",
        "uploading_voice" => "отправляет голосовое…",
        "recording_video" => "записывает видео…",
        "uploading_video" => "отправляет видео…",
        "recording_video_note" => "записывает кружок…",
        "uploading_video_note" => "отправляет кружок…",
        "uploading_photo" => "отправляет фото…",
        "uploading_document" => "отправляет файл…",
        "choosing_sticker" => "выбирает стикер…",
        _ => return String::new(),
    };
    if is_private || sender.trim().is_empty() {
        verb.to_string()
    } else {
        let short = sender.split_whitespace().next().unwrap_or(sender);
        format!("{short} {verb}")
    }
}

pub fn format_duration(secs: i32) -> String {
    let s = secs.max(0);
    let m = s / 60;
    let rem = s % 60;
    format!("{m}:{rem:02}")
}

pub fn format_bytes(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1_073_741_824.0 {
        format!("{:.2} ГБ", b / 1_073_741_824.0)
    } else if b >= 1_048_576.0 {
        format!("{:.1} МБ", b / 1_048_576.0)
    } else if b >= 1024.0 {
        format!("{:.0} КБ", b / 1024.0)
    } else {
        format!("{bytes} Б")
    }
}

pub fn format_views(count: i64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

/// Whether an attachment kind is a voice message, normalized across backend spellings.
pub fn is_voice(kind: &str) -> bool {
    kind == "voice"
}

/// Whether an attachment kind is a circular video note; the backend sends `videoNote`,
/// older payloads and TDLib itself say `video_note`.
pub fn is_video_note(kind: &str) -> bool {
    matches!(kind, "video_note" | "videoNote")
}

/// Groups thousands with a space (`1 234 567`), the way Telegram prints member counts.
pub fn format_count(n: i32) -> String {
    let digits = n.max(0).to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// Returns true when an outgoing message id is at or below TDLib's `last_read_outbox_message_id`.
pub fn is_outgoing_read(msg_id: &str, last_read_outbox_id: Option<&str>) -> bool {
    let Ok(mid) = msg_id.parse::<i64>() else { return false };
    let Some(Ok(rid)) = last_read_outbox_id.map(str::parse::<i64>) else { return false };
    mid > 0 && rid >= mid
}

/// Detects an incomplete trailing `@query` token at the end of a draft string.
pub fn extract_mention_at_end(text: &str) -> Option<(usize, String)> {
    let at = text.rfind('@')?;
    if at > 0 {
        let prev = text[..at].chars().next_back()?;
        if prev.is_alphanumeric() || prev == '_' {
            return None;
        }
    }
    let query = &text[at + 1..];
    if query.len() > 32 || query.chars().any(|c| c.is_whitespace() || c == '@') {
        return None;
    }
    Some((at, query.to_string()))
}

/// Converts tracked `PendingMention` tokens present in `text` into backend UTF-16 entity objects.
pub fn build_mention_entities(text: &str, mentions: &[PendingMention]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in mentions {
        if m.display.is_empty() {
            continue;
        }
        let mut search_from = 0;
        while let Some(rel) = text[search_from..].find(&m.display) {
            let start_b = search_from + rel;
            let offset = text[..start_b].encode_utf16().count() as u64;
            let length = m.display.encode_utf16().count() as u64;
            if m.has_username {
                out.push(serde_json::json!({ "type": "mention", "offset": offset, "length": length }));
            } else {
                out.push(serde_json::json!({ "type": "mentionName", "offset": offset, "length": length, "userId": m.user_id }));
            }
            search_from = start_b + m.display.len();
        }
    }
    out
}

pub fn file_name_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string()
}

fn account_of(value: &Value) -> Option<Account> {
    let id = value["id"].as_str()?.to_string();
    Some(Account {
        id,
        name: value["name"].as_str().unwrap_or("Telegram").to_string(),
        phone: value["phone"].as_str().map(str::to_string),
        username: value["username"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
        avatar_path: value["avatarPath"].as_str().map(str::to_string),
        is_active: value["isActive"].as_bool().unwrap_or(false),
    })
}

fn reaction_of(value: &Value) -> Option<Reaction> {
    let count = value["count"].as_u64()? as u32;
    if count == 0 {
        return None;
    }
    let custom = value["reactionType"].as_str() == Some("custom_emoji");
    Some(Reaction {
        emoji: value["emoji"].as_str().map(str::to_string),
        path: value["customEmojiPath"].as_str().map(str::to_string),
        count,
        chosen: value["isChosen"].as_bool().unwrap_or(false),
        custom,
        custom_id: value["customEmojiId"].as_str().map(str::to_string),
    })
}

fn reply_markup_of(value: &Value) -> Vec<Vec<InlineButton>> {
    if value["@type"].as_str() != Some("replyMarkupInlineKeyboard") {
        return Vec::new();
    }
    let Some(rows) = value["rows"].as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let buttons: Vec<InlineButton> = row
                .as_array()?
                .iter()
                .filter_map(|btn| {
                    let label = flatten_line_breaks(btn["text"].as_str()?);
                    if label.is_empty() {
                        return None;
                    }
                    let btype = btn["type"]["@type"].as_str().unwrap_or_default();
                    let (callback_data, url) = match btype {
                        "inlineKeyboardButtonTypeCallback" => (
                            btn["type"]["data"].as_str().map(str::to_string),
                            None,
                        ),
                        "inlineKeyboardButtonTypeUrl" => (
                            None,
                            btn["type"]["url"].as_str().map(str::to_string),
                        ),
                        _ => (None, None),
                    };
                    if callback_data.is_none() && url.is_none() {
                        return None;
                    }
                    Some(InlineButton { text: label, callback_data, url })
                })
                .collect();
            if buttons.is_empty() { None } else { Some(buttons) }
        })
        .collect()
}

fn topic_of(value: &Value) -> Option<ForumTopic> {
    let info = value.get("info")?;
    let name = flatten_line_breaks(info["name"].as_str().unwrap_or("Топик"));
    let thread_id = info["forum_topic_id"]
        .as_i64()
        .filter(|&id| id > 0)
        .or_else(|| info["message_thread_id"].as_i64().filter(|&id| id > 0))
        .unwrap_or(0);
    let subchat_id = info["subchat_id"].as_str().filter(|s| !s.is_empty() && *s != "0").map(str::to_string);
    if thread_id == 0 && subchat_id.is_none() {
        return None;
    }
    let preview = value
        .pointer("/last_message/content/text/text")
        .or_else(|| value.pointer("/last_message/content/caption/text"))
        .and_then(Value::as_str)
        .map(flatten_line_breaks)
        .unwrap_or_default();
    Some(ForumTopic {
        thread_id,
        subchat_id,
        is_forum: info["is_forum"].as_bool().unwrap_or(false),
        closed: info["is_closed"].as_bool().unwrap_or(false),
        pinned: value["is_pinned"].as_bool().unwrap_or(false),
        latest: value.pointer("/last_message/id").and_then(|id|
            id.as_i64().map(|n| n.to_string()).or_else(|| id.as_str().map(str::to_string))),
        name,
        unread: value["unread_count"].as_u64().unwrap_or(0) as u32,
        preview,
    })
}

fn member_of(value: &Value) -> Option<Member> {
    let user_id = value["userId"].as_str()?.to_string();
    let name = flatten_line_breaks(value["name"].as_str().unwrap_or_default());
    let username = value["username"].as_str().unwrap_or_default().trim_start_matches('@').to_string();
    if name.is_empty() && username.is_empty() {
        return None;
    }
    Some(Member { user_id, name, username })
}

pub fn chat_of(value: &Value) -> Option<Chat> {
    let id = value["id"].as_str()?.to_string();
    Some(Chat {
        id,
        title: flatten_line_breaks(value["title"].as_str().unwrap_or_default()),
        initials: value["initials"].as_str().unwrap_or_default().to_string(),
        favorite: value["favorite"].as_bool().unwrap_or(false),
        unread: value["unread"].as_u64().unwrap_or(0) as u32,
        is_marked_unread: value["isMarkedUnread"].as_bool().unwrap_or(false),
        muted: value["muted"].as_bool().unwrap_or(false),
        kind: value["kind"].as_str().unwrap_or_default().to_string(),
        photo_path: value["photoPath"].as_str().map(str::to_string),
        preview: flatten_line_breaks(value["preview"].as_str().unwrap_or_default()),
        time: value["time"].as_str().unwrap_or_default().to_string(),
        last_message_id: value["lastMessageId"].as_str().map(str::to_string),
        user_id: value["userId"].as_str().map(str::to_string),
        status: value["status"].as_str().map(str::to_string),
        is_forum: value["isForum"].as_bool().unwrap_or(false),
        has_subchats: value["hasSubchats"].as_bool().unwrap_or(false),
        member_count: value["memberCount"].as_i64().map(|n| n as i32),
        online_member_count: value["onlineMemberCount"].as_i64().map(|n| n as i32),
        pinned_id: value["pinnedMessageId"].as_str().map(str::to_string),
        last_read_outbox_id: value["lastReadOutboxMessageId"].as_str().map(str::to_string),
        last_read_inbox_id: value["lastReadInboxMessageId"].as_str().map(str::to_string),
        protected: value["hasProtectedContent"].as_bool().unwrap_or(false),
    })
}

pub fn message_of(value: &Value) -> Option<Message> {
    let id = value["id"].as_str()?.to_string();
    let from = value["from"].as_str().unwrap_or_default().to_string();
    Some(Message {
        outgoing: from == "me",
        can_save: value["canBeSaved"].as_bool().unwrap_or(false),
        can_retry: value["canRetry"].as_bool().unwrap_or(false),
        author_signature: value["authorSignature"].as_str().map(str::to_string),
        entities: value["entities"].as_array().cloned(),
        reactions: value["reactionItems"]
            .as_array()
            .map(|list| list.iter().filter_map(reaction_of).collect())
            .unwrap_or_default(),
        reply_to_id: value["replyToMessageId"].as_str().map(str::to_string),
        reply_to_sender: value["replyToSender"].as_str().map(str::to_string),
        reply_to_text: value["replyToText"].as_str().map(flatten_line_breaks),
        album: value["mediaAlbumId"].as_str().map(str::to_string),
        attachment: value["attachment"].as_str().map(str::to_string),
        attachment_kind: value["attachmentKind"].as_str().map(str::to_string),
        attachment_file_id: value["attachmentFileId"].as_i64().map(|v| v as i32),
        attachment_path: value["attachmentLocalPath"].as_str().map(str::to_string),
        attachment_width: value["attachmentWidth"].as_i64().map(|v| v as i32),
        attachment_height: value["attachmentHeight"].as_i64().map(|v| v as i32),
        attachment_duration: value["attachmentDuration"].as_i64().map(|v| v as i32),
        attachment_size: value["attachmentSize"].as_i64(),
        attachment_performer: value["attachmentPerformer"].as_str().map(str::to_string),
        attachment_title: value["attachmentTitle"].as_str().map(str::to_string),
        attachment_waveform: value["attachmentWaveform"].as_str().map(str::to_string),
        thumbnail_file_id: value["thumbnailFileId"].as_i64().map(|v| v as i32),
        thumbnail_path: value["thumbnailLocalPath"].as_str().map(str::to_string),
        reply_markup: value.get("replyMarkup").map(reply_markup_of).unwrap_or_default(),
        pinned: value["isPinned"].as_bool().unwrap_or(false),
        is_edited: value["isEdited"].as_bool().unwrap_or(false),
        sending_state: value["sendingState"].as_str().map(str::to_string),
        forward_from: value["forwardFrom"].as_str().map(str::to_string),
        views: value["views"].as_i64(),
        id,
        from,
        text: value["text"].as_str().unwrap_or_default().to_string(),
        time: value["time"].as_str().unwrap_or_default().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_jump_target_leaves_current_timeline_untouched() {
        let mut model = Model::default();
        model.take_messages(&json!([{"id":"40","text":"current page"}]));
        assert!(!model.take_messages_window(&json!([{"id":"60"}]), "61".into()));
        assert_eq!(model.messages[0].id, "40");
        assert!(!model.detached_history);
        assert!(model.take_messages_window(&json!([{"id":"61"}]), "61".into()));
        assert_eq!(model.highlighted_msg.as_deref(), Some("61"));
    }

    #[test]
    fn prepend_keeps_day_and_album_anchors_stable() {
        let now = LocalTime::from_unix_secs(1_700_000_000).unwrap();
        let mut model = Model::default();
        model.take_messages(&json!([
            {"id":"30","time":"1700000000","mediaAlbumId":"7"},
            {"id":"40","time":"1700000001","text":"last"}
        ]));
        let before: Vec<_> = model.timeline_items(now).iter().map(ThreadItem::row_key).collect();
        assert_eq!(before.len(), 3);
        assert_eq!(before[1], "alb:7");
        assert_eq!(model.prepend_older_messages(&json!([
            {"id":"30","time":"1700000000"},
            {"id":"20","time":"1699999999","mediaAlbumId":"7"},
            {"id":"10","time":"1699900000"},
            {"id":"20","time":"1699999999","mediaAlbumId":"7"}
        ])), 2);
        let after: Vec<_> = model.timeline_items(now).iter().map(ThreadItem::row_key).collect();
        assert!(after.ends_with(&before));
        assert_eq!(model.messages.iter().map(|message| message.id.as_str()).collect::<Vec<_>>(), ["10","20","30","40"]);
    }

    #[test]
    fn back_from_linked_topic_restores_parent_list_but_never_crosses_accounts() {
        let topic = ForumTopic {
            subchat_id: Some("child".into()),
            name: "Discussion".into(),
            ..ForumTopic::default()
        };
        let mut model = Model::default();
        model.active_account_id = "account-one".into();
        model.open_chat = Some("parent".into());
        model.open_title = "Community".into();
        model.show_topics = true;
        model.topics = vec![topic.clone()];
        assert!(!model.can_return_to_topics());
        let target = model.topic_return_target("child", (0.0, 130.0)).unwrap();

        model.open_chat = Some("child".into());
        model.open_title = "Discussion".into();
        model.show_topics = false;
        model.topics.clear();
        model.topic_return = Some(target);
        model.can_post = Some(false);
        assert!(model.can_return_to_topics());
        model.active_account_id = "account-two".into();
        assert!(!model.can_return_to_topics());
        assert_eq!(model.restore_linked_topic_parent(), None);
        model.active_account_id = "account-one".into();
        assert_eq!(model.restore_linked_topic_parent(), Some(("parent".into(), (0.0, 130.0))));
        assert_eq!(model.open_chat.as_deref(), Some("parent"));
        assert_eq!(model.open_title, "Community");
        assert_eq!(model.topics, vec![topic]);
        assert_eq!(model.can_post, None);
        assert!(!model.can_return_to_topics());

        model.open_thread_title = Some("General".into());
        assert!(model.can_return_to_topics());
        model.clear_chat();
        assert!(!model.can_return_to_topics());
    }

    use serde_json::json;

    #[test]
    fn message_parses_tdlib_metadata_and_inline_keyboard() {
        let value = json!({
            "id": "42",
            "from": "me",
            "text": "hi",
            "time": "1700000000",
            "isEdited": true,
            "sendingState": "pending",
            "forwardFrom": "News Channel",
            "views": 1450,
            "isPinned": true,
            "replyMarkup": {
                "@type": "replyMarkupInlineKeyboard",
                "rows": [[
                    { "text": "OK", "type": { "@type": "inlineKeyboardButtonTypeCallback", "data": "b2s=" } },
                    { "text": "Site", "type": { "@type": "inlineKeyboardButtonTypeUrl", "url": "https://example.test" } }
                ]]
            }
        });
        let m = message_of(&value).unwrap();
        assert!(m.outgoing);
        assert!(m.is_edited);
        assert_eq!(m.sending_state.as_deref(), Some("pending"));
        assert_eq!(m.forward_from.as_deref(), Some("News Channel"));
        assert_eq!(m.views, Some(1450));
        assert_eq!(m.reply_markup.len(), 1);
        assert_eq!(m.reply_markup[0].len(), 2);
        assert_eq!(m.reply_markup[0][0].callback_data.as_deref(), Some("b2s="));
    }

    #[test]
    fn read_receipts_and_mentions_and_formatters() {
        assert!(is_outgoing_read("100", Some("100")));
        assert!(is_outgoing_read("100", Some("200")));
        assert!(!is_outgoing_read("201", Some("200")));
        assert!(!is_outgoing_read("100", None));
        assert_eq!(extract_mention_at_end("привет @av"), Some((13, "av".into())));
        assert_eq!(extract_mention_at_end("a@b.com"), None);
        assert_eq!(format_bytes(1_572_864), "1.5 МБ");
        assert_eq!(format_duration(125), "2:05");
        assert_eq!(format_views(2_500), "2.5K");
    }

    #[test]
    fn history_loaded_after_the_live_update_keeps_the_latest_version() {
        let mut model = Model::default();
        model.push_message(&json!({"id":"20","from":"other","text":"live edit"}));
        model.push_message(&json!({"id":"21","from":"other","text":"new while loading"}));
        model.merge_initial_history(&json!([
            {"id":"19","from":"other","text":"old"},
            {"id":"20","from":"other","text":"snapshot"}
        ]));
        let messages: Vec<_> = model.messages.iter().map(|m| (m.id.as_str(),m.text.as_str())).collect();
        assert_eq!(messages, vec![("19","old"),("20","live edit"),("21","new while loading")]);
    }

    #[test]
    fn drafts_do_not_cross_accounts_or_forum_topics() {
        let mut model = Model { active_account_id: "one".into(), ..Model::default() };
        model.save_draft("chat", None, "general");
        model.save_draft("chat", Some(7), "topic");
        model.active_account_id = "two".into();
        assert_eq!(model.take_draft("chat", Some(7)), "");
        model.save_draft("chat", Some(7), "other account");
        model.active_account_id = "one".into();
        assert_eq!(model.take_draft("chat", None), "general");
        assert_eq!(model.take_draft("chat", Some(7)), "topic");
        model.save_draft("chat", Some(7), "");
        assert_eq!(model.take_draft("chat", Some(7)), "");
        assert_eq!(model.take_draft("chat", None), "general");
    }

    #[test]
    fn reading_a_topic_or_search_history_never_auto_marks_the_whole_chat() {
        let mut model = Model::default();
        assert!(model.allows_chat_wide_auto_read());
        model.open_thread_title = Some("General".into());
        assert!(!model.allows_chat_wide_auto_read());
        model.open_thread_title = None;
        model.show_topics = true;
        assert!(!model.allows_chat_wide_auto_read());
        model.show_topics = false;
        model.detached_history = true;
        assert!(!model.allows_chat_wide_auto_read());
    }

    #[test]
    fn drafts_and_older_messages_and_lazy_states() {
        let mut model = Model::default();
        for i in 0..(MAX_DRAFTS + 3) {
            model.save_draft(&format!("c{i}"), None, &format!("d{i}"));
        }
        assert_eq!(model.drafts.len(), MAX_DRAFTS);
        assert_eq!(model.take_draft("c0", None), "");
        model.take_messages(&json!([
            { "id": "10", "from": "other", "text": "ten" },
            { "id": "11", "from": "me", "text": "eleven" }
        ]));
        assert_eq!(model.prepend_older_messages(&json!([
            { "id": "9", "from": "other", "text": "nine" },
            { "id": "10", "from": "other", "text": "dup" }
        ])), 1);
        assert_eq!(model.messages.len(), 3);
        model.take_status(&json!({ "connectionState": "sleeping", "authState": "sleeping", "myUserId": "777" }));
        assert!(model.is_lazy_booting());
        assert!(model.is_saved_chat("777"));

        let mut cold = Model::default();
        cold.account = Some("Avari".into());
        cold.take_chats(&json!([
            { "id": "42", "title": "Avari", "kind": "private" },
            { "id": "43", "title": "Avari", "kind": "group" }
        ]));
        // The account display name is not an identity: two users can have identical names.
        assert!(!cold.is_saved_chat("42"));
        assert!(!cold.is_saved_chat("43"));
        assert_eq!(cold.saved_chat_id(), None);
        cold.take_status(&json!({"activeAccountId":"a","myUserId":"42"}));
        assert!(cold.is_saved_chat("42"));
        cold.take_status(&json!({"activeAccountId":"b"}));
        assert_eq!(cold.saved_chat_id(), None);
        assert!(cold.chats.is_empty());

        cold.take_folders(&json!({
            "mainChatListPosition": 1,
            "folders": [
                { "id": 10, "title": "Личное", "unread": 3 },
                { "id": 11, "title": "Работа", "unread": 0 }
            ]
        }));
        let tabs = cold.ordered_tabs();
        assert_eq!(tabs.len(), 4);
        assert_eq!(tabs[0], ("Личное".into(), ChatListTab::Folder(10), 3));
        assert_eq!(tabs[1].1, ChatListTab::All);
        assert_eq!(tabs[2], ("Работа".into(), ChatListTab::Folder(11), 0));
        assert_eq!(tabs[3], ("Архив".into(), ChatListTab::Archive, 0));
    }

    #[test]
    fn forum_pages_keep_distinct_links_and_ignore_repeated_cursor() {
        let mut m = Model::default();
        let cursor = json!({"date":100, "messageId":5, "topicId":77});
        m.take_topics(&json!({"topics":[{"info":{"forum_topic_id":77,"message_thread_id":999,"name":"Old"}}],
            "nextCursor":cursor}));
        assert_eq!(m.topics[0].thread_id, 77);
        assert_eq!(m.next_cursor, Some(cursor.clone()));
        m.append_topics(&json!({"topics":[
            {"info":{"forum_topic_id":77, "name":"New"}},
            {"info":{"subchat_id":"-11","name":"First","is_forum":true},"peer":{"id":"-11","kind":"supergroup"}},
            {"info":{"subchat_id":"-12","name":"Second"}}
        ],"nextCursor":cursor}));
        assert_eq!(m.topics.len(), 3);
        assert_eq!(m.topics[0].name, "New");
        assert!(m.topics[1].is_forum && m.find_chat("-11").is_some());
        assert_eq!(m.next_cursor, None);
    }

    #[test]
    fn live_topic_metadata_does_not_replace_previews_or_affect_a_sibling() {
        let mut m = Model::default();
        m.active_account_id = "fixture".into();
        m.open_chat = Some("-11".into());
        m.take_topics(&json!({"topics":[{"info":{"forum_topic_id":12,"name":"Old"}},
            {"info":{"forum_topic_id":13,"name":"Sibling"}}]}));
        let event = json!({"id":"504","from":"peer","text":"Hi"});
        m.update_topic_preview("-11",Some(12),&event);
        m.update_topic_preview("-11",Some(12),&event);
        assert!(m.update_topic_info(&json!({"accountId":"fixture","chatId":"-11","topicId":12,
            "name":"New","closed":true,"pinned":true})));
        assert!(!m.update_topic_info(&json!({"accountId":"other","chatId":"-11","topicId":12,"hidden":true})));
        assert_eq!((m.topics[0].name.as_str(),m.topics[0].preview.as_str(),m.topics[0].unread), ("New","Hi",1));
        assert!(m.topics[0].closed && m.topics[0].pinned);
        assert!(m.topics[1].preview.is_empty() && m.topics[1].unread == 0);
    }

    #[test]
    fn open_is_not_read_and_the_unread_anchor_is_the_first_new_incoming() {
        let mut m = Model::default();
        m.take_chats(&json!([{"id":"12","unread":1,"lastReadInboxMessageId":"9"}]));
        m.open_chat = Some("12".into());
        m.take_messages(&json!([{"id":"9"},{"id":"10","from":"me"},{"id":"11","from":"peer"}]));
        assert_eq!(m.initial_unread().as_deref(), Some("11"));
        let event = json!({"id":"12","from":"peer","text":"incoming"});
        m.on_message_new_chat_update("12", &event);
        m.on_message_new_chat_update("12", &event);
        assert_eq!(m.chats[0].unread, 2);
        m.open_thread_id = Some(88);
        assert_eq!(m.initial_unread(), None);
    }

    #[test]
    fn older_or_already_read_new_message_events_do_not_create_phantom_unreads() {
        let mut m = Model::default();
        m.take_chats(&json!([{"id":"12","unread":0,"lastMessageId":"20","lastReadInboxMessageId":"20"}]));
        m.take_folder_chats(7, &json!([{"id":"12","unread":1,"lastMessageId":"20","lastReadInboxMessageId":"20"}]));
        // Catch-up event older than lastReadInboxMessageId / lastMessageId must not increment unread.
        m.on_message_new_chat_update("12", &json!({"id":"18","from":"peer","text":"old"}));
        assert_eq!(m.chats[0].unread, 0);
        assert_eq!(m.chats[0].last_message_id.as_deref(), Some("20"));
        // update_chat_all clears folder copies as well as main list.
        m.update_chat_all("12", |c| {
            c.unread = 0;
            c.is_marked_unread = false;
        });
        assert_eq!(m.folder_chats[&7][0].unread, 0);
    }

    #[test]
    fn flatten_and_timestamp_cover_same_day_and_other_years() {
        assert_eq!(flatten_line_breaks("One\nTwo\r\nThree\n"), "One Two Three");
        let dt = LocalTime::from_unix_secs(1_700_000_000).unwrap();
        assert_eq!(format_timestamp("1700000000", dt), format!("{:02}:{:02}", dt.h, dt.m));
        let next_year = LocalTime { year: dt.year + 1, ..dt };
        assert_eq!(format_timestamp("1700000000", next_year), format!("{:02}.{:02}.{:02}", dt.day, dt.month, dt.year.rem_euclid(100)));
    }

    #[test]
    fn pin_state_stays_consistent_across_multiple_pins_and_unpins() {
        let mut m = Model::default();
        m.take_messages(&json!([
            {"id":"1","from":"peer","text":"First"},
            {"id":"2","from":"me","text":"Second"}
        ]));
        m.remember_pin("1");
        assert!(m.is_pinned("1"));
        assert!(m.message("1").unwrap().pinned);
        m.remember_pin("2");
        assert!(m.is_pinned("1") && m.is_pinned("2"));
        assert_eq!(m.pinned.as_ref().map(|p| p.id.as_str()), Some("2"));
        // Unpinning the active pin leaves the first pin selected and clears msg.pinned on "2".
        m.set_message_pinned("2", false);
        assert!(!m.is_pinned("2") && !m.message("2").unwrap().pinned);
        assert!(m.is_pinned("1") && m.message("1").unwrap().pinned);
        assert_eq!(m.pinned.as_ref().map(|p| p.id.as_str()), Some("1"));
    }

    #[test]
    fn chat_meta_updates_every_cached_copy_and_bumps_the_revision_once() {
        let mut m = Model::default();
        m.take_chats(&json!([{"id":"-7","title":"G","kind":"supergroup","memberCount":3}]));
        m.take_archived_chats(&json!([{"id":"-7","title":"G","kind":"supergroup"}]));
        m.take_folder_chats(4, &json!([{"id":"-7","title":"G","kind":"supergroup"}]));
        let revision = m.revision;
        assert!(m.set_chat_meta("-7", Some(1250), Some(42)));
        assert_eq!(m.revision, revision + 1);
        for chat in m.chats.iter().chain(m.archived_chats.iter()).chain(m.folder_chats[&4].iter()) {
            assert_eq!(chat.member_count, Some(1250));
            assert_eq!(chat.online_member_count, Some(42));
        }
        // A repeated identical event is a no-op; an unknown chat touches nothing.
        assert!(!m.set_chat_meta("-7", Some(1250), Some(42)));
        assert!(!m.set_chat_meta("-8", Some(1), Some(1)));
        assert_eq!(m.revision, revision + 1);
        // A null count in the event clears the cached value instead of leaving it stale.
        assert!(m.set_chat_meta("-7", None, None));
        assert_eq!(m.chats[0].member_count, None);
        assert_eq!(m.chats[0].online_member_count, None);
    }

    #[test]
    fn kind_helpers_normalize_backend_spellings() {
        assert!(is_voice("voice"));
        assert!(!is_voice("audio"));
        assert!(!is_voice("videoNote"));
        assert!(is_video_note("videoNote"));
        assert!(is_video_note("video_note"));
        assert!(!is_video_note("video"));
        assert!(!is_video_note("voice"));
    }

    #[test]
    fn format_count_groups_thousands_with_a_space() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(42), "42");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1250), "1 250");
        assert_eq!(format_count(5400), "5 400");
        assert_eq!(format_count(1_234_567), "1 234 567");
        assert_eq!(format_count(-5), "0");
    }

    #[test]
    fn message_parses_the_waveform_and_chat_parses_the_online_count() {
        let m = message_of(&json!({
            "id": "9", "from": "peer", "attachmentKind": "voice",
            "attachmentWaveform": "4IMPPvjggw8++A==", "attachmentDuration": 23
        }))
        .unwrap();
        assert_eq!(m.attachment_waveform.as_deref(), Some("4IMPPvjggw8++A=="));
        assert_eq!(m.attachment_duration, Some(23));
        let missing = message_of(&json!({"id": "10", "from": "peer"})).unwrap();
        assert_eq!(missing.attachment_waveform, None);

        let chat = chat_of(&json!({
            "id": "-7", "title": "G", "kind": "supergroup",
            "memberCount": 1250, "onlineMemberCount": 42
        }))
        .unwrap();
        assert_eq!(chat.member_count, Some(1250));
        assert_eq!(chat.online_member_count, Some(42));
        let plain = chat_of(&json!({"id": "-8", "title": "H", "kind": "group"})).unwrap();
        assert_eq!(plain.online_member_count, None);
    }
}
