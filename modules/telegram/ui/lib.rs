//! Telegram's native half (`r[modules.vertical-slice]`): symmetric collapsed avatar dock strip
//! that morphs into a two-pane desktop messenger surface backed by the lazy `unidtk-tg-worker`
//! TDLib bridge (`r[modules.contract-only]`).

mod editing;
mod context;
mod interaction;
mod model;
mod reads;
#[cfg(test)]
mod visual_tests;
mod player;
mod rich;
mod view;
mod voice_player;

use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rune::el::{el, El};
use rune::{Key, TextEdit};
use serde_json::{json, Value};
use unidtk_ui::widget::{Act, Init, Placement, Surface, SurfaceAnchor, SurfaceSize, View, Widget, WidgetType};

use model::{
    build_mention_entities, extract_mention_at_end, file_name_of, flatten_line_breaks, ChatListTab,
    ConfirmAction, ForumTopic, Lightbox, Member, Model, PendingMention, ProxyKind, Reaction,
    StorageStats,
};

pub(crate) const PANEL_W: f32 = 780.0;
pub(crate) const PANEL_H: f32 = 620.0;
pub(crate) const SIDEBAR_W: f32 = 256.0;
/// The right pane's local rectangle inside the 780 x 620 Telegram panel.
pub(crate) const MAIN_X: f32 = SIDEBAR_W + 1.0;
pub(crate) const MAIN_RECT: Placement = Placement { x: MAIN_X, y: 0.0, w: PANEL_W - MAIN_X, h: PANEL_H };
pub(crate) const MAIN_W: f32 = PANEL_W - MAIN_X;
pub(crate) const CONFIRM_W: f32 = 300.0;
pub(crate) const CONFIRM_H: f32 = 164.0;
pub(crate) const CONFIRM_RECT: Placement = Placement { x: (PANEL_W - CONFIRM_W) * 0.5, y: (PANEL_H - CONFIRM_H) * 0.5, w: CONFIRM_W, h: CONFIRM_H };
pub(crate) const ACCOUNT_W: f32 = 240.0;
pub(crate) const CHAT_MENU_W: f32 = 214.0;
pub(crate) const CHAT_MENU_H: f32 = 171.0;
pub(crate) const MESSAGE_MENU_W: f32 = 232.0;
pub(crate) const FORWARD_RECT: Placement = Placement { x: (PANEL_W - 300.0) * 0.5, y: 90.0, w: 300.0, h: 340.0 };
pub(crate) const PLAYER_W: f32 = 540.0;
pub(crate) const MAX_CHATS: usize = 200;
pub(crate) const QUICK_REACTIONS: [&str; 6] = ["👍", "❤️", "🔥", "😂", "😮", "🙏"];

const READ_WAIT: Duration = Duration::from_secs(12);
const LAZY_READ_WAIT: Duration = Duration::from_secs(25);
const DOWNLOAD_WAIT: Duration = Duration::from_secs(25);
const SEND_WAIT: Duration = Duration::from_secs(15);
const OPTIMIZE_WAIT: Duration = Duration::from_secs(30);
/// Multi-page TDLib pin fetches for chats with many or very old pins can take several
/// server round-trips; the UI waits longer than an ordinary read so they never time out.
const PIN_WAIT: Duration = Duration::from_secs(30);
const TYPING_THROTTLE: Duration = Duration::from_secs(4);
const PEER_ACTION_TTL: Duration = Duration::from_secs(6);
const MAX_DOWNLOAD_IN_FLIGHT: usize = 2;
const MAX_REPLY_FETCH: usize = 6;
/// Newest pinned messages the bar pages through; the worker clamps this to its own ceiling
/// and paginates past empty intermediate TDLib pages, so very old pins stay reachable.
const PIN_LIMIT: u32 = 500;

pub static WIDGET: WidgetType = WidgetType {
    id: "telegram",
    events: &[
        "telegram-connection-state",
        "telegram-status-update",
        "telegram-chat-update",
        "telegram-topic-update",
        "telegram-access-update",
        "telegram-folders-update",
        "telegram-chat-read-outbox",
        "telegram-chat-action",
        "telegram-user-status",
        "telegram-message-new",
        "telegram-message-edited",
        "telegram-message-deleted",
        "telegram-message-sent",
        "telegram-message-send-failed",
        "telegram-message-reactions",
        "telegram-message-pinned",
        "telegram-chat-meta",
        "telegram-attachment-ready",
        "telegram-open-uri",
    ],
    make,
    settings: None,
    overlay_only: false,
};

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Telegram::default())
}

/// Wraps a payload for backend `module_commands!` entries taking `request: Telegram*Request`.
#[inline]
pub(crate) fn req(body: Value) -> Value {
    json!({ "request": body })
}

pub(crate) fn send_message_args(
    chat_id: &str,
    text: &str,
    reply_to: Option<&str>,
    thread_id: Option<i64>,
    entities: Vec<Value>,
) -> Value {
    let mut body = json!({ "chatId": chat_id, "text": text });
    if let Some(reply) = reply_to {
        body["replyToMessageId"] = json!(reply);
    }
    if let Some(tid) = thread_id.filter(|&id| id != 0) {
        body["messageThreadId"] = json!(tid);
    }
    if !entities.is_empty() {
        body["entities"] = json!(entities);
    }
    req(body)
}

pub(crate) fn send_attachment_args(
    chat_id: &str,
    path: &str,
    caption: &str,
    reply_to: Option<&str>,
    thread_id: Option<i64>,
) -> Value {
    let mut body = json!({ "chatId": chat_id, "path": path });
    if !caption.is_empty() {
        body["caption"] = json!(caption);
    }
    if let Some(reply) = reply_to {
        body["replyToMessageId"] = json!(reply);
    }
    if let Some(tid) = thread_id.filter(|&id| id != 0) {
        body["messageThreadId"] = json!(tid);
    }
    req(body)
}

fn apply_reply_quote(args: &mut Value, reply_to: Option<&str>, quote: Option<&(String, usize)>) {
    if reply_to.is_some() {
        if let Some((text, position)) = quote {
            if let Some(request) = args.get_mut("request").and_then(Value::as_object_mut) {
                request.insert("replyQuote".into(), json!(text));
                request.insert("replyQuotePosition".into(), json!(position));
            }
        }
    }
}

pub(crate) fn edit_message_args(chat_id: &str, message_id: &str, text: &str) -> Value {
    req(json!({ "chatId": chat_id, "messageId": message_id, "text": text }))
}

pub(crate) fn delete_messages_args(chat_id: &str, message_id: &str, revoke: bool) -> Value {
    req(json!({ "chatId": chat_id, "messageIds": [message_id], "revoke": revoke }))
}

pub(crate) fn set_reaction_args(
    chat_id: &str,
    message_id: &str,
    emoji: Option<&str>,
    custom_emoji_id: Option<&str>,
    remove: bool,
) -> Value {
    let mut body = json!({ "chatId": chat_id, "messageId": message_id, "remove": remove });
    if let Some(cid) = custom_emoji_id {
        body["reactionType"] = json!("custom_emoji");
        body["customEmojiId"] = json!(cid);
    } else if let Some(em) = emoji {
        body["emoji"] = json!(em);
    }
    req(body)
}

pub(crate) fn forward_messages_args(from_chat_id: &str, to_chat_id: &str, message_id: &str) -> Value {
    req(json!({ "fromChatId": from_chat_id, "toChatId": to_chat_id, "messageIds": [message_id] }))
}

pub(crate) fn pin_message_args(chat_id: &str, message_id: &str) -> Value {
    req(json!({ "chatId": chat_id, "messageId": message_id }))
}

/// A delayed composer reply belongs to the account, chat and topic that started it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerTarget {
    account: String,
    chat: String,
    thread: Option<i64>,
}

impl ComposerTarget {
    // TDLib represents the General topic with id 0, not as the flat chat timeline.
    fn scope_thread(id: Option<i64>, is_topic: bool) -> Option<i64> {
        id.or(is_topic.then_some(0))
    }

    fn capture(model: &Model) -> Option<Self> {
        if model.show_topics {
            return None;
        }
        Some(Self {
            account: model.active_account_id.clone(),
            chat: model.open_chat.clone()?,
            thread: Self::scope_thread(model.open_thread_id, model.open_thread_title.is_some()),
        })
    }

    fn is_current(&self, model: &Model) -> bool {
        !model.show_topics
            && self.account == model.active_account_id
            && model.open_chat.as_deref() == Some(self.chat.as_str())
            && self.thread == Self::scope_thread(model.open_thread_id, model.open_thread_title.is_some())
    }
}

#[derive(Default)]
struct DownloadQueue {
    pending: VecDeque<(u64, String, i32, bool)>,
    in_flight: HashSet<(u64, i32)>,
    generation: u64,
    intent: Option<(String, i32)>,
}

impl DownloadQueue {
    fn clear_for_chat(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.intent = None;
    }

    fn enqueue(&mut self, requested: &HashSet<i32>, msg_id: &str, file_id: i32, open_after: bool) {
        let key = (self.generation, file_id);
        if open_after {
            self.intent = Some((msg_id.to_string(), file_id));
            if self.in_flight.contains(&key) {
                // A background photo load already started. Its reply opens the
                // photo only if this explicit click is still the latest intent.
                return;
            }
            if let Some(pos) = self.pending.iter().position(|(gen, _, fid, _)| (*gen, *fid) == key) {
                self.pending.remove(pos);
            }
            self.pending.push_front((self.generation, msg_id.to_string(), file_id, true));
            return;
        }
        if requested.contains(&file_id)
            || self.in_flight.contains(&key)
            || self.pending.iter().any(|(gen, _, fid, _)| (*gen, *fid) == key)
        {
            return;
        }
        self.pending.push_back((self.generation, msg_id.to_string(), file_id, false));
    }

    fn pop_ready(&mut self, requested: &mut HashSet<i32>) -> Option<(u64, String, i32, bool)> {
        while self.in_flight.len() < MAX_DOWNLOAD_IN_FLIGHT {
            let (gen, msg_id, fid, open_after) = self.pending.pop_front()?;
            if gen != self.generation || !requested.insert(fid) {
                continue;
            }
            self.in_flight.insert((gen, fid));
            return Some((gen, msg_id, fid, open_after));
        }
        None
    }

    fn finish(
        &mut self, requested: &mut HashSet<i32>, gen: u64, fid: i32, ok: bool,
    ) -> Option<String> {
        self.in_flight.remove(&(gen, fid));
        if gen != self.generation {
            return None;
        }
        if !ok {
            requested.remove(&fid);
        }
        if self.intent.as_ref().is_some_and(|(_, wanted)| *wanted == fid) {
            self.intent.take().map(|(msg_id, _)| msg_id)
        } else {
            None
        }
    }
}

enum PendingOpen {
    Forum {
        chat_id: String,
        title: String,
    },
    Thread {
        chat_id: String,
        title: String,
        thread_id: Option<i64>,
        thread_title: Option<String>,
    },
}

#[derive(Default)]
pub(crate) struct Telegram {
    pub(crate) model: Rc<RefCell<Model>>,
    pub(crate) draft: TextEdit,
    edit_state: editing::EditState,
    pub(crate) search: TextEdit,
    pub(crate) thread_search: TextEdit,
    pub(crate) topic_search: TextEdit,
    topic_due: Option<Instant>,
    topic_seq: u64,
    account_epoch: u64,
    pub(crate) forward_search: TextEdit,
    pub(crate) auth_input: TextEdit,
    pub(crate) auth_extra: TextEdit,
    pub(crate) cfg_api_id: TextEdit,
    pub(crate) cfg_api_hash: TextEdit,
    pub(crate) cfg_tdjson: TextEdit,
    pub(crate) cfg_proxy_host: TextEdit,
    pub(crate) cfg_proxy_port: TextEdit,
    pub(crate) chat_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) tabs_scroll: Rc<Cell<(f32, f32)>>,
    pub(crate) thread_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) topics_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) settings_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) auto_load_older: Rc<Cell<bool>>,
    view_request: u64,
    menu_anchor: context::MenuState,
    /// Snapshots drawn while a panel popup folds back into its origin.
    last_chat_menu: Option<String>,
    last_menu_id: Option<String>,
    last_forward: Option<String>,
    last_confirm: Option<ConfirmAction>,
    last_lightbox: Option<Lightbox>,
    last_mentions: Vec<Member>,
    /// The main pane as it was before a pane transition started: drawn underneath the
    /// unfolding clip until the morph settles, so no blank gap shows while the new pane
    /// expands over it (`r[motion.clip-morph]`).
    prev_main: RefCell<Option<Model>>,
    /// The chat-list tab drawn underneath an unfolding folder-tab switch.
    prev_tab: Cell<Option<ChatListTab>>,
    /// Scroll offset of the underlay chat list (kept apart from the live list's).
    prev_chat_offset: Rc<Cell<(f32, f32)>>,
    /// The previous playback kept alive briefly so the player overlay can fold away.
    player_closing: Option<(player::Playback, Instant)>,
    reads: reads::ReadTracker,
    interaction: interaction::Interaction,
    chats_dirty: bool,
    chats_stale: bool,
    archive_reload_on_ready: bool,
    folder_reload_on_ready: Option<i32>,
    search_dirty_at: Option<Instant>,
    search_seq: u64,
    thread_search_seq: u64,
    jump_seq: u64,
    older_seq: u64,
    mention_dirty_at: Option<Instant>,
    mention_seq: u64,
    last_typing_sent: Option<Instant>,
    pub(crate) sending: bool,
    pub(crate) picking_file: bool,
    pub(crate) auth_busy: bool,
    busy: bool,
    downloads: DownloadQueue,
    player: Option<player::Playback>,
    /// The one inline clip (voice note or video note) playing inside a message row.
    /// Dropped on chat/account switches, panel close and modal-player opens; starting
    /// another clip drops the previous one (`r[shell.wake-schedule]`: it wakes only
    /// while loading or playing).
    pub(crate) inline_media: Option<voice_player::InlineMedia>,
    ui_open_sent: Cell<Option<bool>>,
    pending_open_retry: Option<PendingOpen>,
    panel_rendered: Cell<bool>,
    pending_close: Cell<bool>,
    clear_draft_pending: Cell<bool>,
}

impl Telegram {
    fn next_request(&mut self) -> u64 {
        self.menu_anchor.clear();
        self.reads.reset();
        self.player = None;
        self.inline_media = None;
        self.interaction.reset();
        self.topic_due = None;
        self.view_request = self.view_request.wrapping_add(1);
        self.view_request
    }

    /// Local target box of the account popover, matching `account_popover`'s fixed rows.
    pub(crate) fn account_popover_rect(&self) -> Placement {
        let n = self.model.borrow().accounts.len().max(1) as f32;
        Placement { x: 8.0, y: 48.0, w: ACCOUNT_W, h: 47.0 + n * 42.0 }
    }

    pub(crate) fn chat_menu_rect(&self) -> Placement {
        let (x, y) = self.menu_anchor.position(PANEL_W, PANEL_H, CHAT_MENU_W, CHAT_MENU_H, (PANEL_W - 226.0, 46.0));
        Placement { x, y, w: CHAT_MENU_W, h: CHAT_MENU_H }
    }

    pub(crate) fn message_menu_height(&self, m: &Model, id: &str) -> f32 {
        let Some(message) = m.message(id) else { return 76.0; };
        let rights = &self.interaction;
        let copy = self.can_copy_message(m, message);
        let reply = rights.may(id, "can_be_replied") && m.can_post != Some(false);
        let forward = rights.may(id, "can_be_forwarded");
        let edit = rights.may(id, "can_be_edited") && message.outgoing && !message.text.is_empty()
            && message.attachment_kind.is_none() && m.can_edit_existing != Some(false);
        let pin = rights.may(id, "can_be_pinned");
        let self_delete = rights.may(id, "can_be_deleted_only_for_self");
        let all_delete = rights.may(id, "can_be_deleted_for_all_users");
        let retry = message.outgoing && message.can_retry && message.sending_state.as_deref() == Some("failed");
        let checking = rights.checking;
        let actions = [copy, reply, forward, edit, pin, self_delete, all_delete, retry, checking]
            .into_iter().filter(|enabled| *enabled).count();
        60.0 + 30.0 * actions as f32 + if self_delete || all_delete { 3.0 } else { 0.0 }
    }

