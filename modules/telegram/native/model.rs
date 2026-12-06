//! The panel's model: the chats, the open chat's messages and the composer's draft, held in an
//! `Rc<RefCell<..>>` the widget and the layout closures share (`r[shell.widget-contract]`).

use serde_json::Value;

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
}

/// The panel's reactive state. The widget owns it in an `Rc<RefCell<..>>`, so the layout's
/// `virtual_rows` closures can read it while the widget's handlers write it.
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
    /// Bumped by every fetch answer, so `virtual_rows_version` re-keys the rows.
    pub revision: u64,
}

impl Model {
    pub fn chat(&self, id: &str) -> Option<&Chat> {
        self.chats.iter().find(|chat| chat.id == id)
    }

    pub fn open_chat(&self) -> Option<&Chat> {
        self.open_chat.as_deref().and_then(|id| self.chat(id))
    }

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

    /// Appends one message to the open thread, ignoring a duplicate id.
    pub fn push_message(&mut self, value: &Value) {
        let Some(message) = message_of(value) else { return };
        if message.id.is_empty() || self.messages.iter().any(|m| m.id == message.id) {
            return;
        }
        self.messages.push(message);
        self.revision += 1;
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
    })
}

fn message_of(value: &Value) -> Option<Message> {
    let id = value["id"].as_str()?.to_string();
    let from = value["from"].as_str().unwrap_or_default().to_string();
    Some(Message {
        outgoing: from == "me",
        entities: value["entities"].as_array().cloned(),
        id,
        from,
        text: value["text"].as_str().unwrap_or_default().to_string(),
        time: value["time"].as_str().unwrap_or_default().to_string(),
    })
}
