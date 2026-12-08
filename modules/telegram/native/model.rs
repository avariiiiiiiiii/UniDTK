//! The panel's model: the chats, the open chat's messages and the composer's draft, held in an
//! `Rc<RefCell<..>>` the widget and the layout closures share (`r[shell.widget-contract]`).

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use unidtk_shell::desk::LocalTime;

pub const MAX_MESSAGES: usize = 500;
pub const MAX_DRAFTS: usize = 16;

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
/// Non-numeric strings (e.g. already formatted `"12:00"`) pass through unchanged.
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

/// One reaction on a message: the emoji (or a custom emoji's id path) and its count.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reaction {
    pub emoji: Option<String>,
    pub path: Option<String>,
    pub count: u32,
    pub chosen: bool,
    pub custom: bool,
    pub custom_id: Option<String>,
}

/// One chat row of the list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Chat {
    pub id: String,
    pub title: String,
    pub initials: String,
    pub favorite: bool,
    pub unread: u32,
    pub muted: bool,
    pub kind: String,
    pub photo_path: Option<String>,
    pub preview: String,
    pub time: String,
    pub last_message_id: Option<String>,
    pub is_forum: bool,
    pub pinned_id: Option<String>,
}

/// One message row of the thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    pub id: String,
    pub from: String,
    pub text: String,
    pub time: String,
    pub outgoing: bool,
    /// TDLib text entities, as `telegram_messages` returns them.
    pub entities: Option<Vec<Value>>,
    /// TDLib's `interaction_info` reaction items.
    pub reactions: Vec<Reaction>,
    /// A message this one replies to.
    pub reply_to_id: Option<String>,
    pub reply_to_sender: Option<String>,
    pub reply_to_text: Option<String>,
    /// The album this message belongs to, if any.
    pub album: Option<String>,
    /// The attachment label, when the message carries a file or a media type.
    pub attachment: Option<String>,
    pub attachment_kind: Option<String>,
    /// TDLib file id when the attachment can be downloaded via `telegram_download_file`.
    pub attachment_file_id: Option<i32>,
    /// The downloaded media file, when TDLib has it.
    pub attachment_path: Option<String>,
    pub attachment_width: Option<i32>,
    pub attachment_height: Option<i32>,
    pub pinned: bool,
}

/// The panel's reactive state. The widget owns it in an `Rc<RefCell<..>>`, so the layout's
/// closures can read it while the widget's handlers write it.
#[derive(Default)]
pub struct Model {
    /// The connection banner's word, as `telegram-connection-state` reports it.
    pub connection: String,
    /// The signed-in display name, from `telegram-status-update`.
    pub account: Option<String>,
    /// The signed-in handle without `@`, if configured.
    pub account_username: Option<String>,
    /// `authState`: Ready, WaitCode, ...
    pub auth_state: String,
    /// The chat list, newest first, as `telegram_chats` returned it.
    pub chats: Vec<Chat>,
    /// The chat whose thread is open.
    pub open_chat: Option<String>,
    /// The open chat's title.
    pub open_title: String,
    /// The open chat's messages, oldest first.
    pub messages: Vec<Message>,
    /// The composer's draft, mirrored here only for the send path.
    pub draft: String,
    /// Bounded LRU per-chat unsent composer drafts (`(chat_id, text)`, capped at `MAX_DRAFTS`).
    pub drafts: Vec<(String, String)>,
    /// A `long` read is in flight: the list shows its spinner instead of a stale state.
    pub loading_chats: bool,
    /// A thread fetch is in flight.
    pub loading_messages: bool,
    /// An older-messages pagination call is in flight.
    pub loading_older: bool,
    /// False once `telegram_older_messages` returns empty for the open chat.
    pub has_more_older: bool,
    /// The last failure the banner shows.
    pub error: Option<String>,
    /// The in-card settings view is open instead of the conversation.
    pub show_settings: bool,
    /// The message the composer replies to, if any.
    pub reply_to: Option<String>,
    /// The message being edited, if any: its id and the draft taken from it.
    pub editing: Option<String>,
    /// The message whose context menu is open.
    pub menu_for: Option<String>,
    /// The message id currently waiting for a forward destination chat pick.
    pub forward_for: Option<String>,
    /// The pinned message of the open chat.
    pub pinned: Option<Message>,
    /// Last `message_id` marked read per chat so `telegram_mark_read` stays idempotent.
    pub mark_read_sent: HashMap<String, String>,
    /// Attachment `file_id`s already queued via `telegram_download_file` in this session.
    pub download_requested: HashSet<i32>,
    /// Bumped by every fetch answer, so the rows re-key and the view redraws.
    pub revision: u64,
}