    pub(crate) fn message_menu_rect(&self) -> Placement {
        let model = self.model.borrow();
        let id = model.menu_for.clone().or_else(|| self.last_menu_id.clone()).unwrap_or_default();
        let h = self.message_menu_height(&model, &id);
        let (x, y) = self.menu_anchor.position(PANEL_W, PANEL_H, MESSAGE_MENU_W, h, (PANEL_W - 246.0, 62.0));
        Placement { x, y, w: MESSAGE_MENU_W, h }
    }

    fn transition_main(&mut self, origin_key: Option<&str>, act: &mut Act<'_>) {
        let target = MAIN_RECT;
        let raw_origin = origin_key
            .and_then(|k| self.menu_anchor.local_rect(k))
            .unwrap_or(Placement { x: target.x - 48.0, y: 84.0, w: 48.0, h: 42.0 });
        // Project off-pane triggers (sidebar chat rows, top buttons) onto the nearest edge of
        // `MAIN_RECT` at the exact trigger band while preserving in-pane triggers (forum topic
        // rows) at their exact drawn rectangle (`r[motion.clip-morph]`).
        let origin = unidtk_ui::surface::project_origin(raw_origin, target);
        let snapshot = {
            let m = self.model.borrow();
            (m.open_chat.is_some() || m.show_settings).then(|| m.snapshot_main_pane())
        };
        *self.prev_main.borrow_mut() = snapshot;
        act.open_unfold("tg-main", target, origin, 12.0, 0.0);
    }

    pub(crate) fn transition_chat_list(&mut self, origin_key: Option<&str>, act: &mut Act<'_>) {
        let target = self
            .menu_anchor
            .local_rect("telegram-chat-scroll")
            .unwrap_or(Placement { x: 0.0, y: 140.0, w: SIDEBAR_W, h: PANEL_H - 140.0 });
        let raw_origin = origin_key
            .and_then(|k| self.menu_anchor.local_rect(k))
            .unwrap_or(Placement { x: 8.0, y: target.y - 30.0, w: 48.0, h: 26.0 });
        let origin = unidtk_ui::surface::project_origin(raw_origin, target);
        act.open_unfold("tg-chat-list", target, origin, 9.0, 0.0);
    }

