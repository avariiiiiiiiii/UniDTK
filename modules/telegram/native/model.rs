//! The panel's model: the chats, the open chat's messages and the composer's draft, held in an
//! `Rc<RefCell<..>>` the widget and the layout closures share (`r[shell.widget-contract]`).

use serde_json::Value;

pub const MAX_MESSAGES: usize = 500;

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
    pub unread: u32,
    pub muted: bool,
    pub photo_path: Option<String>,
    pub preview: String,
    pub time: String,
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
    /// A `long` read is in flight: the list shows its spinner instead of a stale state.
    pub loading_chats: bool,
    /// A thread fetch is in flight.
    pub loading_messages: bool,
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
    /// The pinned message of the open chat.
    pub pinned: Option<Message>,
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
        self.revision += 1;
        self.loading_messages = false;
        self.error = None;
    }

    pub fn take_status(&mut self, value: &Value) {
        self.connection = value["connectionState"].as_str().unwrap_or_default().to_string();
        self.auth_state = value["authState"].as_str().unwrap_or_default().to_string();
        let active = value["activeAccountId"].as_str().unwrap_or_default();
        self.account = value["accounts"]
            .as_array()
            .and_then(|list| list.iter().find(|account| account["id"].as_str() == Some(active)))
            .and_then(|account| account["name"].as_str())
            .map(str::to_string)
            .or_else(|| value["accounts"].as_array().and_then(|list| list.first()).and_then(|account| account["name"].as_str()).map(str::to_string));
        self.revision += 1;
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
        self.show_settings = false;
        self.reply_to = None;
        self.editing = None;
        self.menu_for = None;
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
        title: value["title"].as_str().unwrap_or_default().to_string(),
        initials: value["initials"].as_str().unwrap_or_default().to_string(),
        unread: value["unread"].as_u64().unwrap_or(0) as u32,
        muted: value["muted"].as_bool().unwrap_or(false),
        photo_path: value["photoPath"].as_str().map(str::to_string),
        preview: value["preview"].as_str().unwrap_or_default().to_string(),
        time: value["time"].as_str().unwrap_or_default().to_string(),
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
}