impl Model {
    pub fn take_chats(&mut self, value: &Value) {
        self.chats = value
            .as_array()
            .map(|list| list.iter().filter_map(chat_of).collect())
            .unwrap_or_default();
        self.revision += 1;
        self.loading_chats = false;
        self.error = None;
    }

    pub fn take_messages(&mut self, value: &Value) {
        // `telegram_messages` answers with the array itself; an older shape wrapped it in
        // `messages`, so accept both.
        let list = value.as_array().or_else(|| value["messages"].as_array());
        self.messages = list
            .map(|list| list.iter().filter_map(message_of).collect())
            .unwrap_or_default();
        if self.messages.len() > MAX_MESSAGES {
            let excess = self.messages.len() - MAX_MESSAGES;
            self.messages.drain(..excess);
        }
        self.has_more_older = !self.messages.is_empty();
        self.loading_older = false;
        self.revision += 1;
        self.loading_messages = false;
        self.error = None;
    }

    pub fn is_lazy_booting(&self) -> bool {
        matches!(self.connection.as_str(), "sleeping" | "starting")
    }

    pub fn take_status(&mut self, value: &Value) {
        self.connection = value["connectionState"].as_str().unwrap_or_default().to_string();
        self.auth_state = value["authState"].as_str().unwrap_or_default().to_string();
        let active = value["activeAccountId"].as_str().unwrap_or_default();
        let account_obj = value["accounts"]
            .as_array()
            .and_then(|list| list.iter().find(|account| account["id"].as_str() == Some(active)))
            .or_else(|| value["accounts"].as_array().and_then(|list| list.first()));
        self.account = account_obj
            .and_then(|account| account["name"].as_str())
            .map(|name| name.trim().trim_end_matches('@').trim().to_string())
            .filter(|name| !name.is_empty());
        self.account_username = account_obj
            .and_then(|account| account["username"].as_str())
            .map(|u| u.trim().trim_start_matches('@').trim().to_string())
            .filter(|u| !u.is_empty());
        self.revision += 1;
    }

    /// Saves or clears a per-chat composer draft, retaining at most `MAX_DRAFTS` entries (LRU).
    pub fn save_draft(&mut self, chat_id: &str, text: &str) {
        self.drafts.retain(|(id, _)| id != chat_id);
        if text.is_empty() {
            return;
        }
        if self.drafts.len() >= MAX_DRAFTS {
            self.drafts.remove(0);
        }
        self.drafts.push((chat_id.to_string(), text.to_string()));
    }

    /// Reads the saved composer draft for `chat_id`, if any.
    pub fn take_draft(&self, chat_id: &str) -> String {
        self.drafts
            .iter()
            .find(|(id, _)| id == chat_id)
            .map(|(_, text)| text.clone())
            .unwrap_or_default()
    }

    /// Prepends older history messages before the current thread, deduplicating by id.
    pub fn prepend_older_messages(&mut self, value: &Value) -> usize {
        self.loading_older = false;
        let list = value.as_array().or_else(|| value["messages"].as_array());
        let incoming: Vec<Message> = list
            .map(|items| items.iter().filter_map(message_of).collect())
            .unwrap_or_default();
        if incoming.is_empty() {
            self.has_more_older = false;
            self.revision += 1;
            return 0;
        }
        let mut added = 0usize;
        let mut prepended = Vec::with_capacity(incoming.len());
        for msg in incoming {
            if !self.messages.iter().any(|existing| existing.id == msg.id)
                && !prepended.iter().any(|existing: &Message| existing.id == msg.id)
            {
                prepended.push(msg);
                added += 1;
            }
        }
        if added == 0 {
            self.has_more_older = false;
            self.revision += 1;
            return 0;
        }
        prepended.append(&mut self.messages);
        if prepended.len() > MAX_MESSAGES {
            prepended.truncate(MAX_MESSAGES);
        }
        self.messages = prepended;
        self.revision += 1;
        added
    }