    pub(crate) fn dismiss_accounts(&mut self, act: &mut Act<'_>) {
        if self.model.borrow().show_accounts {
            self.model.borrow_mut().show_accounts = false;
            act.close_popup("tg-accounts");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_chat_menu(&mut self, act: &mut Act<'_>) {
        let id = self.model.borrow_mut().chat_menu_for.take();
        if let Some(id) = id {
            self.last_chat_menu = Some(id);
            act.close_popup("tg-chat-menu");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_message_menu(&mut self, act: &mut Act<'_>) {
        let id = self.model.borrow_mut().menu_for.take();
        if let Some(id) = id {
            self.last_menu_id = Some(id);
            act.close_popup("tg-message-menu");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_forward(&mut self, act: &mut Act<'_>) {
        let id = self.model.borrow_mut().forward_for.take();
        if let Some(id) = id {
            self.last_forward = Some(id);
            act.close_popup("tg-forward");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_confirm(&mut self, act: &mut Act<'_>) {
        let confirm = self.model.borrow_mut().confirm.take();
        if let Some(confirm) = confirm {
            self.last_confirm = Some(confirm);
            act.close_popup("tg-confirm");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_lightbox(&mut self, act: &mut Act<'_>) {
        let lb = self.model.borrow_mut().lightbox.take();
        if let Some(lb) = lb {
            self.last_lightbox = Some(lb);
            act.close_popup("tg-lightbox");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_mentions(&mut self, act: &mut Act<'_>) {
        let had = {
            let mut m = self.model.borrow_mut();
            let had = m.mention_query.take().is_some();
            if had {
                self.last_mentions = m.members.clone();
                m.members.clear();
            }
            had
        };
        if had {
            act.close_popup("tg-mention");
            act.redraw();
        }
    }

    pub(crate) fn dismiss_player(&mut self, act: &mut Act<'_>) {
        if let Some(mut playback) = self.player.take() {
            playback.pause_for_close();
            self.player_closing = Some((playback, Instant::now()));
            act.close_popup("tg-player");
            act.redraw();
        }
    }

    /// Folds every open panel popup before a route change; their content snapshots stay
    /// available to `view` until the close morph finishes.
    fn dismiss_panel_popups(&mut self, act: &mut Act<'_>) {
        if self.player.is_some() {
            self.dismiss_player(act);
        }
        if self.model.borrow().show_accounts {
            self.model.borrow_mut().show_accounts = false;
            act.close_popup("tg-accounts");
        }
        let (chat, msg, fwd, confirm, lb) = {
            let mut m = self.model.borrow_mut();
            (m.chat_menu_for.take(), m.menu_for.take(), m.forward_for.take(), m.confirm.take(), m.lightbox.take())
        };
        if let Some(id) = chat { self.last_chat_menu = Some(id); act.close_popup("tg-chat-menu"); }
        if let Some(id) = msg { self.last_menu_id = Some(id); act.close_popup("tg-message-menu"); }
        if let Some(id) = fwd { self.last_forward = Some(id); act.close_popup("tg-forward"); }
        if let Some(c) = confirm { self.last_confirm = Some(c); act.close_popup("tg-confirm"); }
        if let Some(lb) = lb { self.last_lightbox = Some(lb); act.close_popup("tg-lightbox"); }
        if self.model.borrow().mention_query.is_some() {
            self.dismiss_mentions(act);
        }
    }

    pub(crate) fn load_chats(&mut self, act: &mut Act<'_>) {
        if self.model.borrow().loading_chats {
            return;
        }
        self.model.borrow_mut().loading_chats = true;
        let epoch = self.account_epoch;
        act.call_within::<Telegram>("telegram_chats", json!({}), READ_WAIT, move |t, result, act| {
            if t.account_epoch != epoch { return; }
            match result {
                Ok(value) => t.model.borrow_mut().take_chats(&value),
                Err(error) => {
                    let mut m = t.model.borrow_mut();
                    m.loading_chats = false;
                    m.error = Some(error);
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn load_archive(&mut self, act: &mut Act<'_>) {
        if self.model.borrow().loading_archive {
            return;
        }
        if self.model.borrow().is_lazy_booting() {
            self.archive_reload_on_ready = true;
        }
        self.model.borrow_mut().loading_archive = true;
        let epoch = self.account_epoch;
        act.call_within::<Telegram>("telegram_chats_archive", json!({}), READ_WAIT, move |t, result, act| {
            if t.account_epoch != epoch { return; }
            match result {
                Ok(value) => t.model.borrow_mut().take_archived_chats(&value),
                Err(error) => {
                    let mut m = t.model.borrow_mut();
                    m.loading_archive = false;
                    m.error = Some(format!("Архив: {error}"));
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn load_folders(&mut self, act: &mut Act<'_>) {
        let epoch = self.account_epoch;
        act.call_within::<Telegram>("telegram_folders", json!({}), READ_WAIT, move |t, result, act| {
            if t.account_epoch != epoch { return; }
            if let Ok(value) = result {
                t.model.borrow_mut().take_folders(&value);
                act.redraw();
            }
        });
    }

    pub(crate) fn load_folder_chats(&mut self, folder_id: i32, act: &mut Act<'_>) {
        if self.model.borrow().loading_folder == Some(folder_id) {
            return;
        }
        let booting = self.model.borrow().is_lazy_booting() || !self.model.borrow().authorized;
        if booting {
            self.folder_reload_on_ready = Some(folder_id);
        }
        self.model.borrow_mut().loading_folder = Some(folder_id);
        let timeout = if booting { LAZY_READ_WAIT } else { READ_WAIT };
        let epoch = self.account_epoch;
        act.call_within::<Telegram>(
            "telegram_chats_folder",
            json!({ "folderId": folder_id }),
            timeout,
            move |t, result, act| {
                if t.account_epoch != epoch { return; }
                match result {
                    Ok(value) => {
                        let empty = value.as_array().is_some_and(|a| a.is_empty());
                        let still_booting = {
                            let m = t.model.borrow();
                            booting && (!m.authorized || m.is_lazy_booting())
                        };
                        if empty && still_booting {
                            t.folder_reload_on_ready = Some(folder_id);
                        } else {
                            t.model.borrow_mut().take_folder_chats(folder_id, &value);
                        }
                    }
                    Err(error) => {
                        let mut m = t.model.borrow_mut();
                        if m.loading_folder == Some(folder_id) {
                            m.loading_folder = None;
                        }
                        m.error = Some(format!("Папка: {error}"));
                    }
                }
                act.redraw();
            },
        );
        act.redraw();
    }

    fn apply_status(&mut self, status: &Value) {
        let switched = {
            let m = self.model.borrow();
            !m.active_account_id.is_empty() && status["activeAccountId"].as_str()
                .is_some_and(|id| id != m.active_account_id)
        };
        if switched {
            self.account_epoch = self.account_epoch.wrapping_add(1);
            self.close_chat(None);
            self.search_seq = self.search_seq.wrapping_add(1);
            self.search_dirty_at = None;
            self.search.replace_text("");
            self.folder_reload_on_ready = None;
            self.archive_reload_on_ready = false;
            self.chats_dirty = true;
        }
        self.model.borrow_mut().take_status(status);
    }

    pub(crate) fn load_status(&mut self, act: &mut Act<'_>) {
        let epoch = self.account_epoch;
        act.call_within::<Telegram>("telegram_status", json!({}), READ_WAIT, move |t, result, act| {
            if t.account_epoch != epoch { return; }
            if let Ok(value) = result {
                t.apply_status(&value);
            }
            act.redraw();
        });
    }

    pub(crate) fn set_tab(&mut self, tab: ChatListTab, act: &mut Act<'_>) {
        let changed = self.model.borrow().active_tab != tab;
        let key = match tab {
            ChatListTab::All => "telegram-tab:all".to_string(),
            ChatListTab::Folder(id) => format!("telegram-tab:folder:{id}"),
            ChatListTab::Archive => "telegram-tab:archive".to_string(),
        };
        if changed {
            self.dismiss_panel_popups(act);
            // The previous tab's list stays drawn underneath the unfolding clip.
            self.prev_tab.set(Some(self.model.borrow().active_tab));
            self.transition_chat_list(Some(&key), act);
        }
        act.tx.scroll_into_view_in("telegram-folder-tabs", key);
        {
            let mut m = self.model.borrow_mut();
            m.active_tab = tab;
            m.chat_menu_for = None;
            m.revision += 1;
        }
        self.chat_offset.set((0.0, 0.0));
        act.tx.scroll_to_y("telegram-chat-scroll", 0.0);
        match tab {
            ChatListTab::Archive => self.load_archive(act),
            ChatListTab::Folder(fid) => self.load_folder_chats(fid, act),
            ChatListTab::All => act.redraw(),
        }
    }

    fn notify_ui_open(&self, open: bool, act: &mut Act<'_>) {
        if self.ui_open_sent.get() != Some(open) {
            self.ui_open_sent.set(Some(open));
            act.send("telegram_set_ui_open", json!({ "open": open }));
        }
    }

    fn notify_backend_close_chat(&self, chat_id: Option<String>, act: &mut Act<'_>) {
        if let Some(cid) = chat_id {
            act.send("telegram_close_chat", json!({ "chatId": cid }));
        }
    }

    pub(crate) fn open_saved_messages(&mut self, act: &mut Act<'_>) {
        let saved = self.model.borrow().saved_chat_id();
        if let Some(id) = saved {
            let row_key = format!("telegram-chat:{id}");
            let key = if self.menu_anchor.local_rect(&row_key).is_some() { row_key } else { "telegram-saved-btn".to_string() };
            self.dismiss_panel_popups(act);
            self.transition_main(Some(&key), act);
            self.open_chat_inner(id, "Избранное".into(), act);
        } else {
            act.toast("Избранное станет доступно после подключения");
        }
    }

    pub(crate) fn open_chat(&mut self, id: String, title: String, act: &mut Act<'_>) {
        let row_key = format!("telegram-chat:{id}");
        let strip_key = format!("telegram-strip:{id}");
        let origin_key = if self.menu_anchor.local_rect(&row_key).is_some() { row_key } else { strip_key };
        self.dismiss_panel_popups(act);
        self.transition_main(Some(&origin_key), act);
        self.open_chat_inner(id, title, act);
    }

    fn open_chat_inner(&mut self, id: String, title: String, act: &mut Act<'_>) {
        self.notify_ui_open(true, act);
        self.model.borrow_mut().topic_return = None;
        let is_forum = self
            .model
            .borrow()
            .find_chat(&id)
            .is_some_and(|c| c.is_forum);
        let is_saved = self.model.borrow().is_saved_chat(&id);
        let display_title = if is_saved { "Избранное".into() } else { title };
        let lazy_booting = self.model.borrow().is_lazy_booting();
        if is_forum {
            self.open_forum_inner(id, display_title, lazy_booting, act);
            return;
        }
        let timeout = if lazy_booting { LAZY_READ_WAIT } else { READ_WAIT };
        self.open_thread_inner(id, display_title, None, None, timeout, lazy_booting, act);
    }

    fn open_forum_inner(&mut self, id: String, title: String, allow_retry: bool, act: &mut Act<'_>) {
        self.open_topic_list(id, title, false, allow_retry, act);
    }

    fn open_topic_list(&mut self, id: String, title: String, linked_only: bool, allow_retry: bool, act: &mut Act<'_>) {
        self.next_request();
        let prev_chat = self.model.borrow().open_chat.clone();
        if prev_chat.as_deref() != Some(id.as_str()) {
            self.notify_backend_close_chat(prev_chat, act);
        }
        self.persist_composer_draft();
        self.draft.replace_text("");
        self.pending_close.set(false);
        self.pending_open_retry = None;
        self.downloads.clear_for_chat();
        {
            let mut m = self.model.borrow_mut();
            m.clear_chat();
            m.show_settings = false;
            m.show_accounts = false;
            m.chat_menu_for = None;
            m.open_chat = Some(id.clone());
            m.open_title = flatten_line_breaks(&title);
            m.show_topics = true;
            m.linked_only = linked_only;
            m.error = None;
        }
        self.topic_search.replace_text("");
        self.topics_offset.set((0.0, 0.0));
        act.tx.scroll_to_y("telegram-topics-scroll", 0.0);
        act.send("telegram_open_chat", json!({ "chatId": id }));
        self.load_topics(false, allow_retry, act);
    }

    fn show_topic_list(&mut self, linked_only: bool, act: &mut Act<'_>) {
        let (id, title) = {
            let m = self.model.borrow();
            let Some(id) = m.open_chat.clone() else { return };
            (id, m.open_title.clone())
        };
        self.dismiss_panel_popups(act);
        self.transition_main(Some(if linked_only { "telegram-linked-chats" } else { "telegram-open-topics" }), act);
        let parent = self.model.borrow_mut().topic_return.take();
        self.open_topic_list(id, title, linked_only, false, act);
        self.model.borrow_mut().topic_return = parent;
    }

    fn open_all_messages(&mut self, act: &mut Act<'_>) {
        let (chat_id, title) = {
            let m = self.model.borrow();
            let Some(id) = m.open_chat.clone() else { return };
            (id, m.open_title.clone())
        };
        self.dismiss_panel_popups(act);
        self.transition_main(Some("telegram-all-messages"), act);
        self.open_thread_inner(chat_id, title, None, None, READ_WAIT, false, act);
    }

    fn on_topic_search(&mut self, act: &mut Act<'_>) {
        let mut m = self.model.borrow_mut();
        if !m.show_topics { return; }
        self.topic_seq = self.topic_seq.wrapping_add(1);
        m.loading_topics = false;
        m.next_cursor = None;
        m.topics_error = None;
        self.topic_due = Some(Instant::now() + Duration::from_millis(220));
        self.topics_offset.set((0.0, 0.0));
        act.tx.scroll_to_y("telegram-topics-scroll", 0.0);
        act.redraw();
    }

    fn load_topics(&mut self, more: bool, allow_retry: bool, act: &mut Act<'_>) {
        let request = self.view_request;
        let query = self.topic_search.text.trim().to_owned();
        self.topic_due = None;
        let (id, title, account, linked_only, cursor, timeout) = {
            let mut m = self.model.borrow_mut();
            if !m.show_topics || m.loading_topics || (more && m.next_cursor.is_none()) { return; }
            let Some(id) = m.open_chat.clone() else { return };
            if !more && m.topic_query != query {
                m.topic_query = query.clone();
                m.topics.clear();
            }
            m.loading_topics = true;
            m.topics_error = None;
            let cursor = if more { m.next_cursor.clone() } else { None };
            let timeout = if allow_retry || m.is_lazy_booting() { LAZY_READ_WAIT } else { READ_WAIT };
            (id, m.open_title.clone(), m.active_account_id.clone(), m.linked_only, cursor, timeout)
        };
        self.topic_seq = self.topic_seq.wrapping_add(1);
        let seq = self.topic_seq;
        act.call_within::<Telegram>(
            "telegram_get_forum_topics",
            req(json!({ "chatId": id, "cursor": cursor, "linkedOnly": linked_only, "query": query })),
            timeout,
            move |t, result, act| {
                if t.view_request != request || t.topic_seq != seq { return; }
                let mut m = t.model.borrow_mut();
                if (!account.is_empty() && m.active_account_id != account) || !m.show_topics
                    || m.open_chat.as_deref() != Some(id.as_str()) || m.linked_only != linked_only
                { return; }
                m.loading_topics = false;
                match result {
                    Ok(value) if more => m.append_topics(&value),
                    Ok(value) => m.take_topics(&value),
                    Err(_) => {
                        m.topics_error = Some(if linked_only { "Не удалось получить связанные чаты" }
                            else { "Не удалось загрузить темы" }.into());
                    }
                }
                if allow_retry && !linked_only && m.topics.is_empty() && (!m.authorized || m.is_lazy_booting()) {
                    t.pending_open_retry = Some(PendingOpen::Forum { chat_id: id, title });
                }
                drop(m);
                act.redraw();
            },
        );
        act.redraw();
    }

    pub(crate) fn open_topic(&mut self, topic: ForumTopic, act: &mut Act<'_>) {
        let origin_key = match &topic.subchat_id {
            Some(id) => format!("telegram-subchat:{id}"),
            None => format!("telegram-topic:{}", topic.thread_id),
        };
        self.dismiss_panel_popups(act);
        self.transition_main(Some(&origin_key), act);
        if let Some(subchat_id) = topic.subchat_id {
            let parent = self.model.borrow().topic_return_target(&subchat_id, self.topics_offset.get());
            if topic.is_forum {
                self.open_forum_inner(subchat_id, topic.name, false, act);
            } else {
                self.open_thread_inner(subchat_id, topic.name, None, None, READ_WAIT, false, act);
            }
            self.model.borrow_mut().topic_return = parent;
            return;
        }
        let (chat_id, chat_title) = {
            let m = self.model.borrow();
            let Some(cid) = m.open_chat.clone() else { return };
            (cid, m.open_title.clone())
        };
        let tid = (topic.thread_id != 0).then_some(topic.thread_id);
        self.open_thread_inner(chat_id, chat_title, tid, Some(topic.name), READ_WAIT, false, act);
    }

    pub(crate) fn back_to_topics(&mut self, act: &mut Act<'_>) {
        if !self.model.borrow().can_return_to_topics() { return; }
        self.dismiss_panel_popups(act);
        self.transition_main(Some("telegram-back-btn"), act);
        self.next_request();
        self.pending_open_retry = None;
        self.downloads.clear_for_chat();
        self.auto_load_older.set(false);
        self.persist_composer_draft();
        self.draft.replace_text("");
        self.thread_search.replace_text("");
        let mut m = self.model.borrow_mut();
        let linked_child = m.open_chat.clone();
        // A linked forum has two levels: its own topics, then the original community.
        let linked_parent = if !m.show_topics && m.open_thread_title.is_some() {
            None
        } else {
            m.restore_linked_topic_parent()
        };
        if let Some((_, offset)) = &linked_parent {
            self.topics_offset.set(*offset);
        }
        act.tx.scroll_to_y("telegram-topics-scroll", self.topics_offset.get().0);
        self.topic_search.replace_text(m.topic_query.clone());
        m.show_topics = true;
        m.loading_messages = false;
        m.confirm = None;
        m.menu_for = None;
        m.forward_for = None;
        m.first_unread = None;
        m.reply_quote = None;
        m.initial_history_failed = false;
        m.detached_history = false;
        m.error = None;
        m.loading_older = false;
        m.has_more_older = false;
        m.pending_attachment = None;
        m.pending_mentions.clear();
        m.searching_messages = false;
        m.open_thread_id = None;
        m.open_thread_title = None;
        m.messages.clear();
        m.clear_pins();
        m.reply_to = None;
        m.editing = None;
        m.show_in_chat_search = false;
        m.search_results.clear();
        m.revision += 1;
        drop(m);
        if let Some((parent, _)) = linked_parent {
            self.notify_backend_close_chat(linked_child, act);
            act.send("telegram_open_chat", json!({ "chatId": parent }));
        }
        act.redraw();
    }

    #[allow(clippy::too_many_arguments)]
    fn open_thread_inner(
        &mut self,
        id: String,
        title: String,
        thread_id: Option<i64>,
        thread_title: Option<String>,
        timeout: Duration,
        allow_retry: bool,
        act: &mut Act<'_>,
    ) {
        let request = self.next_request();
        self.pending_close.set(false);
        self.pending_open_retry = None;
        self.downloads.clear_for_chat();
        self.auto_load_older.set(false);
        self.last_typing_sent = None;
        let prev_chat = self.model.borrow().open_chat.clone();
        let switched_chat = prev_chat.as_deref() != Some(id.as_str());
        let draft_thread = ComposerTarget::scope_thread(thread_id, thread_title.is_some());
        if switched_chat {
            self.notify_backend_close_chat(prev_chat, act);
        }
        // Preserve the unsent draft even on a same-thread history retry. The
        // open path resets the model's composer fields below.
        self.persist_composer_draft();
        let draft_target = ComposerTarget {
            account: self.model.borrow().active_account_id.clone(),
            chat: id.clone(),
            thread: draft_thread,
        };
        let restored = self.edit_state.take(&draft_target).unwrap_or_else(|| {
            editing::ComposerDraft::from_text(self.model.borrow().take_draft(&id, draft_thread))
        });
        self.clear_draft_pending.set(false);
        self.thread_offset.set((0.0, 0.0));
        self.thread_search.replace_text("");
        {
            let mut m = self.model.borrow_mut();
            let keep_topics = !switched_chat && thread_title.is_some();
            m.first_unread = None;
            m.confirm = None;
            m.loading_topics = false;
            if !keep_topics {
                m.next_cursor = None;
                m.topics_error = None;
                m.linked_only = false;
                m.topics.clear();
            }
            if switched_chat {
                m.topic_return = None;
                m.can_post = None;
                m.can_edit_existing = None;
            }
            m.open_chat = Some(id.clone());
            m.open_title = flatten_line_breaks(&title);
            m.open_thread_id = thread_id;
            m.open_thread_title = thread_title.as_deref().map(flatten_line_breaks);
            m.show_topics = false;
            m.show_settings = false;
            m.show_accounts = false;
            m.chat_menu_for = None;
            m.messages.clear();
            m.detached_history = false;
            m.loading_messages = true;
            m.initial_history_failed = false;
            m.loading_older = false;
            m.has_more_older = false;
            m.error = None;
            restored.restore(&mut self.draft, &mut m);
            m.menu_for = None;
            m.forward_for = None;
            m.lightbox = None;
            m.show_in_chat_search = false;
            m.searching_messages = false;
            m.search_results.clear();
            m.search_cursor = 0;
            m.highlighted_msg = None;
            m.clear_pins();
            m.revealed_spoilers.clear();
            m.downloading_ids.clear();
            m.download_requested.clear();
            m.reply_fetch_requested.clear();
            m.revision += 1;
        }
        act.send("telegram_open_chat", json!({ "chatId": id.clone() }));
        let mut msg_args = json!({ "chatId": id.clone() });
        if let Some(tid) = thread_id {
            msg_args["threadId"] = json!(tid);
        }
        let chat_id_reply = id.clone();
        let retry_title = title;
        let retry_thread_title = thread_title;
        act.call_within::<Telegram>("telegram_messages", msg_args, timeout, move |t, result, act| {
            if t.view_request != request {
                return;
            }
            match result {
                Ok(value) => {
                    let empty = value.as_array().is_some_and(|a| a.is_empty());
                    if empty && allow_retry {
                        let (same_chat, authorized_now, booting_now) = {
                            let m = t.model.borrow();
                            (
                                m.open_chat.as_deref() == Some(chat_id_reply.as_str()),
                                m.authorized && !m.is_lazy_booting(),
                                !m.authorized || m.is_lazy_booting(),
                            )
                        };
                        if same_chat && booting_now {
                            t.model.borrow_mut().loading_messages = true;
                            t.pending_open_retry = Some(PendingOpen::Thread {
                                chat_id: chat_id_reply,
                                title: retry_title,
                                thread_id,
                                thread_title: retry_thread_title,
                            });
                            act.redraw();
                            return;
                        }
                        if same_chat && authorized_now {
                            t.open_thread_inner(chat_id_reply, retry_title, thread_id, retry_thread_title, LAZY_READ_WAIT, false, act);
                            return;
                        }
                    }
                    t.pending_open_retry = None;
                    t.model.borrow_mut().merge_initial_history(&value);
                    t.queue_missing_downloads(act);
                    t.fetch_missing_reply_previews(act);
                    t.place_initial_history(act);
                }
                Err(error) => {
                    let mut m = t.model.borrow_mut();
                    m.loading_messages = false;
                    m.initial_history_failed = true;
                    m.error = Some(error);
                    let same_chat = m.open_chat.as_deref() == Some(chat_id_reply.as_str());
                    drop(m);
                    if allow_retry && same_chat {
                        let ready_now = {
                            let m = t.model.borrow();
                            m.authorized && !m.is_lazy_booting()
                        };
                        if ready_now {
                            t.open_thread_inner(chat_id_reply, retry_title, thread_id, retry_thread_title, LAZY_READ_WAIT, false, act);
                            return;
                        }
                        t.pending_open_retry = Some(PendingOpen::Thread {
                            chat_id: chat_id_reply,
                            title: retry_title,
                            thread_id,
                            thread_title: retry_thread_title,
                        });
                    }
                }
            }
            act.redraw();
        });
        self.load_composer_access(&id, act);
        self.load_pinned(id, thread_id, act);
        act.tx.focus("telegram-composer", false);
        act.redraw();
    }

    fn load_composer_access(&mut self, chat_id: &str, act: &mut Act<'_>) {
        let request = self.view_request;
        let target = ComposerTarget::capture(&self.model.borrow());
        act.call_within::<Telegram>("telegram_composer_access", json!({"chatId": chat_id}), READ_WAIT, move |t, result, act| {
            if t.view_request != request || !target.as_ref().is_some_and(|s| s.is_current(&t.model.borrow())) {
                return;
            }
            if let Ok(value) = result {
                let mut m = t.model.borrow_mut();
                m.can_post = value["canPost"].as_bool();
                m.can_edit_existing = value["canEditExisting"].as_bool();
                act.redraw();
            }
        });
    }

    fn persist_composer_draft(&mut self) {
        if self.clear_draft_pending.get() { return; }
        let target = ComposerTarget::capture(&self.model.borrow());
        let draft = if self.edit_state.active() {
            self.edit_state.end(target.as_ref())
        } else {
            target.as_ref().map(|_| editing::ComposerDraft::snapshot(&self.draft, &self.model.borrow()))
        };
        if let (Some(target), Some(draft)) = (target, draft) {
            self.model.borrow_mut().save_draft(&target.chat, target.thread, draft.text());
            self.edit_state.park(target, draft);
        }
    }

    pub(crate) fn close_chat(&mut self, mut act: Option<&mut Act<'_>>) {
        if let Some(act) = act.as_deref_mut() {
            self.dismiss_panel_popups(act);
            if self.model.borrow().open_chat.is_some() {
                self.transition_main(Some("telegram-back-btn"), act);
            }
        }
        self.persist_composer_draft();
        self.next_request();
        self.pending_open_retry = None;
        self.downloads.clear_for_chat();
        self.pending_close.set(false);
        self.clear_draft_pending.set(false);
        self.auto_load_older.set(false);
        self.mention_dirty_at = None;
        let prev_chat = {
            let mut m = self.model.borrow_mut();
            let prev = m.open_chat.clone();
            m.clear_chat();
            prev
        };
        self.draft.replace_text("");
        self.thread_search.replace_text("");
        self.thread_offset.set((0.0, 0.0));
        if let Some(act) = act {
            if let Some(cid) = prev_chat {
                if self.last_typing_sent.take().is_some() {
                    act.send("telegram_send_chat_action", req(json!({ "chatId": cid, "action": "cancel" })));
                }
                act.send("telegram_close_chat", json!({ "chatId": cid }));
            }
        }
    }

    fn queue_missing_downloads(&mut self, act: &mut Act<'_>) {
        {
            let m = self.model.borrow();
            for msg in &m.messages {
                let kind = msg.attachment_kind.as_deref();
                let visual = matches!(kind, Some("photo" | "sticker"));
                if visual && msg.attachment_path.is_none() {
                    if let Some(fid) = msg.attachment_file_id.filter(|&id| id > 0) {
                        self.downloads.enqueue(&m.download_requested, &msg.id, fid, false);
                    }
                }
                let needs_thumb = matches!(kind, Some("videoNote" | "video_note" | "video" | "animation"));
                if needs_thumb && msg.thumbnail_path.is_none() {
                    if let Some(fid) = msg.thumbnail_file_id.filter(|&id| id > 0) {
                        self.downloads.enqueue(&m.download_requested, &msg.id, fid, false);
                    }
                }
            }
        }
        self.pump_download_queue(act);
    }

    pub(crate) fn activate_media(&mut self, msg_id: String, act: &mut Act<'_>) {
        let Some((id, path)) = self.model.borrow().message(&msg_id)
            .map(|m| (m.attachment_file_id, m.attachment_path.clone())) else { return };
        self.cancel_media_request();
        if path.as_deref().is_some_and(|p| !p.is_empty()) {
            self.present_downloaded_media(&msg_id, true, act);
            return;
        }
        let Some(fid) = id.filter(|fid| *fid > 0) else {
            act.toast("Файл недоступен для скачивания");
            return;
        };
        {
            let mut m = self.model.borrow_mut();
            m.download_requested.remove(&fid);
            m.downloading_ids.insert(fid);
            self.downloads.enqueue(&m.download_requested, &msg_id, fid, true);
            m.revision += 1;
        }
        self.pump_download_queue(act);
        act.redraw();
    }

    fn cancel_media_request(&mut self) {
        self.downloads.intent = None;
    }

    fn present_downloaded_media(&mut self, msg_id: &str, direct_click: bool, act: &mut Act<'_>) {
        let Some((kind, path, caption, can_save, outgoing)) = self.model.borrow().message(msg_id)
            .and_then(|m| Some((
                m.attachment_kind.clone()?,
                m.attachment_path.clone()?,
                m.text.clone(),
                m.can_save,
                m.outgoing,
            ))) else { return };
        // Voice notes and video notes play inline in their own message row, never in the
        // modal player popup: a direct click toggles the row's clip, and a download that
        // completes after an explicit click starts it once (`strict on-click`, no autoplay
        // of the next message).
        if model::is_voice(&kind) || model::is_video_note(&kind) {
            self.start_inline_media(msg_id, act);
            return;
        }
        let allow_external = can_save && self.current_chat_allows_export();
        // TDLib references the original source of media the user sent from this PC
        // in place instead of copying it into the cache, so an outgoing message's
        // path may legitimately lie outside the cache root; incoming messages never
        // carry out-of-cache local paths.
        if player::Playback::supports(&kind) {
            match player::Playback::start(&kind, &path, allow_external, outgoing) {
                Ok(playback) => {
                    self.dismiss_lightbox(act);
                    self.model.borrow_mut().lightbox = None;
                    self.player_closing = None;
                    // One clip at a time: the modal player replaces any inline clip.
                    self.inline_media = None;
                    self.player = Some(playback);
                    let video = matches!(kind.as_str(), "video" | "video_note" | "videoNote" | "animation");
                    // One source of truth for the popup box: the opening morph and the drawn
                    // card must agree, or the fold-back leaves a gap.
                    let target = player::card_rect(video);
                    let media_key = format!("telegram-media:{msg_id}");
                    let row_key = format!("telegram-message:{msg_id}");
                    let origin = self.menu_anchor.local_rect(&media_key)
                        .or_else(|| self.menu_anchor.local_rect(&row_key))
                        .unwrap_or(Placement { x: MAIN_X + 80.0, y: 120.0, w: 160.0, h: 100.0 });
                    let origin = unidtk_ui::surface::project_origin(origin, target);
                    act.open_popup("tg-player", target, origin, 10.0, 14.0);
                }
                Err(error) => act.toast(error.to_string()),
            }
        } else if matches!(kind.as_str(), "photo" | "sticker") {
            match player::trusted_still(&path, outgoing) {
                Ok(path) => {
                    if self.player.is_some() {
                        self.dismiss_player(act);
                    }
                    let lb = Lightbox { path, caption, message_id: msg_id.to_string() };
                    self.model.borrow_mut().lightbox = Some(lb.clone());
                    self.last_lightbox = Some(lb);
                    let target = Placement { x: 0.0, y: 0.0, w: PANEL_W, h: PANEL_H };
                    let media_key = format!("telegram-media:{msg_id}");
                    let row_key = format!("telegram-message:{msg_id}");
                    let origin = self.menu_anchor.local_rect(&media_key)
                        .or_else(|| self.menu_anchor.local_rect(&row_key))
                        .unwrap_or(Placement { x: MAIN_X + 80.0, y: 120.0, w: 200.0, h: 160.0 });
                    let origin = unidtk_ui::surface::project_origin(origin, target);
                    act.open_popup("tg-lightbox", target, origin, 9.0, 0.0);
                }
                Err(error) => act.toast(error.to_string()),
            }
        } else if direct_click {
            self.open_local_file(path, act);
        } else {
            // A completed transfer must never launch a document. The next
            // explicit click, after the card says it is downloaded, can open it.
            act.toast("Файл загружен");
        }
        act.redraw();
    }

    /// A cheap snapshot of everything the inline row paints, compared across ticks so a
    /// state flip (Playing → Ended, a collected transcode, an error) always repaints even
    /// when `InlineMedia::tick` itself reports no change.
    fn inline_state(media: &voice_player::InlineMedia) -> (bool, bool, bool, u32, u64, bool) {
        (
            media.is_playing(),
            media.is_loading(),
            media.is_muted(),
            (media.progress().clamp(0.0, 1.0) * 200.0).round() as u32,
            media.current_time().max(0.0) as u64,
            media.error_text().is_some(),
        )
    }

    /// Starts (or restarts) the inline clip of a downloaded voice note / video note.
    /// The path goes through the same trusted-file gate as the modal player; the modal
    /// player and any previous inline clip stop first (one clip at a time).
    fn start_inline_media(&mut self, msg_id: &str, act: &mut Act<'_>) {
        let Some((kind, path, duration, outgoing)) = self.model.borrow().message(msg_id)
            .and_then(|m| Some((
                m.attachment_kind.clone()?,
                m.attachment_path.clone()?,
                m.attachment_duration.unwrap_or(0).max(0) as f64,
                m.outgoing,
            ))) else { return };
        let voice = model::is_voice(&kind);
        if !voice && !model::is_video_note(&kind) {
            return;
        }
        if self.player.is_some() {
            self.dismiss_player(act);
        }
        // Dropping the previous handle pauses its clip and removes any temp file.
        self.inline_media = None;
        match player::trusted_media_path(&kind, &path, outgoing) {
            Ok(trusted) => {
                let started = if voice {
                    voice_player::InlineMedia::start_voice(msg_id.to_string(), &trusted, duration)
                } else {
                    voice_player::InlineMedia::start_video_note(msg_id.to_string(), &trusted, duration)
                };
                match started {
                    Ok(media) => self.inline_media = Some(media),
                    Err(error) => act.toast(error),
                }
            }
            Err(error) => act.toast(error.to_string()),
        }
        act.redraw();
    }

    /// Click on a voice note / video note row: toggle the running clip, start it when it
    /// is downloaded, or enqueue the download with an intent that starts inline playback
    /// the moment the file lands. Never opens the modal `tg-player` popup.
    pub(crate) fn toggle_inline_media(&mut self, msg_id: String, act: &mut Act<'_>) {
        if self.inline_media.as_ref().is_some_and(|m| m.is_message(&msg_id)) {
            if let Some(media) = self.inline_media.as_mut() {
                media.toggle_play();
            }
            act.redraw();
            return;
        }
        let downloaded = self.model.borrow().message(&msg_id)
            .and_then(|m| m.attachment_path.clone())
            .is_some_and(|p| !p.is_empty());
        if downloaded {
            self.start_inline_media(&msg_id, act);
        } else {
            self.activate_media(msg_id, act);
        }
    }

    /// Click on a waveform bar: seek the running clip, or start a downloaded voice note
    /// and seek it straight away; a missing file goes through the download intent.
    pub(crate) fn seek_inline_voice(&mut self, msg_id: String, frac: f32, act: &mut Act<'_>) {
        if self.inline_media.as_ref().is_some_and(|m| m.is_message(&msg_id)) {
            if let Some(media) = self.inline_media.as_ref() {
                media.seek_fraction(frac);
            }
            act.redraw();
            return;
        }
        let downloaded = self.model.borrow().message(&msg_id)
            .and_then(|m| m.attachment_path.clone())
            .is_some_and(|p| !p.is_empty());
        if downloaded {
            self.start_inline_media(&msg_id, act);
            if let Some(media) = self.inline_media.as_ref() {
                if media.is_message(&msg_id) {
                    media.seek_fraction(frac);
                }
            }
            act.redraw();
        } else {
            self.activate_media(msg_id, act);
        }
    }

    /// Cycles the inline clip through 1× → 1.5× → 2×, starting a downloaded clip first
    /// when the pill is pressed on an idle row.
    pub(crate) fn cycle_inline_speed(&mut self, msg_id: String, act: &mut Act<'_>) {
        if !self.inline_media.as_ref().is_some_and(|m| m.is_message(&msg_id)) {
            let downloaded = self.model.borrow().message(&msg_id)
                .and_then(|m| m.attachment_path.clone())
                .is_some_and(|p| !p.is_empty());
            if !downloaded {
                return;
            }
            self.start_inline_media(&msg_id, act);
        }
        if let Some(media) = self.inline_media.as_mut() {
            if media.is_message(&msg_id) {
                media.cycle_speed();
            }
        }
        act.redraw();
    }

    /// Mutes / unmutes the running inline clip (video notes carry sound).
    pub(crate) fn toggle_inline_mute(&mut self, msg_id: String, act: &mut Act<'_>) {
        if let Some(media) = self.inline_media.as_mut() {
            if media.is_message(&msg_id) {
                media.toggle_mute();
                act.redraw();
            }
        }
    }

    fn current_chat_allows_export(&self) -> bool {
        let m = self.model.borrow();
        m.open_chat.as_deref().and_then(|id| m.find_chat(id)).is_some_and(|chat| !chat.protected)
    }

    fn can_export_local_path(&self, path: &str) -> bool {
        // Only a supported, identified attachment in the active history may
        // leave this UI. An omitted or unknown protection flag is not consent.
        self.current_chat_allows_export() && self.model.borrow().messages.iter().any(|m| {
            m.can_save && m.attachment_path.as_deref() == Some(path)
        })
    }

    pub(crate) fn open_local_file(&mut self, path: String, act: &mut Act<'_>) {
        if !self.can_export_local_path(&path) {
            act.toast("Сохранение этого вложения недоступно");
            return;
        }
        let Some(path) = player::system_open_path(&path) else {
            self.reveal_local_file(path, act);
            return;
        };
        act.call_within::<Telegram>("telegram_open_file", json!({ "path": path }), READ_WAIT, move |_t, res, act| {
            if res.is_err() { act.toast("Не удалось открыть файл"); }
        });
    }

    pub(crate) fn reveal_local_file(&mut self, path: String, act: &mut Act<'_>) {
        if !self.can_export_local_path(&path) {
            act.toast("Сохранение этого вложения недоступно");
            return;
        }
        act.call_within::<Telegram>("telegram_reveal_file", json!({ "path": path }), READ_WAIT, move |_t, res, act| {
            match res.ok().and_then(|v| v.as_str().map(str::to_string)).filter(|p| !p.is_empty()) {
                Some(canon) => act.send("open_explorer", json!({ "path": canon })),
                None => act.toast("Не удалось показать файл в проводнике"),
            }
        });
    }

    fn pump_download_queue(&mut self, act: &mut Act<'_>) {
        loop {
            let next = {
                let mut m = self.model.borrow_mut();
                self.downloads.pop_ready(&mut m.download_requested)
            };
            let Some((gen, _msg_id, fid, _open_after)) = next else { break };
            self.model.borrow_mut().downloading_ids.insert(fid);
            act.call_within::<Telegram>(
                "telegram_download_file", json!({ "fileId": fid }), DOWNLOAD_WAIT,
                move |t, result, act| {
                    let path = result.as_ref().ok().and_then(|v| v.as_str()).filter(|p| !p.is_empty());
                    let intent = {
                        let mut m = t.model.borrow_mut();
                        if gen == t.downloads.generation {
                            m.downloading_ids.remove(&fid);
                            if let Some(path) = path {
                                // Several messages may share one TDLib file id.
                                for msg in &mut m.messages {
                                    if msg.attachment_file_id == Some(fid) {
                                        msg.attachment_path = Some(path.to_string());
                                    }
                                    if msg.thumbnail_file_id == Some(fid) {
                                        msg.thumbnail_path = Some(path.to_string());
                                    }
                                }
                            }
                            m.revision += 1;
                        }
                        t.downloads.finish(&mut m.download_requested, gen, fid, path.is_some())
                    };
                    if let Some(msg_id) = intent {
                        if path.is_some() {
                            t.present_downloaded_media(&msg_id, false, act);
                        } else {
                            act.toast("Не удалось загрузить вложение");
                        }
                    }
                    t.pump_download_queue(act);
                    act.redraw();
                },
            );
        }
    }

    fn fetch_missing_reply_previews(&mut self, act: &mut Act<'_>) {
        let (chat_id, targets) = {
            let mut m = self.model.borrow_mut();
            let Some(cid) = m.open_chat.clone() else { return };
            let local_map: Vec<(String, String, String)> = m
                .messages
                .iter()
                .map(|msg| {
                    let body = if !msg.text.is_empty() {
                        msg.text.clone()
                    } else {
                        msg.attachment.clone().unwrap_or_else(|| "(вложение)".into())
                    };
                    (msg.id.clone(), msg.from.clone(), body)
                })
                .collect();
            for (tid, sender, body) in &local_map {
                m.apply_reply_preview(tid, sender, body);
            }
            let m = &mut *m;
            let mut need = Vec::new();
            for msg in m.messages.iter().rev() {
                if need.len() >= MAX_REPLY_FETCH {
                    break;
                }
                if let Some(rid) = &msg.reply_to_id {
                    if (msg.reply_to_sender.is_none() || msg.reply_to_text.is_none())
                        && m.reply_fetch_requested.insert(rid.clone())
                    {
                        need.push(rid.clone());
                    }
                }
            }
            (cid, need)
        };
        let request = self.view_request;
        for rid in targets {
            let rid_cb = rid.clone();
            act.call_within::<Telegram>(
                "telegram_get_message",
                json!({ "chatId": chat_id, "messageId": rid }),
                READ_WAIT,
                move |t, res, act| {
                    if t.view_request != request {
                        return;
                    }
                    if let Ok(val) = res {
                        let sender = val["from"].as_str().unwrap_or_default();
                        let body = val["text"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| val["attachment"].as_str())
                            .unwrap_or("(вложение)");
                        t.model.borrow_mut().apply_reply_preview(&rid_cb, sender, body);
                        act.redraw();
                    }
                },
            );
        }
    }

    fn mark_read_if_needed(&self, chat_id: &str, force: bool, act: &mut Act<'_>) {
        let mut m = self.model.borrow_mut();
        let last_id = m.find_chat(chat_id).and_then(|chat| chat.last_message_id.clone())
            .or_else(|| {
                (m.open_chat.as_deref() == Some(chat_id) && m.allows_chat_wide_auto_read())
                    .then(|| m.messages.last().map(|msg| msg.id.clone())).flatten()
            });
        let Some(last_id) = last_id else { return };
        let has_unread = m
            .find_chat(chat_id)
            .is_some_and(|c| c.unread > 0 || c.is_marked_unread);
        if !force && (!has_unread || !m.allows_chat_wide_auto_read()) {
            return;
        }
        if m.mark_read_sent.get(chat_id) == Some(&last_id) {
            return;
        }
        m.mark_read_sent.insert(chat_id.to_string(), last_id);
        m.update_chat_all(chat_id, |chat| {
            chat.unread = 0;
            chat.is_marked_unread = false;
        });
        drop(m);
        act.send("telegram_mark_read", json!({ "chatId": chat_id }));
    }

    pub(crate) fn retry_initial_history(&mut self, act: &mut Act<'_>) {
        let (id, title, thread_id, thread_title) = {
            let m = self.model.borrow();
            if !m.initial_history_failed || m.loading_messages || m.show_topics { return; }
            let Some(id) = m.open_chat.clone() else { return };
            (id, m.open_title.clone(), m.open_thread_id, m.open_thread_title.clone())
        };
        self.open_thread_inner(id, title, thread_id, thread_title, LAZY_READ_WAIT, false, act);
    }

    pub(crate) fn load_older(&mut self, act: &mut Act<'_>) {
        let (chat_id, before_id, thread_id) = {
            let mut m = self.model.borrow_mut();
            if m.loading_messages || m.loading_older || !m.has_more_older {
                return;
            }
            let Some(cid) = m.open_chat.clone() else { return };
            let Some(first) = m.messages.first().map(|msg| msg.id.clone()) else { return };
            m.loading_older = true;
            m.revision += 1;
            (cid, first, m.open_thread_id)
        };
        self.older_seq = self.older_seq.wrapping_add(1);
        let older = self.older_seq;
        let request = self.view_request;
        let mut args = json!({ "chatId": chat_id, "beforeMessageId": before_id });
        if let Some(tid) = thread_id {
            args["threadId"] = json!(tid);
        }
        act.call_within::<Telegram>("telegram_older_messages", args, READ_WAIT, move |t, res, act| {
            if t.view_request != request || t.older_seq != older { return; }
            let cursor_changed = {
                let mut m = t.model.borrow_mut();
                let changed = m.messages.first().is_none_or(|message| message.id != before_id);
                if changed { m.loading_older = false; }
                changed
            };
            if cursor_changed { act.redraw(); return; }
            match res {
                Ok(value) => {
                    t.model.borrow_mut().prepend_older_messages(&value);
                    t.queue_missing_downloads(act);
                    t.fetch_missing_reply_previews(act);
                }
                Err(error) => {
                    let mut m = t.model.borrow_mut();
                    m.loading_older = false;
                    m.error = Some(format!("История: {error}"));
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn jump_to_message(&mut self, message_id: String, act: &mut Act<'_>) {
        self.jump_seq = self.jump_seq.wrapping_add(1);
        let jump = self.jump_seq;
        let (chat_id, thread_id) = {
            let mut m = self.model.borrow_mut();
            let Some(cid) = m.open_chat.clone() else { return };
            if let Some(key) = m.messages.iter().find(|message| message.id == message_id)
                .map(model::Message::timeline_row_key) {
                m.loading_messages = false;
                m.highlighted_msg = Some(message_id);
                // An explicit jump leaves the reading position: the viewport must stop
                // following the bottom, or the next message would pull the pinned row away
                // and the glide would be undone in the same frame.
                m.detached_history = true;
                m.revision += 1;
                drop(m);
                act.tx.scroll_center_unless_visible_in("telegram-thread-scroll", key);
                act.redraw();
                return;
            }
            m.loading_messages = true;
            (cid, m.open_thread_id)
        };
        let request = self.view_request;
        let mut args = json!({ "chatId": chat_id, "messageId": message_id.clone(), "limit": 40 });
        if let Some(tid) = thread_id {
            args["threadId"] = json!(tid);
        }
        act.call_within::<Telegram>("telegram_messages_around", args, READ_WAIT, move |t, res, act| {
            if t.view_request != request || t.jump_seq != jump {
                return;
            }
            match res {
                Ok(val) => {
                    let found = t.model.borrow_mut().take_messages_window(&val, message_id.clone());
                    if found {
                        t.older_seq = t.older_seq.wrapping_add(1);
                        let key = t.model.borrow().messages.iter()
                            .find(|message| message.id == message_id).map(model::Message::timeline_row_key);
                        if let Some(key) = key {
                            act.tx.scroll_center_unless_visible_in("telegram-thread-scroll", key);
                        }
                        t.queue_missing_downloads(act);
                        t.fetch_missing_reply_previews(act);
                    } else {
                        act.toast("Сообщение не найдено");
                    }
                }
                Err(err) => {
                    t.model.borrow_mut().loading_messages = false;
                    act.toast(format!("Не перейти: {err}"));
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn scroll_to_latest(&mut self, act: &mut Act<'_>) {
        let (detached, cid, title, tid, ttitle) = {
            let m = self.model.borrow();
            (
                m.detached_history,
                m.open_chat.clone(),
                m.open_title.clone(),
                m.open_thread_id,
                m.open_thread_title.clone(),
            )
        };
        if detached {
            if let Some(cid) = cid {
                self.open_thread_inner(cid, title, tid, ttitle, READ_WAIT, false, act);
                return;
            }
        }
        let (_, max_y) = self.thread_offset.get();
        self.thread_offset.set((max_y, max_y));
        act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
        act.redraw();
    }

    pub(crate) fn toggle_in_chat_search(&mut self, act: &mut Act<'_>) {
        self.thread_search_seq = self.thread_search_seq.wrapping_add(1);
        let open = {
            let mut m = self.model.borrow_mut();
            m.show_in_chat_search = !m.show_in_chat_search;
            m.search_results.clear();
            m.search_cursor = 0;
            m.searching_messages = false;
            m.highlighted_msg = None;
            m.revision += 1;
            m.show_in_chat_search
        };
        self.thread_search.replace_text("");
        if open {
            act.tx.focus("telegram-thread-search", false);
        } else {
            act.tx.focus("telegram-composer", false);
        }
        act.redraw();
    }

    pub(crate) fn run_in_chat_search(&mut self, act: &mut Act<'_>) {
        let query = self.thread_search.text.trim().to_string();
        self.thread_search_seq = self.thread_search_seq.wrapping_add(1);
        let seq = self.thread_search_seq;
        if query.is_empty() {
            let mut m = self.model.borrow_mut();
            m.search_results.clear();
            m.searching_messages = false;
            m.highlighted_msg = None;
            m.revision += 1;
            drop(m);
            act.redraw();
            return;
        }
        let (chat_id, thread_id) = {
            let mut m = self.model.borrow_mut();
            let Some(cid) = m.open_chat.clone() else { return };
            m.searching_messages = true;
            m.revision += 1;
            (cid, m.open_thread_id)
        };
        let request = self.view_request;
        let mut body = json!({ "chatId": chat_id, "query": query.clone(), "limit": 30 });
        if let Some(tid) = thread_id {
            body["messageThreadId"] = json!(tid);
        }
        act.call_within::<Telegram>("telegram_search_messages", req(body), READ_WAIT, move |t, res, act| {
            if t.view_request != request || t.thread_search_seq != seq
                || !t.model.borrow().show_in_chat_search
            {
                return;
            }
            if t.thread_search.text.trim() != query.as_str() {
                t.model.borrow_mut().searching_messages = false;
                act.redraw();
                return;
            }
            let first_id = {
                let mut m = t.model.borrow_mut();
                m.searching_messages = false;
                match res {
                    Ok(val) => {
                        m.search_results = val
                            .as_array()
                            .map(|a| a.iter().filter_map(model::message_of).collect())
                            .unwrap_or_default();
                        m.search_cursor = 0;
                        m.search_results.first().map(|msg| msg.id.clone())
                    }
                    Err(err) => {
                        m.error = Some(format!("Поиск: {err}"));
                        None
                    }
                }
            };
            if let Some(id) = first_id {
                t.jump_to_message(id, act);
            } else {
                act.redraw();
            }
        });
        act.redraw();
    }

    pub(crate) fn step_search_result(&mut self, delta: isize, act: &mut Act<'_>) {
        let target = {
            let mut m = self.model.borrow_mut();
            if m.search_results.is_empty() {
                return;
            }
            let len = m.search_results.len() as isize;
            m.search_cursor = (m.search_cursor as isize + delta).rem_euclid(len) as usize;
            m.search_results.get(m.search_cursor).map(|msg| msg.id.clone())
        };
        if let Some(id) = target {
            self.jump_to_message(id, act);
        }
    }

    pub(crate) fn on_sidebar_search_changed(&mut self, value: &str, act: &mut Act<'_>) {
        let trimmed = value.trim();
        self.search_seq = self.search_seq.wrapping_add(1);
        self.chat_offset.set((0.0, 0.0));
        act.tx.scroll_to_y("telegram-chat-scroll", 0.0);
        self.search_dirty_at = (trimmed.chars().count() >= 2).then(|| Instant::now() + Duration::from_millis(350));
        {
            let mut m = self.model.borrow_mut();
            m.server_chats.clear();
            m.searching_chats = false;
            m.revision += 1;
        }
        act.redraw();
    }

    fn run_server_chat_search(&mut self, act: &mut Act<'_>) {
        let query = self.search.text.trim().to_string();
        if query.chars().count() < 2 {
            return;
        }
        self.search_seq = self.search_seq.wrapping_add(1);
        let seq = self.search_seq;
        let account = self.model.borrow().active_account_id.clone();
        self.model.borrow_mut().searching_chats = true;
        act.call_within::<Telegram>(
            "telegram_search_chats",
            json!({ "query": query.clone(), "limit": 20 }),
            READ_WAIT,
            move |t, res, act| {
                if t.search_seq != seq || t.search.text.trim() != query.as_str()
                    || t.model.borrow().active_account_id != account
                {
                    return;
                }
                match res {
                    Ok(val) => t.model.borrow_mut().take_server_chats(&val),
                    Err(_) => t.model.borrow_mut().searching_chats = false,
                }
                act.redraw();
            },
        );
    }

    pub(crate) fn on_draft_changed(&mut self, value: &str, act: &mut Act<'_>) {
        if self.edit_state.active() {
            act.redraw();
            return;
        }
        let (chat_id, thread_id, is_group, is_saved) = {
            let m = self.model.borrow();
            let Some(cid) = m.open_chat.clone() else { return };
            let is_group = m
                .find_chat(&cid)
                .is_some_and(|c| matches!(c.kind.as_str(), "group" | "supergroup"));
            let is_saved = m.is_saved_chat(&cid);
            (cid, m.open_thread_id, is_group, is_saved)
        };
        if is_group {
            if let Some((pos, q)) = extract_mention_at_end(value) {
                self.model.borrow_mut().mention_query = Some((pos, q));
                self.mention_dirty_at = Some(Instant::now() + Duration::from_millis(180));
            } else if self.model.borrow().mention_query.is_some() {
                self.mention_dirty_at = None;
                self.dismiss_mentions(act);
            }
        }
        if !is_saved && !value.trim().is_empty() {
            let now = Instant::now();
            let due = self.last_typing_sent.is_none_or(|prev| now.duration_since(prev) >= TYPING_THROTTLE);
            if due {
                self.last_typing_sent = Some(now);
                let mut body = json!({ "chatId": chat_id, "action": "typing" });
                if let Some(tid) = thread_id {
                    body["messageThreadId"] = json!(tid);
                }
                act.send("telegram_send_chat_action", req(body));
            }
        }
        act.redraw();
    }

    fn run_mention_search(&mut self, act: &mut Act<'_>) {
        let (chat_id, query) = {
            let m = self.model.borrow();
            let Some(cid) = m.open_chat.clone() else { return };
            let Some((_, q)) = m.mention_query.clone() else { return };
            (cid, q)
        };
        self.mention_seq = self.mention_seq.wrapping_add(1);
        let seq = self.mention_seq;
        act.call_within::<Telegram>(
            "telegram_chat_members",
            json!({ "chatId": chat_id, "query": query }),
            READ_WAIT,
            move |t, res, act| {
                if t.mention_seq != seq {
                    return;
                }
                if let Ok(val) = res {
                    t.model.borrow_mut().take_members(&val);
                    let members = t.model.borrow().members.clone();
                    t.last_mentions = members.clone();
                    if !members.is_empty() && t.model.borrow().mention_query.is_some() {
                        let n = members.len().clamp(0, 5) as f32;
                        let h = 8.0 + n * 28.0 + (n - 1.0).max(0.0) * 2.0;
                        let target = Placement {
                            x: MAIN_X + 8.0,
                            y: (PANEL_H - 64.0 - h).max(0.0),
                            w: MAIN_W - 16.0,
                            h,
                        };
                        let origin = t.menu_anchor.local_rect_or(
                            "telegram-composer-wrap",
                            Placement { x: MAIN_X + 20.0, y: PANEL_H - 70.0, w: 140.0, h: 36.0 },
                        );
                        let origin = unidtk_ui::surface::project_origin(origin, target);
                        act.open_popup("tg-mention", target, origin, 8.0, 9.0);
                    }
                    act.redraw();
                }
            },
        );
    }

    pub(crate) fn insert_mention(&mut self, member: Member, act: &mut Act<'_>) {
        let Some((at, _)) = self.model.borrow().mention_query.clone() else { return };
        let (display, has_username) = if !member.username.is_empty() {
            (format!("@{}", member.username), true)
        } else {
            (member.name.clone(), false)
        };
        let prefix = self.draft.text.get(..at).unwrap_or("");
        self.draft.replace_text(format!("{prefix}{display} "));
        self.dismiss_mentions(act);
        {
            let mut m = self.model.borrow_mut();
            m.pending_mentions.push(PendingMention {
                display,
                user_id: member.user_id,
                has_username,
            });
            m.revision += 1;
        }
        act.tx.focus("telegram-composer", false);
        act.redraw();
    }

    pub(crate) fn on_composer_key(&mut self, event: &rune::KeyEvent, act: &mut Act<'_>) -> bool {
        if event.key == Key::Enter && !event.mods.shift {
            let top_member = {
                let m = self.model.borrow();
                if m.mention_query.is_some() { m.members.first().cloned() } else { None }
            };
            if let Some(member) = top_member {
                self.insert_mention(member, act);
                return true;
            }
            self.send(act);
            return true;
        }
        if event.key == Key::Up && self.draft.text.is_empty() && self.model.borrow().editing.is_none() {
            let last_id = self.model.borrow().last_outgoing_text_message().map(|m| m.id.clone());
            if let Some(id) = last_id {
                self.request_message_actions(id, true, act);
                return true;
            }
        }
        false
    }

    pub(crate) fn pick_attachment(&mut self, act: &mut Act<'_>) {
        if self.picking_file || self.sending || self.edit_state.active() {
            return;
        }
        let target = {
            let model = self.model.borrow();
            if model.can_post == Some(false) || model.editing.is_some() {
                return;
            }
            ComposerTarget::capture(&model)
        };
        let Some(target) = target else { return };
        let picker_epoch = self.edit_state.picker_epoch();
        let view_request = self.view_request;
        self.picking_file = true;
        act.redraw();
        act.pick_file::<Telegram>("Выбрать файл для Telegram", false, move |t, res, act| {
            t.picking_file = false;
            if t.view_request != view_request || !t.edit_state.accepts_picker(picker_epoch)
                || t.sending || !target.is_current(&t.model.borrow()) || t.model.borrow().editing.is_some()
                || t.model.borrow().can_post == Some(false)
            {
                // A chooser left open while switching threads or entering an edit
                // must not attach to a later composer, even after leaving that edit.
                act.redraw();
                return;
            }
            match res {
                Ok(Some(path)) if !path.is_empty() => {
                    t.model.borrow_mut().pending_attachment = Some(path.clone());
                    act.toast(format!("Выбран файл: {}", file_name_of(&path)));
                    act.tx.focus("telegram-composer", false);
                }
                Ok(_) => {}
                Err(err) => t.model.borrow_mut().error = Some(format!("Выбор файла: {err}")),
            }
            act.redraw();
        });
    }

    pub(crate) fn send(&mut self, act: &mut Act<'_>) {
        if self.sending {
            return;
        }
        {
            let model = self.model.borrow();
            if model.composer_read_only()
                || (model.can_post == Some(false) && model.pending_attachment.is_some())
            {
                return;
            }
        }
        if self.edit_state.active() && self.model.borrow().editing.is_none() {
            // A remote deletion can end the edit in the model. Never send its
            // editor text as a new message.
            self.cancel_edit(act);
            return;
        }
        let (target, editing, reply_to, reply_quote, attachment, mentions) = {
            let m = self.model.borrow();
            let Some(target) = ComposerTarget::capture(&m) else { return };
            (
                target,
                m.editing.clone(),
                m.reply_to.clone(),
                m.reply_quote.clone(),
                m.pending_attachment.clone(),
                m.pending_mentions.clone(),
            )
        };
        let text_value = self.draft.text.trim().to_string();
        if let Some(message_id) = editing {
            if !text_value.is_empty() {
                self.commit_edit(target, message_id, text_value, act);
            }
            return;
        }
        if text_value.is_empty() && attachment.is_none() {
            return;
        }
        self.sending = true;
        self.last_typing_sent = None;
        self.draft.replace_text("");
        self.dismiss_mentions(act);
        {
            let mut m = self.model.borrow_mut();
            m.error = None;
            m.pending_attachment = None;
            m.pending_mentions.clear();
        }
        if let Some(path) = attachment {
            let mut args = send_attachment_args(&target.chat, &path, &text_value, reply_to.as_deref(), target.thread);
            apply_reply_quote(&mut args, reply_to.as_deref(), reply_quote.as_ref());
            let restore_text = text_value;
            let restore_path = path;
            act.call_within::<Telegram>("telegram_send_attachment", args, DOWNLOAD_WAIT, move |t, result, act| {
                t.sending = false;
                if !target.is_current(&t.model.borrow()) {
                    if let Err(error) = &result {
                        act.error(format!("Файл не отправлен в предыдущем чате: {error}"));
                    } else {
                        t.chats_dirty = true;
                    }
                    act.redraw();
                    return;
                }
                match result {
                    Ok(message) => {
                        let mut m = t.model.borrow_mut();
                        m.reply_to = None;
                        m.reply_quote = None;
                        m.push_message(&message);
                        drop(m);
                        act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                    }
                    Err(error) => {
                        if t.draft.text.is_empty() && !restore_text.is_empty() {
                            t.draft.replace_text(restore_text);
                        }
                        let mut m = t.model.borrow_mut();
                        if m.pending_attachment.is_none() {
                            m.pending_attachment = Some(restore_path);
                        }
                        m.error = Some(format!("Файл не отправлен: {error}"));
                    }
                }
                act.tx.focus("telegram-composer", false);
                act.redraw();
            });
        } else {
            let entities = build_mention_entities(&text_value, &mentions);
            let mut args = send_message_args(&target.chat, &text_value, reply_to.as_deref(), target.thread, entities);
            apply_reply_quote(&mut args, reply_to.as_deref(), reply_quote.as_ref());
            let restore_text = text_value;
            act.call_within::<Telegram>("telegram_send_message", args, SEND_WAIT, move |t, result, act| {
                t.sending = false;
                if !target.is_current(&t.model.borrow()) {
                    if let Err(error) = &result {
                        act.error(format!("Не отправлено в предыдущем чате: {error}"));
                    } else {
                        t.chats_dirty = true;
                    }
                    act.redraw();
                    return;
                }
                match result {
                    Ok(message) => {
                        let mut m = t.model.borrow_mut();
                        m.reply_to = None;
                        m.reply_quote = None;
                        m.push_message(&message);
                        drop(m);
                        t.chats_dirty = true;
                        act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                    }
                    Err(error) => {
                        if t.draft.text.is_empty() {
                            t.draft.replace_text(restore_text);
                        }
                        t.model.borrow_mut().error = Some(format!("Не отправлено: {error}"));
                    }
                }
                act.tx.focus("telegram-composer", false);
                act.redraw();
            });
        }
        act.redraw();
    }

    pub(crate) fn reply(&mut self, id: String, act: &mut Act<'_>) {
        if !self.interaction.may(&id, "can_be_replied") { return; }
        self.dismiss_message_menu(act);
        self.cancel_edit(act);
        {
            let mut m = self.model.borrow_mut();
            let quote = self.quote_for(&m, &id);
            m.reply_quote = quote;
            m.reply_to = Some(id);
            m.editing = None;
            m.revision += 1;
        }
        act.tx.focus("telegram-composer", false);
        act.redraw();
    }

    pub(crate) fn edit_message(&mut self, id: String, act: &mut Act<'_>) {
        if self.sending || !self.interaction.may(&id, "can_be_edited") {
            return;
        }
        self.dismiss_message_menu(act);
        self.dismiss_mentions(act);
        let (target, text, prior) = {
            let m = self.model.borrow();
            let Some(target) = ComposerTarget::capture(&m) else { return };
            let Some(message) = m.message(&id) else { return };
            // The current backend is editMessageText, not editMessageCaption.
            if !message.outgoing || message.text.is_empty() || message.attachment_kind.is_some()
                || m.can_edit_existing == Some(false)
            {
                return;
            }
            let prior = (!self.edit_state.active()).then(|| editing::ComposerDraft::snapshot(&self.draft, &m));
            (target, message.text.clone(), prior)
        };
        self.edit_state.begin(target, || prior.unwrap_or_default());
        self.draft = TextEdit::new(text);
        self.mention_dirty_at = None;
        self.mention_seq = self.mention_seq.wrapping_add(1);
        {
            let mut m = self.model.borrow_mut();
            m.editing = Some(id);
            m.reply_to = None;
            m.reply_quote = None;
            m.pending_attachment = None;
            m.pending_mentions.clear();
            m.mention_query = None;
            m.members.clear();
            m.menu_for = None;
            m.revision += 1;
        }
        act.tx.focus("telegram-composer", false);
        act.redraw();
    }

    pub(crate) fn cancel_edit(&mut self, act: &mut Act<'_>) -> bool {
        if !self.edit_state.active() && self.model.borrow().editing.is_none() {
            return false;
        }
        let target = ComposerTarget::capture(&self.model.borrow());
        let draft = self.edit_state.end(target.as_ref());
        {
            let mut m = self.model.borrow_mut();
            if let Some(draft) = draft {
                draft.restore(&mut self.draft, &mut m);
            } else if m.editing.take().is_some() {
                self.draft.replace_text("");
            }
            m.revision += 1;
        }
        act.redraw();
        true
    }

    fn commit_edit(&mut self, target: ComposerTarget, id: String, text: String, act: &mut Act<'_>) {
        {
            let m = self.model.borrow();
            if m.can_edit_existing == Some(false)
                || m.message(&id).is_none_or(|msg| !msg.outgoing || msg.attachment_kind.is_some())
            {
                return;
            }
        }
        let args = edit_message_args(&target.chat, &id, &text);
        let view_request = self.view_request;
        self.sending = true;
        self.model.borrow_mut().error = None;
        act.call_within::<Telegram>("telegram_edit_message", args, SEND_WAIT, move |t, result, act| {
            t.sending = false;
            let same_target = target.is_current(&t.model.borrow());
            let still_editing = t.view_request == view_request && same_target
                && t.model.borrow().editing.as_deref() == Some(id.as_str());
            match result {
                Ok(message) => {
                    t.chats_dirty = true;
                    if same_target {
                        t.model.borrow_mut().replace_message(&id, &message);
                    }
                    if still_editing {
                        t.cancel_edit(act);
                        act.tx.focus("telegram-composer", false);
                    }
                }
                Err(error) if still_editing => {
                    t.model.borrow_mut().error = Some(format!("Не изменено: {error}"));
                }
                Err(error) => act.error(format!("Не изменено в предыдущем редакторе: {error}")),
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn copy_message(&mut self, id: &str, act: &mut Act<'_>) {
        self.dismiss_message_menu(act);
        let text = {
            let m = self.model.borrow();
            m.message(id).filter(|msg| self.can_copy_message(&m, msg)).map(|msg| {
                if let Some(selected) = self.menu_anchor.selected_for(id) {
                    if self.menu_anchor.selected_range_for(id).and_then(|bytes| msg.text.get(bytes)) == Some(selected) {
                        selected.to_owned()
                    } else { String::new() }
                } else { msg.text.clone() }
            }).unwrap_or_default()
        };
        if !text.is_empty() {
            act.tx.copy(text);
            act.toast("Скопировано");
        }
        act.redraw();
    }

    pub(crate) fn delete_message(&mut self, id: String, revoke: bool, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        self.dismiss_message_menu(act);
        let route = self.view_request;
        let account = self.model.borrow().active_account_id.clone();
        self.busy = true;
        act.call_within::<Telegram>(
            "telegram_delete_messages",
            delete_messages_args(&chat_id, &id, revoke),
            SEND_WAIT,
            move |t, result, act| {
                t.busy = false;
                match result {
                    Ok(_) => {
                        if t.same_message_context(route, &account, &chat_id, &id) {
                            if t.model.borrow().editing.as_deref() == Some(&id) { t.cancel_edit(act); }
                            t.model.borrow_mut().remove_message(&id);
                        }
                        t.chats_dirty = true;
                    }
                    Err(error) if t.view_request == route => t.model.borrow_mut().error = Some(format!("Не удалено: {error}")),
                    Err(_) => {},
                }
                act.redraw();
            },
        );
        act.redraw();
    }

    pub(crate) fn react_emoji(&mut self, id: String, emoji: String, chosen: bool, act: &mut Act<'_>) {
        self.send_reaction(id, Some(emoji), None, chosen, act);
    }

    pub(crate) fn toggle_reaction(&mut self, id: String, reaction: Reaction, act: &mut Act<'_>) {
        if reaction.custom {
            self.send_reaction(id, None, reaction.custom_id, reaction.chosen, act);
        } else {
            self.send_reaction(id, reaction.emoji, None, reaction.chosen, act);
        }
    }

    fn send_reaction(&mut self, id: String, emoji: Option<String>, custom_id: Option<String>, remove: bool, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        self.dismiss_message_menu(act);
        self.busy = true;
        let args = set_reaction_args(&chat_id, &id, emoji.as_deref(), custom_id.as_deref(), remove);
        act.call_within::<Telegram>("telegram_set_reaction", args, SEND_WAIT, move |t, result, act| {
            t.busy = false;
            if let Err(error) = result {
                t.model.borrow_mut().error = Some(format!("Реакция не поставлена: {error}"));
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn forward_to(&mut self, id: String, to: String, act: &mut Act<'_>) {
        let Some(from) = self.model.borrow().open_chat.clone() else { return };
        self.dismiss_message_menu(act);
        self.dismiss_forward(act);
        self.forward_search.replace_text("");
        self.busy = true;
        act.call_within::<Telegram>(
            "telegram_forward_messages",
            forward_messages_args(&from, &to, &id),
            SEND_WAIT,
            move |t, result, act| {
                t.busy = false;
                match result {
                    Ok(_) => {
                        t.chats_dirty = true;
                        act.toast("Переслано");
                    }
                    Err(error) => t.model.borrow_mut().error = Some(format!("Не переслано: {error}")),
                }
                act.redraw();
            },
        );
        act.redraw();
    }

    pub(crate) fn pin_message(&mut self, id: String, unpin: bool, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        let thread_id = self.model.borrow().open_thread_id;
        self.dismiss_message_menu(act);
        self.busy = true;
        let cmd = if unpin { "telegram_unpin_message" } else { "telegram_pin_message" };
        let cid_cb = chat_id.clone();
        act.call_within::<Telegram>(cmd, pin_message_args(&chat_id, &id), SEND_WAIT, move |t, result, act| {
            t.busy = false;
            match result {
                Ok(_) => {
                    if unpin {
                        // The local list drops the message at once so the bar never shows an
                        // unpinned one, then the server answer settles the rest.
                        t.model.borrow_mut().forget_pin(&id);
                        act.toast("Откреплено");
                    } else {
                        t.model.borrow_mut().remember_pin(&id);
                        act.toast("Закреплено");
                    }
                    t.load_pinned(cid_cb, thread_id, act);
                }
                Err(error) => {
                    t.model.borrow_mut().error = Some(format!("Закреп: {error}"));
                    act.toast(format!("Закреп: {error}"));
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    /// Loads every pinned message of the open chat or topic (up to `PIN_LIMIT` newest; the
    /// worker paginates through all of them) so the bar can offer multi-pin navigation
    /// and stays correct after a pin, an unpin or a delete.
    fn load_pinned(&mut self, chat_id: String, thread_id: Option<i64>, act: &mut Act<'_>) {
        let request = self.view_request;
        let mut args = json!({ "chatId": chat_id, "limit": PIN_LIMIT });
        if let Some(tid) = thread_id {
            args["threadId"] = json!(tid);
        }
        act.call_within::<Telegram>("telegram_get_chat_pinned_messages", args, PIN_WAIT, move |t, res, act| {
            if t.view_request != request {
                return;
            }
            if let Ok(value) = res {
                t.model.borrow_mut().take_pins(&value);
                act.redraw();
            }
        });
    }

    /// Steps the pin bar to the next pinned message and jumps there, so several pins in one
    /// chat are reachable from the bar without opening the message menu.
    pub(crate) fn step_pinned(&mut self, step: isize, act: &mut Act<'_>) {
        let Some(pin) = self.model.borrow_mut().step_pin(step) else { return };
        act.redraw();
        self.jump_to_message(pin.id, act);
    }

    /// Unpins the message the bar currently shows. The bar keeps a neighbouring pin, and the
    /// backend answer replaces the list without blanking the slot.
    pub(crate) fn unpin_shown(&mut self, act: &mut Act<'_>) {
        let Some(pin) = self.model.borrow().pinned.clone() else { return };
        self.pin_message(pin.id, true, act);
    }

    pub(crate) fn press_callback_button(&mut self, message_id: String, data: String, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        act.call_within::<Telegram>(
            "telegram_send_callback_query",
            req(json!({ "chatId": chat_id, "messageId": message_id, "data": data })),
            SEND_WAIT,
            move |_t, res, act| match res {
                Ok(val) => {
                    if let Some(txt) = val["text"].as_str().filter(|s| !s.is_empty()) {
                        act.toast(txt.to_string());
                    }
                }
                Err(err) => act.toast(format!("Кнопка: {err}")),
            },
        );
    }

    pub(crate) fn toggle_chat_pin(&mut self, chat_id: String, pinned: bool, act: &mut Act<'_>) {
        self.dismiss_chat_menu(act);
        act.call_within::<Telegram>(
            "telegram_set_pinned_chat",
            req(json!({ "chatId": chat_id, "pinned": pinned })),
            SEND_WAIT,
            move |t, res, act| match res {
                Ok(_) => {
                    t.model.borrow_mut().update_chat_all(&chat_id, |c| c.favorite = pinned);
                    t.chats_dirty = true;
                    act.toast(if pinned { "Чат закреплён" } else { "Чат откреплён" });
                    act.redraw();
                }
                Err(err) => act.toast(format!("Закреп чата: {err}")),
            },
        );
        act.redraw();
    }

    pub(crate) fn toggle_chat_mute(&mut self, chat_id: String, muted: bool, act: &mut Act<'_>) {
        self.dismiss_chat_menu(act);
        act.call_within::<Telegram>(
            "telegram_set_muted",
            req(json!({ "chatId": chat_id, "muted": muted })),
            SEND_WAIT,
            move |t, res, act| match res {
                Ok(_) => {
                    if let Some(c) = t.model.borrow_mut().find_chat_mut(&chat_id) {
                        c.muted = muted;
                    }
                    t.model.borrow_mut().revision += 1;
                    act.toast(if muted { "Уведомления выключены" } else { "Уведомления включены" });
                    act.redraw();
                }
                Err(err) => act.toast(format!("Звук: {err}")),
            },
        );
        act.redraw();
    }

    pub(crate) fn toggle_chat_unread(&mut self, chat_id: String, mark_unread: bool, act: &mut Act<'_>) {
        self.dismiss_chat_menu(act);
        if !mark_unread {
            self.mark_read_if_needed(&chat_id, true, act);
        }
        act.call_within::<Telegram>(
            "telegram_mark_unread",
            req(json!({ "chatId": chat_id, "unread": mark_unread })),
            SEND_WAIT,
            move |t, res, act| {
                if let Err(err) = res {
                    act.toast(format!("Статус прочтения: {err}"));
                } else {
                    t.chats_dirty = true;
                    act.redraw();
                }
            },
        );
        act.redraw();
    }

    pub(crate) fn toggle_chat_archive(&mut self, chat_id: String, archived: bool, act: &mut Act<'_>) {
        self.dismiss_chat_menu(act);
        act.call_within::<Telegram>(
            "telegram_set_archived",
            req(json!({ "chatId": chat_id, "archived": archived })),
            SEND_WAIT,
            move |t, res, act| match res {
                Ok(_) => {
                    t.chats_dirty = true;
                    if t.model.borrow().active_tab == ChatListTab::Archive {
                        t.load_archive(act);
                    }
                    act.toast(if archived { "Перемещено в архив" } else { "Возвращено из архива" });
                    act.redraw();
                }
                Err(err) => act.toast(format!("Архив: {err}")),
            },
        );
        act.redraw();
    }

    pub(crate) fn execute_confirm(&mut self, act: &mut Act<'_>) {
        let Some(action) = self.model.borrow_mut().confirm.take() else { return };
        self.last_confirm = Some(action.clone());
        act.close_popup("tg-confirm");
        match action {
            ConfirmAction::Delete { account, chat_id, message, route, revoke } => {
                let key = if revoke { "can_be_deleted_for_all_users" } else { "can_be_deleted_only_for_self" };
                if self.same_message_context(route, &account, &chat_id, &message)
                    && self.interaction.may(&message, key) {
                    self.delete_message(message, revoke, act);
                }
            }
            ConfirmAction::Forward { account, chat_id, message, route, to, .. } => {
                if self.same_message_context(route, &account, &chat_id, &message)
                    && self.interaction.may(&message, "can_be_forwarded")
                    && self.model.borrow().find_chat(&to).is_some() {
                    self.forward_to(message, to, act);
                }
            }
            ConfirmAction::ClearHistory { chat_id, .. } => {
                let cid_cb = chat_id.clone();
                act.call_within::<Telegram>(
                    "telegram_delete_chat_history",
                    req(json!({ "chatId": chat_id, "removeFromChatList": false, "revoke": false })),
                    SEND_WAIT,
                    move |t, res, act| match res {
                        Ok(_) => {
                            let mut m = t.model.borrow_mut();
                            if m.open_chat.as_deref() == Some(cid_cb.as_str()) {
                                m.messages.clear();
                                m.clear_pins();
                                m.revision += 1;
                            }
                            t.chats_dirty = true;
                            act.toast("История очищена");
                            act.redraw();
                        }
                        Err(err) => act.toast(format!("Очистка: {err}")),
                    },
                );
            }
            ConfirmAction::Logout => {
                act.call_within::<Telegram>("telegram_logout", json!({}), SEND_WAIT, move |t, res, act| {
                    if let Err(err) = res {
                        t.model.borrow_mut().error = Some(format!("Выход: {err}"));
                    } else {
                        t.model.borrow_mut().clear_chat();
                        t.load_status(act);
                    }
                    act.redraw();
                });
            }
        }
        act.redraw();
    }

    pub(crate) fn switch_account(&mut self, account_id: String, act: &mut Act<'_>) {
        self.dismiss_accounts(act);
        self.close_chat(Some(act));
        act.call_within::<Telegram>(
            "telegram_switch_account",
            json!({ "accountId": account_id }),
            LAZY_READ_WAIT,
            move |t, res, act| match res {
                Ok(_) => {
                    t.load_status(act);
                    t.load_chats(act);
                    t.load_folders(act);
                    act.toast("Аккаунт переключён");
                }
                Err(err) => t.model.borrow_mut().error = Some(format!("Смена аккаунта: {err}")),
            },
        );
        act.redraw();
    }

    pub(crate) fn add_account(&mut self, act: &mut Act<'_>) {
        self.dismiss_accounts(act);
        self.close_chat(Some(act));
        act.call_within::<Telegram>("telegram_add_account", json!({}), LAZY_READ_WAIT, move |t, res, act| {
            if let Err(err) = res {
                t.model.borrow_mut().error = Some(format!("Новый аккаунт: {err}"));
            } else {
                t.load_status(act);
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn open_settings(&mut self, act: &mut Act<'_>) {
        self.dismiss_panel_popups(act);
        let key = if self.model.borrow().needs_auth() { "telegram-auth-settings-btn" } else { "telegram-settings-btn" };
        self.transition_main(Some(key), act);
        {
            let mut m = self.model.borrow_mut();
            m.show_settings = true;
            m.show_accounts = false;
            m.chat_menu_for = None;
            m.menu_for = None;
            m.forward_for = None;
            m.error = None;
            m.revision += 1;
        }
        self.settings_offset.set((0.0, 0.0));
        act.call_within::<Telegram>("telegram_get_config", json!({}), READ_WAIT, move |t, res, act| {
            if let Ok(cfg) = res {
                t.cfg_api_id.replace_text(cfg["apiId"].as_str().unwrap_or_default().to_string());
                t.cfg_api_hash.replace_text(cfg["apiHash"].as_str().unwrap_or_default().to_string());
                t.cfg_tdjson.replace_text(cfg["tdjsonPath"].as_str().unwrap_or_default().to_string());
                t.cfg_proxy_host.replace_text(cfg["proxyHost"].as_str().unwrap_or_default().to_string());
                t.cfg_proxy_port.replace_text(cfg["proxyPort"].as_u64().map(|p| p.to_string()).unwrap_or_default());
                let mut m = t.model.borrow_mut();
                m.proxy_kind = ProxyKind::from_str(cfg["proxyType"].as_str());
                m.api_hash_configured = cfg["apiHashConfigured"].as_bool().unwrap_or(false);
                m.config_loaded = true;
                m.revision += 1;
                drop(m);
                act.redraw();
            }
        });
        if self.model.borrow().authorized {
            self.load_storage_stats(act);
        }
        act.redraw();
    }

    pub(crate) fn close_settings(&mut self, act: &mut Act<'_>) {
        if !self.model.borrow().show_settings { return; }
        let needs_auth = self.model.borrow().needs_auth();
        self.model.borrow_mut().show_settings = false;
        if needs_auth {
            let target = Placement { x: 0.0, y: 0.0, w: PANEL_W, h: PANEL_H };
            let origin = self.menu_anchor.local_rect_or("telegram-settings-back", Placement { x: PANEL_W - 50.0, y: 10.0, w: 28.0, h: 28.0 });
            let origin = unidtk_ui::surface::project_origin(origin, target);
            act.open_transition("tg-auth", target, origin, 9.0, 0.0);
        } else {
            self.transition_main(Some("telegram-settings-back"), act);
        }
        act.redraw();
    }

    fn load_storage_stats(&mut self, act: &mut Act<'_>) {
        let epoch = self.account_epoch;
        act.call_within::<Telegram>("telegram_storage_stats", json!({}), READ_WAIT, move |t, res, act| {
            if t.account_epoch != epoch {
                return;
            }
            if let Ok(val) = res {
                t.model.borrow_mut().storage = Some(StorageStats {
                    files_size: val["filesSize"].as_i64().unwrap_or(0),
                    file_count: val["fileCount"].as_i64().unwrap_or(0),
                    database_size: val["databaseSize"].as_i64().unwrap_or(0),
                });
                act.redraw();
            }
        });
    }

    pub(crate) fn save_settings(&mut self, act: &mut Act<'_>) {
        let proxy_kind = self.model.borrow().proxy_kind;
        let port = self.cfg_proxy_port.text.trim().parse::<u16>().ok();
        let host = self.cfg_proxy_host.text.trim().to_string();
        let cfg = json!({
            "apiId": self.cfg_api_id.text.trim(),
            "apiHash": self.cfg_api_hash.text.trim(),
            "tdjsonPath": self.cfg_tdjson.text.trim(),
            "proxyType": proxy_kind.as_config_str(),
            "proxyHost": if host.is_empty() { Value::Null } else { json!(host) },
            "proxyPort": port,
        });
        let had_new_hash = !self.cfg_api_hash.text.trim().is_empty();
        act.call_within::<Telegram>("telegram_save_config", json!({ "config": cfg }), SEND_WAIT, move |t, res, act| {
            match res {
                Ok(_) => {
                    if had_new_hash {
                        t.cfg_api_hash.replace_text("");
                        t.model.borrow_mut().api_hash_configured = true;
                    }
                    act.toast("Настройки сохранены");
                }
                Err(err) => t.model.borrow_mut().error = Some(format!("Сохранение: {err}")),
            }
            act.redraw();
        });
    }

    pub(crate) fn optimize_storage(&mut self, act: &mut Act<'_>) {
        if self.model.borrow().optimizing_storage {
            return;
        }
        self.model.borrow_mut().optimizing_storage = true;
        act.redraw();
        act.call_within::<Telegram>("telegram_optimize_storage", json!({}), OPTIMIZE_WAIT, move |t, res, act| {
            t.model.borrow_mut().optimizing_storage = false;
            match res {
                Ok(val) => {
                    let freed = val["freedBytes"].as_i64().unwrap_or(0);
                    act.toast(format!("Очищено кеша: {}", model::format_bytes(freed)));
                    t.load_storage_stats(act);
                }
                Err(err) => t.model.borrow_mut().error = Some(format!("Очистка кеша: {err}")),
            }
            act.redraw();
        });
    }

    pub(crate) fn restart_client(&mut self, act: &mut Act<'_>) {
        act.call_within::<Telegram>("telegram_restart", json!({}), SEND_WAIT, move |t, res, act| {
            match res {
                Ok(_) => {
                    t.load_status(act);
                    act.toast("Telegram перезапущен");
                }
                Err(err) => t.model.borrow_mut().error = Some(format!("Перезапуск: {err}")),
            }
            act.redraw();
        });
    }

    pub(crate) fn submit_auth(&mut self, act: &mut Act<'_>) {
        if self.auth_busy {
            return;
        }
        let state = self.model.borrow().auth_state.clone();
        let primary = self.auth_input.text.trim().to_string();
        if primary.is_empty() {
            return;
        }
        let extra = self.auth_extra.text.trim().to_string();
        let (cmd, args) = match state.as_str() {
            "WaitPhoneNumber" | "waitPhoneNumber" => ("telegram_set_phone", json!({ "phone": { "phoneNumber": primary } })),
            "WaitCode" | "waitCode" => ("telegram_check_code", json!({ "code": { "code": primary } })),
            "WaitPassword" | "waitPassword" => ("telegram_check_password", json!({ "password": { "password": primary } })),
            "WaitEmailAddress" | "waitEmailAddress" => ("telegram_set_email", json!({ "email": { "emailAddress": primary } })),
            "WaitEmailCode" | "waitEmailCode" => ("telegram_check_email_code", json!({ "code": { "code": primary } })),
            "WaitRegistration" | "waitRegistration" => (
                "telegram_register_user",
                json!({ "registration": { "firstName": primary, "lastName": if extra.is_empty() { Value::Null } else { json!(extra) } } }),
            ),
            _ => return,
        };
        self.auth_busy = true;
        self.model.borrow_mut().error = None;
        act.call_within::<Telegram>(cmd, args, SEND_WAIT, move |t, res, act| {
            t.auth_busy = false;
            match res {
                Ok(_) => {
                    t.auth_input.replace_text("");
                    t.auth_extra.replace_text("");
                    t.load_status(act);
                    t.load_chats(act);
                }
                Err(err) => t.model.borrow_mut().error = Some(format!("Вход: {err}")),
            }
            act.redraw();
        });
        act.redraw();
    }

    pub(crate) fn open_link(&mut self, url: &str, act: &mut Act<'_>) {
        let trimmed = url.trim();
        if trimmed.starts_with("https://t.me/") || trimmed.starts_with("tg://resolve?") {
            self.resolve_native_link(trimmed, act);
        } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") || trimmed.starts_with("mailto:") {
            if let Err(error) = act.tx.open_url(trimmed) {
                act.toast(format!("Не удалось открыть ссылку: {error}"));
            }
        } else {
            act.toast("Неподдерживаемая ссылка");
        }
    }

    fn flush_close_if_settled(&self, open: bool, progress: f32) -> bool {
        let showing = open || progress > 0.0;
        self.panel_rendered.set(showing);
        if !showing && self.pending_close.replace(false) {
            self.thread_offset.set((0.0, 0.0));
            self.chat_offset.set((0.0, 0.0));
            self.model.borrow_mut().clear_transient_on_collapse();
        }
        showing
    }

    fn set_shown(&mut self, visible: bool, act: &mut Act<'_>) {
        if visible {
            self.pending_close.set(false);
            if self.clear_draft_pending.replace(false) {
                self.draft.replace_text("");
            }
            if self.chats_stale {
                self.chats_stale = false;
                self.load_chats(act);
            }
            return;
        }
        self.chats_dirty = false;
        self.reads.reset();
        self.player = None;
        self.inline_media = None;
        self.menu_anchor.clear();
        self.interaction.reset();
        self.persist_composer_draft();
        let open_chat_to_close = self.model.borrow().open_chat.clone();
        if let Some(cid) = open_chat_to_close {
            if self.last_typing_sent.take().is_some() {
                act.send("telegram_send_chat_action", req(json!({ "chatId": cid, "action": "cancel" })));
            }
            act.send("telegram_close_chat", json!({ "chatId": cid }));
        }
        self.search.replace_text("");
        self.thread_search.replace_text("");
        self.forward_search.replace_text("");
        self.search_dirty_at = None;
        self.mention_dirty_at = None;
        self.auto_load_older.set(false);
        if self.panel_rendered.get() {
            self.next_request();
            self.pending_open_retry = None;
            self.downloads.clear_for_chat();
            self.pending_close.set(true);
            self.clear_draft_pending.set(!self.draft.text.is_empty());
        } else {
            self.close_chat(None);
            self.model.borrow_mut().clear_transient_on_collapse();
        }
    }
}

impl Widget for Telegram {
    fn sync(&mut self, record: &Value) {
        if record["showSettings"].as_bool().unwrap_or(false) {
            self.model.borrow_mut().show_settings = true;
        }
    }

    fn content(&self, v: &View<'_>) -> Option<El> {
        let mut out = el().absolute(0.0, 0.0).size(v.frame.w, v.frame.h);
        if self.flush_close_if_settled(v.open, v.progress) {
            out = out.child(view::panel(v, self));
        }
        // Collapsed dock strip fades out cleanly early in the morph so avatars never paint over the panel.
        if !v.open && v.progress == 0.0 {
            out = out.child(view::strip(v, &self.model));
        } else if v.progress < 0.35 {
            let alpha = (1.0 - v.progress / 0.35).clamp(0.0, 1.0);
            out = out.child(view::strip(v, &self.model).opacity(alpha));
        }
        Some(out)
    }

    fn shown(&mut self, visible: bool, act: &mut Act<'_>) {
        self.notify_ui_open(visible, act);
        self.set_shown(visible, act);
    }

    fn surface(&self, _v: &View<'_>) -> Option<Surface> {
        Some(Surface { size: SurfaceSize::Box(PANEL_W, PANEL_H), nest: None })
    }

    fn surface_anchor(&self) -> Option<SurfaceAnchor> {
        Some(SurfaceAnchor::GrowLeft)
    }

    fn on_connected(&mut self, act: &mut Act<'_>) {
        self.load_status(act);
        self.load_chats(act);
        self.load_folders(act);
    }

    fn on_gap(&mut self, _event: &str, act: &mut Act<'_>) {
        self.load_status(act);
        self.load_chats(act);
        self.load_folders(act);
    }

    fn on_event(&mut self, name: &str, payload: &Value, snapshot: bool, act: &mut Act<'_>) {
        match name {
            "telegram-connection-state" => {
                self.model.borrow_mut().connection = payload["state"].as_str().unwrap_or_default().to_string();
                act.redraw();
            }
            "telegram-open-uri" if !snapshot && self.panel_rendered.get() => {
                if let Some(url) = payload.as_str().or_else(|| payload["uri"].as_str()) {
                    if url.starts_with("tg://resolve?") || url.starts_with("https://t.me/") {
                        self.resolve_native_link(url, act);
                    }
                }
            }
            "telegram-status-update" => {
                let authorized = payload["authorized"].as_bool().unwrap_or(false)
                    || payload["authState"].as_str() == Some("Ready");
                self.apply_status(payload);
                if authorized {
                    self.load_folders(act);
                    if self.model.borrow().show_settings && self.model.borrow().storage.is_none() {
                        self.load_storage_stats(act);
                    }
                    if self.archive_reload_on_ready {
                        self.archive_reload_on_ready = false;
                        if self.model.borrow().active_tab == ChatListTab::Archive {
                            self.load_archive(act);
                        }
                    }
                    if let Some(fid) = self.folder_reload_on_ready.take() {
                        if self.model.borrow().active_tab == ChatListTab::Folder(fid) {
                            self.load_folder_chats(fid, act);
                        }
                    }
                    if let Some(pending) = self.pending_open_retry.take() {
                        if !self.pending_close.get() {
                            match pending {
                                PendingOpen::Forum { chat_id, title } => {
                                    if self.model.borrow().open_chat.as_deref() == Some(chat_id.as_str()) {
                                        self.open_forum_inner(chat_id, title, false, act);
                                        return;
                                    }
                                }
                                PendingOpen::Thread { chat_id, title, thread_id, thread_title } => {
                                    if self.model.borrow().open_chat.as_deref() == Some(chat_id.as_str()) {
                                        self.open_thread_inner(chat_id, title, thread_id, thread_title, LAZY_READ_WAIT, false, act);
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    if self.panel_rendered.get() {
                        self.chats_dirty = true;
                    } else {
                        self.chats_stale = true;
                    }
                }
                act.redraw();
            }
            "telegram-topic-update" if !snapshot => {
                if self.model.borrow_mut().update_topic_info(payload) { act.redraw(); }
            }
            "telegram-access-update" if !snapshot => {
                let Some(cid) = payload["chatId"].as_str() else { return };
                let current = {
                    let m = self.model.borrow();
                    m.open_chat.as_deref() == Some(cid) && !m.show_topics
                        && payload["accountId"].as_str() == Some(m.active_account_id.as_str())
                };
                if current { self.load_composer_access(cid, act); }
            }
            "telegram-chat-update" => {
                if !snapshot {
                    // Refresh even while collapsed so the desktop avatar strip reflects read
                    // receipts from other devices; `telegram_chats` never wakes a stopped worker.
                    self.chats_dirty = true;
                    if !self.panel_rendered.get() {
                        self.chats_stale = false;
                    }
                }
            }
            "telegram-folders-update" => {
                self.model.borrow_mut().take_folders(payload);
                act.redraw();
            }
            "telegram-user-status" => {
                let uid = payload["userId"].as_str().unwrap_or_default();
                let st = payload["status"].as_str().unwrap_or_default();
                if !uid.is_empty() && self.model.borrow_mut().on_user_status(uid, st) {
                    act.redraw();
                }
            }
            "telegram-chat-meta" => {
                let cid = payload["chatId"].as_str().unwrap_or_default();
                if !cid.is_empty() {
                    let members = payload["memberCount"].as_i64().map(|n| n as i32);
                    let online = payload["onlineMemberCount"].as_i64().map(|n| n as i32);
                    if self.model.borrow_mut().set_chat_meta(cid, members, online) {
                        act.redraw();
                    }
                }
            }
            "telegram-chat-read-outbox" => {
                let cid = payload["chatId"].as_str().unwrap_or_default();
                let rid = payload["lastReadOutboxMessageId"].as_str().unwrap_or_default();
                if !cid.is_empty() && !rid.is_empty() && self.model.borrow_mut().on_read_outbox(cid, rid) {
                    act.redraw();
                }
            }
            "telegram-chat-action" => {
                if !snapshot && self.panel_rendered.get() {
                    let cid = payload["chatId"].as_str().unwrap_or_default();
                    let sender = payload["senderName"].as_str().unwrap_or_default();
                    let action = payload["action"].as_str().unwrap_or("cancel");
                    if !cid.is_empty() {
                        self.model.borrow_mut().on_chat_action(cid, sender, action, Instant::now() + PEER_ACTION_TTL);
                        act.redraw();
                    }
                }
            }
            "telegram-message-new" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                let ev_thread = payload["threadId"].as_i64().filter(|&id| id != 0);
                let message = &payload["message"];
                let (open_matches, detached) = {
                    let m = self.model.borrow();
                    (
                        !self.pending_close.get()
                            && !m.show_topics
                            && m.open_chat.as_deref() == Some(chat_id)
                            && (m.open_thread_id.is_none() || m.open_thread_id == ev_thread),
                        m.detached_history,
                    )
                };
                {
                    let mut m = self.model.borrow_mut();
                    m.update_topic_preview(chat_id, ev_thread, message);
                    m.on_message_new_chat_update(chat_id, message);
                }
                if open_matches && !detached {
                    self.model.borrow_mut().push_message(message);
                    self.queue_missing_downloads(act);
                    // The scroll surface, not a 120 px heuristic, owns bottom stickiness.
                    if message["from"].as_str() == Some("me") {
                        act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                    }
                }
                act.redraw();
            }
            "telegram-attachment-ready" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    let path = payload["path"].as_str().unwrap_or_default();
                    let changed = if payload["isThumbnail"].as_bool() == Some(true) {
                        self.model.borrow_mut().set_thumbnail_path(payload["messageId"].as_str(), path)
                    } else {
                        self.model.borrow_mut().set_attachment_path(payload["messageId"].as_str(), path)
                    };
                    if changed {
                        act.redraw();
                    }
                }
            }
            "telegram-message-edited" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    if let Some(id) = payload["messageId"].as_str() {
                        self.model.borrow_mut().replace_message(id, &payload["message"]);
                        act.redraw();
                    }
                }
            }
            "telegram-message-deleted" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    if let Some(ids) = payload["messageIds"].as_array() {
                        let editing = self.model.borrow().editing.clone();
                        if editing.is_some_and(|id| ids.iter().any(|v| v.as_str() == Some(&id))) {
                            self.cancel_edit(act);
                        }
                        let mut m = self.model.borrow_mut();
                        for id in ids.iter().filter_map(Value::as_str) {
                            m.remove_message(id);
                        }
                    }
                    act.redraw();
                }
            }
            "telegram-message-sent" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    if let (Some(old), Some(message)) = (payload["oldMessageId"].as_str(), payload.get("message")) {
                        self.model.borrow_mut().replace_message(old, message);
                        act.redraw();
                    }
                }
            }
            "telegram-message-send-failed" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                let thread_id = payload["threadId"].as_i64().filter(|&id| id > 0);
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) && self.model.borrow().open_thread_id == thread_id {
                    if let (Some(old), Some(message)) = (payload["oldMessageId"].as_str(), payload.get("message")) {
                        self.model.borrow_mut().replace_message(old, message);
                    }
                    let reason = payload["error"].as_str().unwrap_or("не отправлено");
                    self.model.borrow_mut().error = Some(format!("Не отправлено: {reason}"));
                    act.redraw();
                }
            }
            "telegram-message-reactions" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    if let Some(id) = payload["messageId"].as_str() {
                        self.model.borrow_mut().take_reactions(id, payload);
                        act.redraw();
                    }
                }
            }
            "telegram-message-pinned" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                let (matches, tid) = {
                    let m = self.model.borrow();
                    (m.open_chat.as_deref() == Some(chat_id), m.open_thread_id)
                };
                if matches {
                    if let (Some(msg_id), Some(is_pinned)) = (
                        payload["messageId"].as_str(),
                        payload["isPinned"].as_bool(),
                    ) {
                        self.model.borrow_mut().set_message_pinned(msg_id, is_pinned);
                        act.redraw();
                    }
                    // Both a pin and an unpin re-read the list: another member may have
                    // pinned a second message, and a cleared slot must not hide it.
                    self.load_pinned(chat_id.to_string(), tid, act);
                }
            }
            _ => {}
        }
    }

    fn wake(&self, _now: &unidtk_ui::widget::LocalTime) -> Option<f64> {
        let mut soonest: Option<f64> = None;
        let mut push = |secs: f64| {
            let s = secs.max(0.05);
            soonest = Some(soonest.map_or(s, |cur| cur.min(s)));
        };
        if self.auto_load_older.get() {
            push(0.05);
        }
        if self.chats_dirty {
            push(0.4);
        }
        if !self.panel_rendered.get() && self.clear_draft_pending.get() {
            push(0.05);
        }
        let now = Instant::now();
        if let Some(due) = self.reads.wake(now) { push(due); }
        if let Some(due) = self.topic_due { push(due.saturating_duration_since(now).as_secs_f64()); }
        if let Some(due) = self.player.as_ref().and_then(player::Playback::wake) { push(due); }
        if let Some(due) = self.inline_media.as_ref().and_then(voice_player::InlineMedia::wake) { push(due); }
        if let Some((_, at)) = &self.player_closing {
            push((*at + Duration::from_secs(4)).saturating_duration_since(now).as_secs_f64());
        }
        if let Some(due) = self.search_dirty_at {
            push(due.saturating_duration_since(now).as_secs_f64());
        }
        if let Some(due) = self.mention_dirty_at {
            push(due.saturating_duration_since(now).as_secs_f64());
        }
        if let Some(exp) = self.model.borrow().chat_actions.values().map(|a| a.expires_at).min() {
            push(exp.saturating_duration_since(now).as_secs_f64());
        }
        soonest
    }

    fn tick(&mut self, _now: &unidtk_ui::widget::LocalTime, act: &mut Act<'_>) -> bool {
        let mut changed = false;
        let now = Instant::now();
        if self.player_closing.as_ref().is_some_and(|(_, at)| now.duration_since(*at) >= Duration::from_secs(4)) {
            self.player_closing = None;
            changed = true;
        }
        changed |= self.player.as_mut().is_some_and(player::Playback::tick);
        // The inline clip paints its own row: repaint on every tick while it loads or
        // plays, and on any state flip (Ended, a collected transcode, an error) so the
        // final frame is never missed. When paused or ended `wake` returns None and the
        // row costs nothing (`r[shell.wake-schedule]`).
        if let Some(media) = self.inline_media.as_mut() {
            let before = Self::inline_state(media);
            let ticked = media.tick();
            if ticked || Self::inline_state(media) != before {
                changed = true;
            }
        }
        self.flush_visible_reads(now, act);
        if self.topic_due.is_some_and(|due| now >= due) {
            self.load_topics(false, false, act);
            changed = true;
        }
        if !self.panel_rendered.get() && self.clear_draft_pending.replace(false) {
            self.draft.replace_text("");
        }
        if self.auto_load_older.replace(false) {
            self.load_older(act);
            changed = true;
        }
        if self.chats_dirty {
            self.chats_dirty = false;
            self.load_chats(act);
            let active_tab = self.model.borrow().active_tab;
            if let ChatListTab::Folder(fid) = active_tab {
                self.load_folder_chats(fid, act);
            }
            changed = true;
        }
        if self.search_dirty_at.is_some_and(|due| now >= due) {
            self.search_dirty_at = None;
            self.run_server_chat_search(act);
            changed = true;
        }
        if self.mention_dirty_at.is_some_and(|due| now >= due) {
            self.mention_dirty_at = None;
            self.run_mention_search(act);
            changed = true;
        }
        if self.model.borrow_mut().prune_expired_actions(now) {
            changed = true;
        }
        changed
    }

    fn escape(&mut self, act: &mut Act<'_>) -> bool {
        self.cancel_media_request();
        if self.player.is_some() { self.dismiss_player(act); return true; }
        if self.model.borrow().lightbox.is_some() { self.dismiss_lightbox(act); return true; }
        if self.model.borrow().confirm.is_some() { self.dismiss_confirm(act); return true; }
        if self.model.borrow().forward_for.is_some() { self.dismiss_forward(act); return true; }
        if self.model.borrow().menu_for.is_some() { self.dismiss_message_menu(act); return true; }
        if self.model.borrow().chat_menu_for.is_some() { self.dismiss_chat_menu(act); return true; }
        if self.model.borrow().show_accounts { self.dismiss_accounts(act); return true; }
        if self.model.borrow().mention_query.is_some() { self.dismiss_mentions(act); return true; }
        {
            let mut m = self.model.borrow_mut();
            if m.show_in_chat_search {
                m.show_in_chat_search = false;
                m.search_results.clear();
                m.highlighted_msg = None;
                m.revision += 1;
                drop(m);
                self.thread_search.replace_text("");
                act.tx.focus("telegram-composer", false);
                return true;
            }
            if m.show_topics && !self.topic_search.text.is_empty() {
                drop(m);
                self.topic_search.replace_text("");
                self.on_topic_search(act);
                return true;
            }
            if m.editing.is_some() {
                drop(m);
                return self.cancel_edit(act);
            }
            if m.reply_to.take().is_some() || m.pending_attachment.take().is_some() {
                m.reply_quote = None;
                return true;
            }
            if m.show_settings {
                drop(m);
                self.close_settings(act);
                return true;
            }
        }
        if self.model.borrow().can_return_to_topics() {
            self.back_to_topics(act);
            return true;
        }
        if self.model.borrow().open_chat.is_some() {
            self.close_chat(Some(act));
            return true;
        }
        false
    }

    fn outside(&mut self, act: &mut Act<'_>) -> bool {
        self.cancel_media_request();
        let mut closed = false;
        if self.player.is_some() { self.dismiss_player(act); closed = true; }
        if self.model.borrow().lightbox.is_some() { self.dismiss_lightbox(act); closed = true; }
        if self.model.borrow().confirm.is_some() { self.dismiss_confirm(act); closed = true; }
        if self.model.borrow().forward_for.is_some() { self.dismiss_forward(act); closed = true; }
        if self.model.borrow().menu_for.is_some() { self.dismiss_message_menu(act); closed = true; }
        if self.model.borrow().chat_menu_for.is_some() { self.dismiss_chat_menu(act); closed = true; }
        if self.model.borrow().show_accounts { self.dismiss_accounts(act); closed = true; }
        if self.model.borrow().mention_query.is_some() { self.dismiss_mentions(act); closed = true; }
        self.menu_anchor.clear();
        closed
    }

    fn surface_wheel(&mut self, x: f32, _y: f32, delta: f32, _touchpad: bool, act: &mut Act<'_>) -> bool {
        let (key, cell) = {
            let m = self.model.borrow();
            if x < SIDEBAR_W {
                ("telegram-chat-scroll", &self.chat_offset)
            } else if m.show_settings {
                ("telegram-settings", &self.settings_offset)
            } else if m.show_topics {
                ("telegram-topics-scroll", &self.topics_offset)
            } else if m.open_chat.is_some() {
                ("telegram-thread-scroll", &self.thread_offset)
            } else {
                ("telegram-chat-scroll", &self.chat_offset)
            }
        };
        let (cur, max) = cell.get();
        let next = (cur - delta * 0.85).clamp(0.0, max.max(0.0));
        cell.set((next, max));
        if key == "telegram-thread-scroll" && max > 160.0 && cur > 40.0 && next <= 40.0 {
            self.auto_load_older.set(true);
        }
        act.tx.scroll_to_y(key, next);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_composer_results_cannot_cross_accounts_or_forum_topics() {
        let mut model = Model::default();
        model.active_account_id = "one".into();
        model.open_chat = Some("42".into());
        model.open_thread_id = Some(9);
        let target = ComposerTarget::capture(&model).unwrap();
        assert!(target.is_current(&model));

        model.open_thread_id = Some(10);
        assert!(!target.is_current(&model));
        model.open_thread_id = None;
        model.open_thread_title = None;
        let flat = ComposerTarget::capture(&model).unwrap();
        model.open_thread_title = Some("General".into());
        assert!(!flat.is_current(&model));
        model.open_thread_title = None;
        model.open_thread_id = Some(9);
        model.show_topics = true;
        assert!(ComposerTarget::capture(&model).is_none());
        assert!(!target.is_current(&model));
        model.show_topics = false;

        model.open_chat = Some("43".into());
        assert!(!target.is_current(&model));
        model.open_chat = Some("42".into());
        model.active_account_id = "two".into();
        assert!(!target.is_current(&model));
    }

    #[test]
    fn write_command_payloads_wrap_request_envelope() {
        let s = send_message_args("42", "hello", Some("7"), Some(9), vec![]);
        assert_eq!(s["request"]["chatId"], "42");
        assert_eq!(s["request"]["text"], "hello");
        assert_eq!(s["request"]["replyToMessageId"], "7");
        assert_eq!(s["request"]["messageThreadId"], 9);

        let a = send_attachment_args("42", "C:\\a.png", "cap", None, None);
        assert_eq!(a["request"]["chatId"], "42");
        assert_eq!(a["request"]["path"], "C:\\a.png");
        assert_eq!(a["request"]["caption"], "cap");

        let e = edit_message_args("42", "10", "new");
        assert_eq!(e["request"]["messageId"], "10");
        assert_eq!(e["request"]["text"], "new");

        let d = delete_messages_args("42", "10", true);
        assert_eq!(d["request"]["messageIds"], json!(["10"]));
        assert_eq!(d["request"]["revoke"], true);

        let r = set_reaction_args("42", "10", Some("🔥"), None, false);
        assert_eq!(r["request"]["emoji"], "🔥");
        assert_eq!(r["request"]["remove"], false);

        let f = forward_messages_args("1", "2", "10");
        assert_eq!(f["request"]["fromChatId"], "1");
        assert_eq!(f["request"]["toChatId"], "2");

        let p = pin_message_args("42", "10");
        assert_eq!(p["request"]["chatId"], "42");
        assert_eq!(p["request"]["messageId"], "10");
    }

    #[test]
    fn deferred_close_clears_transient_state_once_morph_settles() {
        let mut tg = Telegram::default();
        tg.draft.replace_text("unsent");
        {
            let mut m = tg.model.borrow_mut();
            m.open_chat = Some("1".into());
            m.open_title = "Chat".into();
            m.messages.push(model::Message { id: "5".into(), text: "hi".into(), ..Default::default() });
        }
        tg.panel_rendered.set(true);
        tg.pending_close.set(true);
        assert!(tg.flush_close_if_settled(false, 0.4));
        assert!(tg.model.borrow().open_chat.is_some());
        assert!(!tg.flush_close_if_settled(false, 0.0));
        assert!(tg.model.borrow().open_chat.is_none());
        assert!(tg.model.borrow().messages.is_empty());
    }

    #[test]
    fn click_promotes_background_transfer_without_a_duplicate_request() {
        let mut queue = DownloadQueue::default();
        let mut requested = HashSet::new();
        queue.enqueue(&requested, "thumb", 1, false);
        let (generation, _, fid, _) = queue.pop_ready(&mut requested).unwrap();
        queue.enqueue(&requested, "selected", fid, true);
        assert!(queue.pop_ready(&mut requested).is_none());
        assert_eq!(
            queue.finish(&mut requested, generation, fid, true).as_deref(),
            Some("selected")
        );
    }

    #[test]
    fn only_a_current_explicit_intent_opens_a_completed_file() {
        let mut queue = DownloadQueue::default();
        let mut requested = HashSet::new();
        queue.enqueue(&requested, "old-chat", 1, true);
        let (old, _, _, _) = queue.pop_ready(&mut requested).unwrap();
        queue.clear_for_chat();
        requested.clear();
        queue.enqueue(&requested, "new-chat", 1, true);
        let (current, _, _, _) = queue.pop_ready(&mut requested).unwrap();
        assert_ne!(old, current);
        assert_eq!(queue.finish(&mut requested, old, 1, false), None);
        assert!(requested.contains(&1));
        queue.enqueue(&requested, "latest", 2, true);
        assert_eq!(queue.finish(&mut requested, current, 1, true), None);
        assert_eq!(queue.pop_ready(&mut requested).unwrap().2, 2);
        assert_eq!(queue.finish(&mut requested, current, 2, true).as_deref(), Some("latest"));
    }

    #[test]
    fn download_queue_prioritizes_explicit_open_requests() {
        let mut q = DownloadQueue::default();
        let mut requested = HashSet::new();
        q.enqueue(&requested, "m1", 1, false);
        q.enqueue(&requested, "m2", 2, false);
        q.enqueue(&requested, "m3", 3, true);
        let first = q.pop_ready(&mut requested).unwrap();
        assert_eq!(first.2, 3);
        assert!(first.3);
        let second = q.pop_ready(&mut requested).unwrap();
        assert_eq!(second.2, 1);
        assert!(q.pop_ready(&mut requested).is_none());
        assert_eq!(q.finish(&mut requested, first.0, 3, false).as_deref(), Some("m3"));
        assert!(!requested.contains(&3));
    }
}