    /// Updates chat-list preview, time, last message id, and unread count on `telegram-message-new`.
    pub fn on_message_new_chat_update(&mut self, chat_id: &str, value: &Value) {
        let Some(message) = message_of(value) else { return };
        let is_open = self.open_chat.as_deref() == Some(chat_id);
        let preview = if !message.text.is_empty() {
            flatten_line_breaks(&message.text)
        } else {
            message.attachment.clone().unwrap_or_default()
        };
        if let Some(chat) = self.chats.iter_mut().find(|c| c.id == chat_id) {
            if !preview.is_empty() {
                chat.preview = preview;
            }
            if !message.time.is_empty() {
                chat.time = message.time;
            }
            if !message.id.is_empty() {
                chat.last_message_id = Some(message.id);
            }
            if !message.outgoing && !is_open {
                chat.unread = chat.unread.saturating_add(1);
            }
            self.revision += 1;
        }
    }

    /// Updates downloaded `attachment_path` on a matching message in the open thread.
    pub fn set_attachment_path(&mut self, message_id: Option<&str>, path: &str) -> bool {
        if path.trim().is_empty() {
            return false;
        }
        let mut updated = false;
        if let Some(mid) = message_id {
            for msg in &mut self.messages {
                if msg.id == mid && msg.attachment_path.as_deref() != Some(path) {
                    msg.attachment_path = Some(path.to_string());
                    updated = true;
                }
            }
            if let Some(pinned) = &mut self.pinned {
                if pinned.id == mid {
                    pinned.attachment_path = Some(path.to_string());
                }
            }
        }
        if updated {
            self.revision += 1;
        }
        updated
    }

    /// Appends one message to the open thread, updating an existing id in place and
    /// retaining at most [`MAX_MESSAGES`] newest messages (thread order is oldest-first).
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
            let excess = self.messages.len() - MAX_MESSAGES;
            self.messages.drain(..excess);
        }
        self.revision += 1;
    }

    /// Clears the active thread and returns freed heap capacity to the allocator.
    pub fn clear_chat(&mut self) {
        self.open_chat = None;
        self.open_title.clear();
        self.open_title.shrink_to_fit();
        self.messages.clear();
        self.messages.shrink_to_fit();
        self.draft.clear();
        self.draft.shrink_to_fit();
        self.loading_messages = false;
        self.loading_older = false;
        self.has_more_older = false;
        self.show_settings = false;
        self.reply_to = None;
        self.editing = None;
        self.menu_for = None;
        self.forward_for = None;
        self.pinned = None;
    }

    /// Removes one message by id from the open thread.
    pub fn remove_message(&mut self, id: &str) {
        let before = self.messages.len();
        self.messages.retain(|message| message.id != id);
        if self.messages.len() != before {
            self.revision += 1;
        }
    }

    /// Replaces one message by id (an edit, a sent message's final id).
    pub fn replace_message(&mut self, id: &str, value: &Value) {
        let Some(message) = message_of(value) else { return };
        if let Some(slot) = self.messages.iter_mut().find(|m| m.id == id) {
            *slot = message;
            self.revision += 1;
        }
    }

    /// Takes the reaction items of one message, from `telegram-message-reactions`.
    pub fn take_reactions(&mut self, id: &str, value: &Value) {
        let items: Vec<Reaction> = value["reactionItems"]
            .as_array()
            .map(|list| list.iter().filter_map(reaction_of).collect())
            .unwrap_or_default();
        if let Some(slot) = self.messages.iter_mut().find(|m| m.id == id) {
            slot.reactions = items;
            self.revision += 1;
        }
    }

    /// Takes the pinned message, from `telegram_get_chat_pinned_message`.
    pub fn take_pinned(&mut self, value: &Value) {
        let message = value.get("message").unwrap_or(value);
        self.pinned = message_of(message);
    }

    pub fn message(&self, id: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.id == id)
    }
}

fn reaction_of(value: &Value) -> Option<Reaction> {
    let count = value["count"].as_u64().unwrap_or(0) as u32;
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

fn chat_of(value: &Value) -> Option<Chat> {
    let id = value["id"].as_str()?.to_string();
    Some(Chat {
        id,
        title: flatten_line_breaks(value["title"].as_str().unwrap_or_default()),
        initials: value["initials"].as_str().unwrap_or_default().to_string(),
        favorite: value["favorite"].as_bool().unwrap_or(false),
        unread: value["unread"].as_u64().unwrap_or(0) as u32,
        muted: value["muted"].as_bool().unwrap_or(false),
        kind: value["kind"].as_str().unwrap_or_default().to_string(),
        photo_path: value["photoPath"].as_str().map(str::to_string),
        preview: flatten_line_breaks(value["preview"].as_str().unwrap_or_default()),
        time: value["time"].as_str().unwrap_or_default().to_string(),
        last_message_id: value["lastMessageId"].as_str().map(str::to_string),
        is_forum: value["isForum"].as_bool().unwrap_or(false),
        pinned_id: value["pinnedMessageId"].as_str().map(str::to_string),
    })
}

fn message_of(value: &Value) -> Option<Message> {
    let id = value["id"].as_str()?.to_string();
    let from = value["from"].as_str().unwrap_or_default().to_string();
    Some(Message {
        outgoing: from == "me",
        entities: value["entities"].as_array().cloned(),
        reactions: value["reactionItems"]
            .as_array()
            .map(|list| list.iter().filter_map(reaction_of).collect())
            .unwrap_or_default(),
        reply_to_id: value["replyToMessageId"].as_str().map(str::to_string),
        reply_to_sender: value["replyToSender"].as_str().map(str::to_string),
        reply_to_text: value["replyToText"].as_str().map(str::to_string),
        album: value["mediaAlbumId"].as_str().map(str::to_string),
        attachment: value["attachment"].as_str().map(str::to_string),
        attachment_kind: value["attachmentKind"].as_str().map(str::to_string),
        attachment_file_id: value["attachmentFileId"].as_i64().map(|v| v as i32),
        attachment_path: value["attachmentLocalPath"].as_str().map(str::to_string),
        attachment_width: value["attachmentWidth"].as_i64().map(|v| v as i32),
        attachment_height: value["attachmentHeight"].as_i64().map(|v| v as i32),
        pinned: value["isPinned"].as_bool().unwrap_or(false),
        id,
        from,
        text: value["text"].as_str().unwrap_or_default().to_string(),
        time: value["time"].as_str().unwrap_or_default().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_message_carries_reactions_reply_and_album() {
        let value = json!({
            "id": "42",
            "from": "Авари",
            "text": "hi",
            "time": "12:00",
            "replyToMessageId": "40",
            "replyToSender": "Авари",
            "replyToText": "earlier",
            "mediaAlbumId": "album-1",
            "isPinned": true,
            "reactionItems": [
                { "reactionType": "emoji", "emoji": "👍", "count": 3, "isChosen": true },
                { "reactionType": "custom_emoji", "customEmojiId": "5", "count": 1, "isChosen": false }
            ]
        });
        let message = message_of(&value).unwrap();
        assert_eq!(message.reply_to_id.as_deref(), Some("40"));
        assert_eq!(message.album.as_deref(), Some("album-1"));
        assert!(message.pinned);
        assert_eq!(message.reactions.len(), 2);
        assert_eq!(message.reactions[0].emoji.as_deref(), Some("👍"));
        assert!(message.reactions[0].chosen);
        assert!(message.reactions[1].custom);
    }

    #[test]
    fn outgoing_is_the_sender_me_and_ids_survive() {
        let message = message_of(&json!({ "id": "7", "from": "me", "text": "x" })).unwrap();
        assert!(message.outgoing);
        let chat = chat_of(&json!({ "id": "1", "title": "A", "initials": "A", "unread": 2, "muted": true })).unwrap();
        assert_eq!(chat.unread, 2);
        assert!(chat.muted);
    }

    #[test]
    fn push_message_caps_at_max_messages_retaining_newest_and_updates_in_place() {
        let mut model = Model::default();
        for i in 1..=(MAX_MESSAGES + 12) {
            model.push_message(&json!({ "id": i.to_string(), "from": "me", "text": format!("msg {i}") }));
        }
        assert_eq!(model.messages.len(), MAX_MESSAGES);
        assert_eq!(model.messages.first().map(|m| m.id.as_str()), Some("13"));
        assert_eq!(model.messages.last().map(|m| m.id.as_str()), Some("512"));

        // Pushing an existing id updates in place without evicting the oldest or duplicating.
        let rev_before = model.revision;
        model.push_message(&json!({ "id": "20", "from": "me", "text": "edited 20" }));
        assert_eq!(model.messages.len(), MAX_MESSAGES);
        assert_eq!(model.messages.first().map(|m| m.id.as_str()), Some("13"));
        assert_eq!(model.message("20").map(|m| m.text.as_str()), Some("edited 20"));
        assert_eq!(model.revision, rev_before + 1);
    }

    #[test]
    fn clear_chat_frees_thread_and_drops_vec_capacity() {
        let mut model = Model::default();
        model.open_chat = Some("chat-1".into());
        model.open_title = "Chat One".into();
        for i in 0..50 {
            model.push_message(&json!({ "id": i.to_string(), "from": "other", "text": "hello" }));
        }
        model.pinned = message_of(&json!({ "id": "99", "from": "other", "text": "pin" }));
        model.reply_to = Some("1".into());
        model.editing = Some("2".into());
        model.menu_for = Some("3".into());
        model.show_settings = true;
        model.draft = "unsent".into();

        model.clear_chat();
        assert!(model.open_chat.is_none());
        assert!(model.open_title.is_empty());
        assert_eq!(model.open_title.capacity(), 0);
        assert!(model.messages.is_empty());
        assert_eq!(model.messages.capacity(), 0);
        assert!(model.draft.is_empty());
        assert_eq!(model.draft.capacity(), 0);
        assert!(model.pinned.is_none());
        assert!(model.reply_to.is_none());
        assert!(model.editing.is_none());
        assert!(model.menu_for.is_none());
        assert!(!model.show_settings);
    }

    #[test]
    fn flatten_and_timestamp_formatting_cover_same_day_year_and_older() {
        assert_eq!(flatten_line_breaks("One\nTwo\r\nThree\n"), "One Two Three");
        let chat = chat_of(&json!({
            "id": "10",
            "title": "Group\nTitle",
            "preview": "Line 1\r\nLine 2",
            "favorite": true,
            "kind": "supergroup",
            "lastMessageId": "77",
        })).unwrap();
        assert_eq!(chat.title, "Group Title");
        assert_eq!(chat.preview, "Line 1 Line 2");
        assert!(chat.favorite);
        assert_eq!(chat.kind, "supergroup");
        assert_eq!(chat.last_message_id.as_deref(), Some("77"));

        let sample_secs = 1_700_000_000i64;
        let dt = LocalTime::from_unix_secs(sample_secs).unwrap();
        let expected_hm = format!("{:02}:{:02}", dt.h, dt.m);
        assert_eq!(format_timestamp("1700000000", dt), expected_hm);

        let same_year = LocalTime { day: if dt.day == 1 { 2 } else { 1 }, ..dt };
        let expected_dm = format!("{:02}.{:02}", dt.day, dt.month);
        assert_eq!(format_timestamp("1700000000", same_year), expected_dm);

        let next_year = LocalTime { year: dt.year + 1, ..dt };
        let expected_dmy = format!("{:02}.{:02}.{:02}", dt.day, dt.month, dt.year.rem_euclid(100));
        assert_eq!(format_timestamp("1700000000", next_year), expected_dmy);
        assert_eq!(format_timestamp("12:34", dt), "12:34");
    }

    #[test]
    fn drafts_are_capped_at_max_drafts_and_older_messages_prepend_without_duplicates() {
        let mut model = Model::default();
        for i in 0..(MAX_DRAFTS + 4) {
            model.save_draft(&format!("chat-{i}"), &format!("draft {i}"));
        }
        assert_eq!(model.drafts.len(), MAX_DRAFTS);
        assert_eq!(model.take_draft("chat-0"), "");
        assert_eq!(model.take_draft(&format!("chat-{}", MAX_DRAFTS + 3)), format!("draft {}", MAX_DRAFTS + 3));

        model.take_messages(&json!([
            { "id": "10", "from": "other", "text": "ten" },
            { "id": "11", "from": "me", "text": "eleven" }
        ]));
        let added = model.prepend_older_messages(&json!([
            { "id": "8", "from": "other", "text": "eight" },
            { "id": "10", "from": "other", "text": "dup" }
        ]));
        assert_eq!(added, 1);
        assert_eq!(model.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["8", "10", "11"]);
    }

    #[test]
    fn lazy_worker_states_sleeping_and_starting_are_recognized() {
        let mut model = Model::default();
        model.take_status(&json!({ "connectionState": "sleeping", "authState": "sleeping" }));
        assert_eq!(model.connection, "sleeping");
        assert!(model.is_lazy_booting());

        model.take_status(&json!({ "connectionState": "starting", "authState": "starting" }));
        assert_eq!(model.connection, "starting");
        assert!(model.is_lazy_booting());

        model.take_status(&json!({ "connectionState": "ready", "authState": "Ready" }));
        assert!(!model.is_lazy_booting());
    }
}
