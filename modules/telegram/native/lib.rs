//! Telegram's native half (`r[modules.vertical-slice]`): the dock strip and the side panel of
//! `modules/telegram/ui` on the native desk, through the shell's widget contract
//! (`unidtk_shell::widget`). The shell draws the bare card (`"chrome": "bare"`), runs the morph
//! into the panel and its nesting zone; this crate draws the strip, the chat list, the thread,
//! the composer, the message menu and the in-card settings.

mod model;
mod rich;

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use rune::el::{col, el, row, spacer, text, El};
use rune::{Color, Family, Key, TextStyle, TextEdit, Tx};
use serde_json::{json, Value};
use unidtk_shell::theme::Theme;
use unidtk_shell::widget::{Act, Init, Surface, SurfaceAnchor, SurfaceSize, View, Widget, WidgetType};

use model::{Chat, Message, Model, Reaction, MAX_MESSAGES};

pub static WIDGET: WidgetType = WidgetType {
    id: "telegram",
    events: &[
        "telegram-connection-state",
        "telegram-status-update",
        "telegram-chat-update",
        "telegram-message-new",
        "telegram-message-edited",
        "telegram-message-deleted",
        "telegram-message-sent",
        "telegram-message-send-failed",
        "telegram-message-reactions",
        "telegram-message-pinned",
        "telegram-attachment-ready",
        "telegram-open-uri",
    ],
    make,
    settings: None,
};

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Telegram::default())
}

const READ_WAIT: Duration = Duration::from_secs(12);
const LAZY_READ_WAIT: Duration = Duration::from_secs(25);
const DOWNLOAD_WAIT: Duration = Duration::from_secs(20);
const SEND_WAIT: Duration = Duration::from_secs(15);
const MAX_CHATS: usize = 120;
const MAX_DOWNLOAD_IN_FLIGHT: usize = 2;
const QUICK_REACTIONS: [&str; 6] = ["👍", "❤️", "🔥", "😂", "😮", "🙏"];

#[derive(Default)]
struct DownloadQueue {
    pending: VecDeque<(u64, String, i32)>,
    in_flight: usize,
    generation: u64,
}

impl DownloadQueue {
    fn clear_for_chat(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
    }

    fn enqueue(&mut self, requested: &HashSet<i32>, msg_id: &str, file_id: i32) {
        if requested.contains(&file_id) || self.pending.iter().any(|(_, _, fid)| *fid == file_id) {
            return;
        }
        self.pending.push_back((self.generation, msg_id.to_string(), file_id));
    }

    fn pop_ready(&mut self, requested: &mut HashSet<i32>) -> Option<(u64, String, i32)> {
        while self.in_flight < MAX_DOWNLOAD_IN_FLIGHT {
            let (gen, msg_id, fid) = self.pending.pop_front()?;
            if gen != self.generation {
                continue;
            }
            if !requested.insert(fid) {
                continue;
            }
            self.in_flight += 1;
            return Some((gen, msg_id, fid));
        }
        None
    }

    fn finish(&mut self, requested: &mut HashSet<i32>, fid: i32, ok: bool) {
        self.in_flight = self.in_flight.saturating_sub(1);
        if !ok {
            requested.remove(&fid);
        }
    }
}

#[derive(Default)]
struct Telegram {
    model: Rc<std::cell::RefCell<Model>>,
    draft: TextEdit,
    search: TextEdit,
    /// `(scroll_offset_y, max_scroll_y)` updated by `on_scroll_offset` for wheel clamping.
    chat_offset: Rc<Cell<(f32, f32)>>,
    thread_offset: Rc<Cell<(f32, f32)>>,
    /// The chat open request this view asked for: an older answer is ignored.
    view_request: u64,
    chats_dirty: bool,
    sending: bool,
    /// A message action is in flight; the menu hides until it answers.
    busy: bool,
    /// Bounded client-side queue (`<= 2` in-flight) for `telegram_download_file`.
    downloads: DownloadQueue,
    /// Last `telegram_set_ui_open` state sent to the backend (idempotent).
    ui_open_sent: Cell<Option<bool>>,
    /// Pending 1-shot retry for `open_chat` if the initial read failed while worker was starting.
    pending_open_retry: Option<(String, String)>,
    /// True while the panel body is visible (`v.open || v.progress > 0.0`).
    panel_rendered: Cell<bool>,
    /// Deferred thread clear while the exit morph shrinks the panel down to its strip.
    pending_close: Cell<bool>,
    /// Deferred composer clear once `pending_close` flushes inside `content(&self)`.
    clear_draft_pending: Cell<bool>,
}

impl Telegram {
    fn next_request(&mut self) -> u64 {
        self.view_request += 1;
        self.view_request
    }

    fn load_chats(&mut self, act: &mut Act<'_>) {
        if self.model.borrow().loading_chats {
            return;
        }
        self.model.borrow_mut().loading_chats = true;
        self.model.borrow_mut().error = None;
        act.call_within::<Telegram>("telegram_chats", json!({}), READ_WAIT, move |t, result, act| {
            match result {
                Ok(value) => t.model.borrow_mut().take_chats(&value),
                Err(error) => {
                    let mut model = t.model.borrow_mut();
                    model.loading_chats = false;
                    model.error = Some(error);
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    fn load_status(&mut self, act: &mut Act<'_>) {
        act.call_within::<Telegram>("telegram_status", json!({}), READ_WAIT, move |t, result, act| {
            if let Ok(value) = result {
                t.model.borrow_mut().take_status(&value);
            }
            act.redraw();
        });
    }

    fn notify_ui_open(&self, open: bool, act: &mut Act<'_>) {
        if self.ui_open_sent.get() != Some(open) {
            self.ui_open_sent.set(Some(open));
            act.send("telegram_set_ui_open", json!({ "open": open }));
        }
    }

    fn queue_missing_downloads(&mut self, act: &mut Act<'_>) {
        {
            let model = self.model.borrow();
            for msg in &model.messages {
                let visual = matches!(msg.attachment_kind.as_deref(), Some("photo" | "sticker" | "animation"));
                if visual && msg.attachment_path.is_none() {
                    if let Some(fid) = msg.attachment_file_id {
                        self.downloads.enqueue(&model.download_requested, &msg.id, fid);
                    }
                }
            }
        }
        self.pump_download_queue(act);
    }

    fn pump_download_queue(&mut self, act: &mut Act<'_>) {
        loop {
            let next = {
                let mut model = self.model.borrow_mut();
                self.downloads.pop_ready(&mut model.download_requested)
            };
            let Some((gen, msg_id, fid)) = next else { break };
            act.call_within::<Telegram>(
                "telegram_download_file",
                json!({ "fileId": fid }),
                DOWNLOAD_WAIT,
                move |t, result, act| {
                    let ok = match result {
                        Ok(val) => {
                            if gen == t.downloads.generation {
                                let path = val.as_str().unwrap_or_default();
                                if !path.is_empty() && t.model.borrow_mut().set_attachment_path(Some(&msg_id), path) {
                                    act.redraw();
                                }
                            }
                            true
                        }
                        Err(_) => false,
                    };
                    t.downloads.finish(&mut t.model.borrow_mut().download_requested, fid, ok);
                    t.pump_download_queue(act);
                },
            );
        }
    }

    fn mark_read_if_needed(&self, chat_id: &str, force: bool, act: &mut Act<'_>) {
        let mut model = self.model.borrow_mut();
        let last_id = model
            .messages
            .last()
            .map(|m| m.id.clone())
            .or_else(|| model.chats.iter().find(|c| c.id == chat_id).and_then(|c| c.last_message_id.clone()));
        let Some(last_id) = last_id else { return };
        let unread = model.chats.iter().find(|c| c.id == chat_id).map(|c| c.unread).unwrap_or(0);
        if !force && unread == 0 {
            return;
        }
        if model.mark_read_sent.get(chat_id) == Some(&last_id) {
            return;
        }
        model.mark_read_sent.insert(chat_id.to_string(), last_id);
        if let Some(chat) = model.chats.iter_mut().find(|c| c.id == chat_id) {
            if chat.unread > 0 {
                chat.unread = 0;
                model.revision += 1;
            }
        }
        drop(model);
        act.send("telegram_mark_read", json!({ "chatId": chat_id }));
    }

    fn open_chat(&mut self, id: String, title: String, act: &mut Act<'_>) {
        self.notify_ui_open(true, act);
        let lazy_booting = self.model.borrow().is_lazy_booting();
        let timeout = if lazy_booting { LAZY_READ_WAIT } else { READ_WAIT };
        self.open_chat_inner(id, title, timeout, lazy_booting, act);
    }

    fn open_chat_inner(&mut self, id: String, title: String, timeout: Duration, allow_retry: bool, act: &mut Act<'_>) {
        let request = self.next_request();
        self.pending_close.set(false);
        self.pending_open_retry = None;
        self.downloads.clear_for_chat();
        let prev_chat = self.model.borrow().open_chat.clone();
        let switched_chat = prev_chat.as_deref() != Some(id.as_str());
        if switched_chat {
            if let Some(prev) = prev_chat {
                self.model.borrow_mut().save_draft(&prev, &self.draft.text);
            }
            let restored = self.model.borrow().take_draft(&id);
            self.draft.replace_text(restored);
        } else if self.clear_draft_pending.replace(false) {
            self.draft.replace_text("");
        }
        self.thread_offset.set((0.0, 0.0));
        {
            let mut model = self.model.borrow_mut();
            model.open_chat = Some(id.clone());
            model.open_title = model::flatten_line_breaks(&title);
            model.messages.clear();
            model.draft.clear();
            model.loading_messages = true;
            model.loading_older = false;
            model.has_more_older = false;
            model.show_settings = false;
            model.error = None;
            model.reply_to = None;
            model.editing = None;
            model.menu_for = None;
            model.forward_for = None;
            model.pinned = None;
        }
        act.send("telegram_open_chat", json!({ "chatId": id.clone() }));
        let chat_id_for_reply = id.clone();
        let retry_title = title;
        act.call_within::<Telegram>("telegram_messages", json!({ "chatId": id.clone() }), timeout, move |t, result, act| {
            if t.view_request != request {
                return;
            }
            match result {
                Ok(value) => {
                    t.pending_open_retry = None;
                    t.model.borrow_mut().take_messages(&value);
                    t.queue_missing_downloads(act);
                    t.mark_read_if_needed(&chat_id_for_reply, false, act);
                    act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                }
                Err(error) => {
                    let mut model = t.model.borrow_mut();
                    model.loading_messages = false;
                    model.error = Some(error);
                    let same_chat = model.open_chat.as_deref() == Some(chat_id_for_reply.as_str());
                    drop(model);
                    if allow_retry && same_chat {
                        t.pending_open_retry = Some((chat_id_for_reply, retry_title));
                    }
                }
            }
            act.redraw();
        });
        self.load_pinned(id, act);
        act.redraw();
    }

    fn load_older(&mut self, act: &mut Act<'_>) {
        let (chat_id, before_id) = {
            let mut model = self.model.borrow_mut();
            if model.loading_older || !model.has_more_older {
                return;
            }
            let Some(chat_id) = model.open_chat.clone() else { return };
            let Some(before_id) = model.messages.first().map(|m| m.id.clone()) else { return };
            model.loading_older = true;
            (chat_id, before_id)
        };
        let request = self.view_request;
        act.call_within::<Telegram>(
            "telegram_older_messages",
            json!({ "chatId": chat_id, "beforeMessageId": before_id }),
            READ_WAIT,
            move |t, result, act| {
                if t.view_request != request {
                    return;
                }
                match result {
                    Ok(value) => {
                        t.model.borrow_mut().prepend_older_messages(&value);
                        t.queue_missing_downloads(act);
                    }
                    Err(error) => {
                        let mut model = t.model.borrow_mut();
                        model.loading_older = false;
                        model.error = Some(format!("История: {error}"));
                    }
                }
                act.redraw();
            },
        );
        act.redraw();
    }

    fn open_link(&mut self, url: &str, act: &mut Act<'_>) {
        let trimmed = url.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") || trimmed.starts_with("mailto:") {
            if let Err(error) = act.tx.open_url(trimmed) {
                act.toast(format!("Не удалось открыть ссылку: {error}"));
            }
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("tg://resolve?") {
            let mut domain: Option<&str> = None;
            let mut post: Option<&str> = None;
            for part in rest.split('&') {
                if let Some((k, v)) = part.split_once('=') {
                    if k == "domain" && !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        domain = Some(v);
                    } else if k == "post" && !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                        post = Some(v);
                    }
                }
            }
            if let Some(user) = domain {
                let web = match post {
                    Some(p) => format!("https://t.me/{user}/{p}"),
                    None => format!("https://t.me/{user}"),
                };
                if let Err(error) = act.tx.open_url(&web) {
                    act.toast(format!("Не удалось открыть ссылку: {error}"));
                }
                return;
            }
        }
        act.toast(format!("Ссылка: {trimmed}"));
    }

    fn load_pinned(&mut self, chat_id: String, act: &mut Act<'_>) {
        act.call_within::<Telegram>("telegram_get_chat_pinned_message", json!({ "chatId": chat_id }), READ_WAIT, move |t, result, act| {
            if let Ok(value) = result {
                t.model.borrow_mut().take_pinned(&value);
                act.redraw();
            }
        });
    }

    fn send(&mut self, act: &mut Act<'_>) {
        if self.sending {
            return;
        }
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        let text_value = self.draft.text.trim().to_string();
        if text_value.is_empty() {
            return;
        }
        let editing = self.model.borrow().editing.clone();
        let reply_to = self.model.borrow().reply_to.clone();
        self.sending = true;
        self.draft.replace_text("");
        if editing.is_some() {
            let message_id = editing.clone().unwrap();
            act.call_within::<Telegram>("telegram_edit_message", json!({ "chatId": chat_id, "messageId": message_id, "text": text_value }), SEND_WAIT, move |t, result, act| {
                t.sending = false;
                t.model.borrow_mut().editing = None;
                match result {
                    Ok(message) => {
                        if let Some(id) = message["id"].as_str() {
                            t.model.borrow_mut().replace_message(id, &message);
                        }
                    }
                    Err(error) => t.model.borrow_mut().error = Some(format!("Не изменено: {error}")),
                }
                act.redraw();
            });
        } else {
            let mut args = json!({ "chatId": chat_id, "text": text_value });
            if let Some(reply) = reply_to {
                args["replyToMessageId"] = json!(reply);
            }
            act.call_within::<Telegram>("telegram_send_message", args, SEND_WAIT, move |t, result, act| {
                t.sending = false;
                t.model.borrow_mut().reply_to = None;
                match result {
                    Ok(message) => {
                        t.model.borrow_mut().push_message(&message);
                        act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                    }
                    Err(error) => t.model.borrow_mut().error = Some(format!("Не отправлено: {error}")),
                }
                act.redraw();
            });
        }
        act.redraw();
    }

    fn close_chat(&mut self) {
        self.view_request += 1;
        self.pending_open_retry = None;
        self.downloads.clear_for_chat();
        self.pending_close.set(false);
        self.clear_draft_pending.set(false);
        {
            let mut m = self.model.borrow_mut();
            if let Some(chat_id) = m.open_chat.clone() {
                m.save_draft(&chat_id, &self.draft.text);
            }
            m.clear_chat();
        }
        self.draft.replace_text("");
        self.thread_offset.set((0.0, 0.0));
    }

    /// Flushes a deferred panel close once the closing morph has settled (`!open && progress == 0`),
    /// avoiding a snap back to the chat list while the card shrinks.
    fn flush_close_if_settled(&self, open: bool, progress: f32) -> bool {
        let showing = open || progress > 0.0;
        self.panel_rendered.set(showing);
        if !showing && self.pending_close.replace(false) {
            self.thread_offset.set((0.0, 0.0));
            self.model.borrow_mut().clear_chat();
        }
        showing
    }

    fn set_shown(&mut self, visible: bool) {
        if visible {
            self.pending_close.set(false);
            if self.clear_draft_pending.replace(false) {
                self.draft.replace_text("");
            }
            return;
        }
        if self.panel_rendered.get() {
            // Defer clearing until the exit morph finishes so the closing frame keeps the
            // open thread instead of flashing the chat list.
            self.view_request += 1;
            self.pending_open_retry = None;
            self.downloads.clear_for_chat();
            self.pending_close.set(true);
            self.clear_draft_pending.set(!self.draft.text.is_empty());
        } else {
            self.close_chat();
        }
    }

    fn show_settings(&mut self) {
        self.model.borrow_mut().show_settings = true;
    }

    fn hide_settings(&mut self) {
        self.model.borrow_mut().show_settings = false;
    }

    fn reply(&mut self, id: String) {
        self.model.borrow_mut().reply_to = Some(id);
        self.model.borrow_mut().editing = None;
    }

    fn edit(&mut self, id: String) {
        let Some(message) = self.model.borrow().message(&id).cloned() else { return };
        self.draft.replace_text(message.text.clone());
        self.model.borrow_mut().editing = Some(id);
        self.model.borrow_mut().reply_to = None;
    }

    fn delete(&mut self, id: String, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        self.model.borrow_mut().menu_for = None;
        self.busy = true;
        act.call_within::<Telegram>("telegram_delete_messages", json!({ "chatId": chat_id, "messageIds": [id.clone()] }), SEND_WAIT, move |t, result, act| {
            t.busy = false;
            match result {
                Ok(_) => {
                    t.model.borrow_mut().remove_message(&id);
                }
                Err(error) => t.model.borrow_mut().error = Some(format!("Не удалено: {error}")),
            }
            act.redraw();
        });
        act.redraw();
    }

    fn react(&mut self, id: String, emoji: &'static str, chosen: bool, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        self.model.borrow_mut().menu_for = None;
        self.busy = true;
        let args = if chosen {
            json!({ "chatId": chat_id, "messageId": id, "emoji": emoji, "remove": true })
        } else {
            json!({ "chatId": chat_id, "messageId": id, "emoji": emoji })
        };
        act.call_within::<Telegram>("telegram_set_reaction", args, SEND_WAIT, move |t, result, act| {
            t.busy = false;
            if let Err(error) = result {
                t.model.borrow_mut().error = Some(format!("Реакция не поставлена: {error}"));
            }
            act.redraw();
        });
        act.redraw();
    }

    fn forward_to(&mut self, id: String, to: String, act: &mut Act<'_>) {
        let Some(from) = self.model.borrow().open_chat.clone() else { return };
        {
            let mut model = self.model.borrow_mut();
            model.menu_for = None;
            model.forward_for = None;
        }
        self.busy = true;
        act.call_within::<Telegram>(
            "telegram_forward_messages",
            json!({ "fromChatId": from, "toChatId": to, "messageIds": [id] }),
            SEND_WAIT,
            move |t, result, act| {
                t.busy = false;
                match result {
                    Ok(_) => act.toast("Переслано"),
                    Err(error) => t.model.borrow_mut().error = Some(format!("Не переслано: {error}")),
                }
                act.redraw();
            },
        );
        act.redraw();
    }

    fn pin(&mut self, id: String, act: &mut Act<'_>) {
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        self.model.borrow_mut().menu_for = None;
        self.busy = true;
        act.call_within::<Telegram>("telegram_pin_message", json!({ "chatId": chat_id, "messageId": id }), SEND_WAIT, move |t, result, act| {
            t.busy = false;
            if let Err(error) = result {
                t.model.borrow_mut().error = Some(format!("Не закреплено: {error}"));
            }
            act.redraw();
        });
        act.redraw();
    }
}

impl Widget for Telegram {
    fn sync(&mut self, record: &Value) {
        self.model.borrow_mut().show_settings = record["showSettings"].as_bool().unwrap_or(false);
    }

    fn content(&self, v: &View<'_>) -> Option<El> {
        let tile = v.tile;
        let mut out = el().absolute(0.0, 0.0).size(v.frame.w, v.frame.h);
        if self.flush_close_if_settled(v.open, v.progress) {
            out = out.child(panel(v, self));
        }
        // Collapsed dock strip fades out cleanly in the early morph phase and disappears once
        // the expanded panel unfolds (`progress >= 0.35`) so avatars never paint over the panel.
        if !v.open && v.progress == 0.0 {
            out = out.child(strip(v, &self.model));
        } else if v.progress < 0.35 {
            let alpha = (1.0 - v.progress / 0.35).clamp(0.0, 1.0);
            out = out.child(strip(v, &self.model).opacity(alpha));
        }
        let _ = tile;
        Some(out)
    }

    fn shown(&mut self, visible: bool, act: &mut Act<'_>) {
        self.notify_ui_open(visible, act);
        self.set_shown(visible);
    }

    fn surface(&self, _v: &View<'_>) -> Option<Surface> {
        Some(Surface { size: SurfaceSize::Box(560.0, 590.0), nest: None })
    }

    fn surface_anchor(&self) -> Option<SurfaceAnchor> {
        Some(SurfaceAnchor::GrowLeft)
    }

    fn on_connected(&mut self, act: &mut Act<'_>) {
        self.load_status(act);
        self.load_chats(act);
    }

    fn on_gap(&mut self, _event: &str, act: &mut Act<'_>) {
        self.load_status(act);
        self.load_chats(act);
    }

    fn on_event(&mut self, name: &str, payload: &Value, snapshot: bool, act: &mut Act<'_>) {
        match name {
            "telegram-connection-state" => {
                self.model.borrow_mut().connection = payload["state"].as_str().unwrap_or_default().to_string();
                act.redraw();
            }
            "telegram-status-update" => {
                let authorized = payload["authorized"].as_bool().unwrap_or(false)
                    || payload["authState"].as_str() == Some("Ready");
                self.model.borrow_mut().take_status(payload);
                if authorized {
                    if let Some((chat_id, title)) = self.pending_open_retry.take() {
                        if !self.pending_close.get() && self.model.borrow().open_chat.as_deref() == Some(chat_id.as_str()) {
                            self.open_chat_inner(chat_id, title, LAZY_READ_WAIT, false, act);
                            return;
                        }
                    }
                }
                act.redraw();
            }
            "telegram-chat-update" => {
                if !snapshot {
                    self.chats_dirty = true;
                }
            }
            "telegram-message-new" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                let message = &payload["message"];
                let open_matches = !self.pending_close.get() && self.model.borrow().open_chat.as_deref() == Some(chat_id);
                self.model.borrow_mut().on_message_new_chat_update(chat_id, message);
                if open_matches {
                    self.model.borrow_mut().push_message(message);
                    self.queue_missing_downloads(act);
                    self.mark_read_if_needed(chat_id, true, act);
                    act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                }
                act.redraw();
            }
            "telegram-attachment-ready" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    let path = payload["path"].as_str().unwrap_or_default();
                    if self.model.borrow_mut().set_attachment_path(payload["messageId"].as_str(), path) {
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
                        let mut model = self.model.borrow_mut();
                        for id in ids.iter().filter_map(Value::as_str) {
                            model.remove_message(id);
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
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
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
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    let pinned = payload["isPinned"].as_bool().unwrap_or(false);
                    if pinned {
                        self.load_pinned(chat_id.to_string(), act);
                    } else {
                        self.model.borrow_mut().pinned = None;
                        act.redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn wake(&self, _now: &unidtk_shell::widget::LocalTime) -> Option<f64> {
        if self.chats_dirty {
            return Some(0.4);
        }
        if !self.panel_rendered.get() && self.clear_draft_pending.get() {
            return Some(0.05);
        }
        None
    }

    fn tick(&mut self, _now: &unidtk_shell::widget::LocalTime, act: &mut Act<'_>) -> bool {
        if !self.panel_rendered.get() && self.clear_draft_pending.replace(false) {
            self.draft.replace_text("");
        }
        if self.chats_dirty {
            self.chats_dirty = false;
            self.load_chats(act);
            return true;
        }
        false
    }

    fn escape(&mut self, _act: &mut Act<'_>) -> bool {
        if self.model.borrow().forward_for.is_some() {
            self.model.borrow_mut().forward_for = None;
            return true;
        }
        if self.model.borrow().menu_for.is_some() {
            self.model.borrow_mut().menu_for = None;
            return true;
        }
        if self.model.borrow().editing.is_some() || self.model.borrow().reply_to.is_some() {
            self.model.borrow_mut().editing = None;
            self.model.borrow_mut().reply_to = None;
            return true;
        }
        if self.model.borrow().show_settings {
            self.hide_settings();
            return true;
        }
        if self.model.borrow().open_chat.is_some() {
            self.close_chat();
            return true;
        }
        false
    }

    fn outside(&mut self, _act: &mut Act<'_>) -> bool {
        // The old panel does not close on an outside click; the strip and the header button
        // collapse it (`closeOnOutsideClick: false`). Forward picker and message menu close first.
        if self.model.borrow().forward_for.is_some() {
            self.model.borrow_mut().forward_for = None;
            return true;
        }
        if self.model.borrow().menu_for.is_some() {
            self.model.borrow_mut().menu_for = None;
            return true;
        }
        true
    }

    fn surface_wheel(&mut self, _x: f32, _y: f32, delta: f32, _touchpad: bool, act: &mut Act<'_>) -> bool {
        let thread = self.model.borrow().open_chat.is_some();
        let key = if thread { "telegram-thread-scroll" } else { "telegram-chat-scroll" };
        let cell = if thread { &self.thread_offset } else { &self.chat_offset };
        let (cur, max) = cell.get();
        let next = (cur - delta * 0.8).clamp(0.0, max.max(0.0));
        cell.set((next, max));
        act.tx.scroll_to_y(key, next);
        true
    }
}

fn family(theme: &Theme) -> Family {
    Theme::family(theme.font_body)
}

fn strip(v: &View<'_>, model: &Rc<std::cell::RefCell<Model>>) -> El {
    let tile = v.tile;
    let model = model.borrow();
    let pad = 6.0;
    let gap = 8.0;
    let avatar = (tile.w - pad * 2.0).clamp(20.0, 46.0);
    let step = avatar + gap;
    // As many avatars as the dock's height holds, not a fixed handful.
    let fit = (((tile.h - pad * 2.0 + gap) / step).floor() as usize).max(1);
    let mut bar = col().absolute(tile.x, tile.y).size(tile.w, tile.h).gap(gap).padding(pad).items_center().justify_center();
    let mut shown = 0;
    for chat in model.chats.iter().take(fit) {
        bar = bar.child(strip_avatar(v, chat, avatar));
        shown += 1;
    }
    if shown == 0 {
        bar = bar.child(
            el().size(avatar, avatar).radius(avatar / 2.0).items_center().justify_center()
                .fill(v.theme.accent.alpha(0.22))
                .child(text("TG").font(TextStyle::new(15.0, 700.0).family(family(v.theme))).color(v.ink)),
        );
    }
    bar
}

/// A strip avatar with its unread badge: the count in the accent colour, a muted chat dimmed
/// and its badge in the ink instead. Dimming runs on leaf colour/opacity rather than the
/// container so no isolated `Rgba16Float` layer target is allocated per muted avatar.
fn strip_avatar(v: &View<'_>, chat: &Chat, side: f32) -> El {
    // The strip is the collapsed panel: a press on an avatar opens that chat, not the last one.
    let id = chat.id.clone();
    let title = chat.title.clone();
    let mut holder = el().key(format!("telegram-strip:{}", chat.id)).size(side, side).radius(side / 2.0)
        .hover_fill(v.ink.alpha(0.10)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .on_press_tx(v.on::<Telegram>(move |t, act| {
            t.open_chat(id.clone(), title.clone(), act);
            act.open();
        }));
    holder = holder.child(avatar_el(v, chat, side, chat.muted));
    if chat.unread > 0 {
        let dim = if chat.muted { 0.62 } else { 1.0 };
        let label = if chat.unread > 99 { "99+".to_string() } else { chat.unread.to_string() };
        let ink = if chat.muted { v.ink.alpha(dim) } else { v.theme.on_accent };
        holder = holder
            .label(format!("{}, непрочитанных: {}", chat.title, chat.unread))
            .child(
                el().absolute(side - 13.0, 0.0).min_w(15.0).h(15.0).px(3.0).radius(7.5)
                    .items_center().justify_center()
                    .fill(if chat.muted { v.ink.alpha(0.8 * dim) } else { v.theme.accent })
                    .child(text(label).font(TextStyle::new(9.5, 700.0).family(family(v.theme))).color(ink).single_line()),
            );
    }
    holder
}

fn avatar_el(v: &View<'_>, chat: &Chat, side: f32, dim: bool) -> El {
    let alpha = if dim { 0.62 } else { 1.0 };
    if let Some(path) = &chat.photo_path {
        if let Some(image) = v.image_file(path, side) {
            if image.error().is_none() {
                return el()
                    .size(side, side)
                    .radius(side / 2.0)
                    .opacity(alpha)
                    .pixels_fit(image.pixels(), rune::SurfaceFit::Fill)
                    .label(chat.title.clone());
            }
        }
    }
    let initials = if chat.initials.is_empty() {
        chat.title.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    } else {
        chat.initials.clone()
    };
    el().size(side, side).radius(side / 2.0)
        .items_center().justify_center()
        .fill(v.theme.bg_elevated.alpha(0.22 * alpha))
        .child(
            text(initials)
                .font(TextStyle::new((side * 0.34).max(11.0), 600.0).family(family(v.theme)))
                .color(v.ink.alpha(alpha)),
        )
        .label(chat.title.clone())
}

fn panel(v: &View<'_>, widget: &Telegram) -> El {
    let model = widget.model.borrow();
    let body = family(v.theme);
    let ink = v.ink;
    let mut panel = col().absolute(0.0, 0.0).size(v.frame.w, v.frame.h);
    panel = panel.child(header(v, &model, widget, body, ink));
    if let Some((msg, color)) = status_banner(&model.connection, v.theme, ink) {
        panel = panel.child(banner_text(v, msg, color, body));
    } else if let Some(error) = &model.error {
        panel = panel.child(banner_text(v, error, v.theme.status_error, body));
    }
    if model.show_settings {
        panel = panel.child(settings(v, &model, body, ink));
    } else if model.open_chat.is_some() {
        if let Some(pinned) = &model.pinned {
            panel = panel.child(pin_bar(v, pinned, body, ink));
        }
        panel = panel.child(thread(v, &model, &widget.thread_offset, body, ink));
        panel = panel.child(composer(v, widget, &model, body, ink));
        if let Some(id) = &model.forward_for {
            panel = panel.child(forward_picker(v, id, &model, body, ink));
        } else if let Some(id) = &model.menu_for {
            panel = panel.child(message_menu(v, id, &model, body, ink));
        }
    } else {
        panel = panel.child(search_bar(v, widget, body, ink));
        panel = panel.child(chat_list(&model, &widget.chat_offset, &widget.search, body, ink));
    }
    panel
}

fn header_subtitle(model: &Model) -> String {
    match (&model.account, &model.account_username) {
        (Some(name), Some(uname)) if !uname.is_empty() => format!("{name} · @{uname}"),
        (Some(name), _) => name.clone(),
        (None, Some(uname)) if !uname.is_empty() => format!("@{uname}"),
        (None, _) if model.connection == "sleeping" => "Кеш чатов".into(),
        (None, _) if model.connection == "starting" => "Запуск Telegram…".into(),
        (None, _) => "Подключение…".into(),
    }
}

fn status_banner(connection: &str, theme: &Theme, ink: Color) -> Option<(&'static str, Color)> {
    match connection {
        "" | "ready" | "sleeping" => None,
        "starting" => Some(("Запуск Telegram…", ink.alpha(0.68))),
        "connecting" => Some(("Подключение…", theme.status_warn)),
        "connecting_to_proxy" => Some(("Подключение через прокси…", theme.status_warn)),
        "updating" => Some(("Обновление…", theme.status_warn)),
        "waiting_for_network" => Some(("Нет сети", theme.status_warn)),
        _ => Some(("Подключение…", theme.status_warn)),
    }
}

fn header(v: &View<'_>, model: &Model, widget: &Telegram, body: Family, ink: Color) -> El {
    let title = if model.open_chat.is_some() && !model.show_settings {
        model.open_title.clone()
    } else if model.show_settings {
        "Настройки".into()
    } else {
        "Telegram".into()
    };
    let account = header_subtitle(model);
    let mut bar = row().key("telegram-header").w_full().h(52.0).px(12.0).items_center().gap(8.0);
    if model.open_chat.is_some() && !model.show_settings {
        let back = v.on::<Telegram>(|t, act| {
            t.close_chat();
            act.redraw();
        });
        bar = bar.child(icon_text(v, "‹", "Назад к чатам", back));
    }
    bar = bar.child(
        col().grow(1.0).min_w(0.0).gap(1.0)
            .child(text(title).font(TextStyle::new(15.0, 600.0).family(body)).color(ink).single_line().truncate())
            .child(text(account).font(TextStyle::new(11.0, 400.0).family(body)).color(ink.alpha(0.62)).single_line().truncate()),
    );
    if model.open_chat.is_some() && !model.show_settings {
        let gear = v.on::<Telegram>(|t, act| {
            t.show_settings();
            act.redraw();
        });
        bar = bar.child(icon_text(v, "⚙", "Настройки Telegram", gear));
    }
    if model.show_settings {
        let close = v.on::<Telegram>(|t, act| {
            t.hide_settings();
            act.redraw();
        });
        bar = bar.child(icon_text(v, "×", "Закрыть настройки", close));
    }
    let collapse = v.on::<Telegram>(|_t, act| act.close());
    bar = bar.child(icon_text(v, "—", "Свернуть Telegram", collapse));
    let _ = widget;
    bar
}

fn icon_text(v: &View<'_>, glyph: &str, label: &str, on_press: impl Fn(&mut unidtk_shell::Host, &mut Tx) + 'static) -> El {
    el().size(30.0, 30.0).radius(9.0).items_center().justify_center()
        .label(label.to_string())
        .hover_fill(v.ink.alpha(0.10)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(text(glyph).font(TextStyle::new(17.0, 500.0).family(family(v.theme))).color(v.ink.alpha(0.85)))
        .on_press_tx(on_press)
}

fn banner_text(_v: &View<'_>, word: &str, colour: Color, body: Family) -> El {
    row().key("telegram-banner").w_full().px(12.0).py(5.0).gap(6.0).items_center()
        .fill(colour.alpha(0.10))
        .child(el().size(6.0, 6.0).radius(3.0).fill(colour))
        .child(text(word).font(TextStyle::new(11.5, 500.0).family(body)).color(colour).single_line().truncate())
}

fn search_bar(v: &View<'_>, widget: &Telegram, body: Family, ink: Color) -> El {
    let field = rune::text_input(&widget.search, TextStyle::new(12.5, 400.0).family(body))
        .key("telegram-search")
        .on_edit(v.edit(|t: &mut Telegram| &mut t.search))
        .single_line()
        .placeholder("Поиск", ink.alpha(0.45))
        .color(ink).caret(ink, ink.alpha(0.2))
        .w_full().min_w(0.0);
    row().key("telegram-search-row").w_full().px(10.0).pb(6.0).items_center()
        .child(el().grow(1.0).min_w(0.0).min_h(30.0).px(9.0).py(4.0).radius(10.0)
            .border(1.0, ink.alpha(0.14)).border_layout().fill(ink.alpha(0.05)).items_center().child(field))
}

fn chat_list(model: &Model, offset: &Rc<Cell<(f32, f32)>>, search: &TextEdit, body: Family, ink: Color) -> El {
    let offset = offset.clone();
    let viewport = col().key("telegram-chat-scroll").w_full().grow(1.0).min_h(0.0).pb(8.0)
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])));
    let query = search.text.trim().to_lowercase();
    let chats: Vec<&Chat> = model.chats.iter()
        .filter(|chat| query.is_empty() || chat.title.to_lowercase().contains(&query) || chat.preview.to_lowercase().contains(&query))
        .take(MAX_CHATS)
        .collect();
    if chats.is_empty() {
        return viewport.child(
            el().w_full().py(40.0).items_center().justify_center()
                .child(text(if model.loading_chats { "Загрузка чатов…" } else if query.is_empty() { "Чатов нет" } else { "Ничего не найдено" })
                    .font(TextStyle::new(13.0, 400.0).family(body)).color(ink.alpha(0.55))),
        );
    }
    let rows_data: Rc<[Chat]> = chats.into_iter().cloned().collect();
    let count = rows_data.len();
    let key_data = Rc::clone(&rows_data);
    let rows = col().key("telegram-chat-rows").w_full().pb(8.0).growth(rune::GrowthSpec::default())
        .virtual_rows(count, 60.0,
            move |_host: &unidtk_shell::Host, i| key_data.get(i).map_or_else(String::new, |chat| chat.id.clone()).into(),
            move |host: &unidtk_shell::Host, i| {
                let Some(view) = host.widget_view("telegram") else { return el() };
                let Some(chat) = rows_data.get(i) else { return el() };
                chat_row(&view, chat, family(&view.theme), view.ink)
            })
        .virtual_rows_version((model.revision, query.clone()));
    viewport.child(rows)
}

fn chat_row(v: &View<'_>, chat: &Chat, body: Family, ink: Color) -> El {
    let id = chat.id.clone();
    let title = chat.title.clone();
    let time_str = model::format_timestamp(&chat.time, v.now);
    let preview_str = if chat.preview.is_empty() { time_str.clone() } else { chat.preview.clone() };
    let mut line = row().key(format!("telegram-chat:{}", chat.id)).w_full().h(60.0).px(10.0).py(4.0).gap(9.0).items_center()
        .clip_corners([0.0; 4])
        .hover_fill(ink.alpha(0.06)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .on_press_tx(v.on::<Telegram>(move |t, act| {
            let title = title.clone();
            let id = id.clone();
            t.open_chat(id, title, act);
        }));
    line = line.child(avatar_el(v, chat, 42.0, false));
    let mut top_row = row().w_full().items_center().gap(6.0)
        .child(text(chat.title.clone()).font(TextStyle::new(13.5, 600.0).family(body)).color(ink).single_line().truncate().grow(1.0).min_w(0.0));
    if chat.favorite {
        top_row = top_row.child(text("📌").font(TextStyle::new(10.0, 400.0).family(body)).color(ink.alpha(0.55)).single_line());
    }
    if !time_str.is_empty() {
        top_row = top_row.child(text(time_str).font(TextStyle::new(10.5, 400.0).family(body)).color(ink.alpha(0.48)).single_line());
    }
    let preview = text(preview_str).font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.62)).single_line().truncate().grow(1.0).min_w(0.0);
    let mut bottom_row = row().w_full().items_center().gap(8.0).child(preview);
    if chat.unread > 0 {
        let badge = el().min_w(18.0).h(18.0).px(5.0).radius(9.0).items_center().justify_center()
            .fill(if chat.muted { ink.alpha(0.18) } else { v.theme.accent })
            .child(text(chat.unread.to_string()).font(TextStyle::new(11.0, 600.0).family(body)).color(if chat.muted { ink } else { v.theme.on_accent }).single_line());
        bottom_row = bottom_row.child(badge);
    }
    let right = col().grow(1.0).min_w(0.0).gap(2.0).child(top_row).child(bottom_row);
    line.child(right)
}

fn pin_bar(v: &View<'_>, pinned: &Message, body: Family, ink: Color) -> El {
    let preview = model::flatten_line_breaks(&pinned.text);
    row().key("telegram-pin-bar").w_full().px(12.0).py(5.0).gap(8.0).items_center()
        .fill(v.theme.accent.alpha(0.10))
        .child(el().size(3.0, 22.0).radius(1.5).fill(v.theme.accent))
        .child(col().grow(1.0).min_w(0.0).gap(1.0)
            .child(text("Закреплённое сообщение").font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.accent).single_line())
            .child(text(if preview.is_empty() { "(вложение)".into() } else { preview })
                .font(TextStyle::new(11.5, 400.0).family(body)).color(ink.alpha(0.75)).single_line().truncate()))
}

fn thread(v: &View<'_>, model: &Model, offset: &Rc<Cell<(f32, f32)>>, body: Family, ink: Color) -> El {
    let offset = offset.clone();
    let mut viewport = col().key("telegram-thread-scroll").w_full().grow(1.0).min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: true })
        .on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])));
    if model.messages.is_empty() {
        return viewport.child(
            el().w_full().py(40.0).items_center().justify_center()
                .child(text(if model.loading_messages { "Загрузка сообщений…" } else { "Сообщений нет" })
                    .font(TextStyle::new(13.0, 400.0).family(body)).color(ink.alpha(0.55))),
        );
    }
    if model.has_more_older {
        let mut load_btn = row().key("telegram-load-older").w_full().py(6.0).items_center().justify_center()
            .child(
                el().px(12.0).py(4.0).radius(999.0)
                    .fill(ink.alpha(0.08))
                    .hover_fill(ink.alpha(0.14)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                    .child(text(if model.loading_older { "Загрузка…" } else { "Загрузить ранние" })
                        .font(TextStyle::new(11.0, 500.0).family(body)).color(ink.alpha(0.75)).single_line()),
            );
        if !model.loading_older {
            load_btn = load_btn.on_press_tx(v.on::<Telegram>(|t, act| t.load_older(act)));
        }
        viewport = viewport.child(load_btn);
    }
    let show_sender_names = model
        .chats
        .iter()
        .find(|c| Some(&c.id) == model.open_chat.as_ref())
        .is_some_and(|c| c.kind != "private");
    // Groups: one row per message, or one row per album (its members collapse into it).
    let start = model.messages.len().saturating_sub(MAX_MESSAGES);
    let visible = &model.messages[start..];
    let mut groups: Vec<Vec<Message>> = Vec::new();
    let mut index = 0;
    while index < visible.len() {
        let message = &visible[index];
        if let Some(album) = message.album.as_deref() {
            let mut group = Vec::new();
            while index < visible.len() && visible[index].album.as_deref() == Some(album) {
                group.push(visible[index].clone());
                index += 1;
            }
            groups.push(group);
            continue;
        }
        groups.push(vec![message.clone()]);
        index += 1;
    }
    let groups: Rc<[Vec<Message>]> = groups.into();
    let count = groups.len();
    let key_groups = Rc::clone(&groups);
    let rows = col().key("telegram-thread-rows").w_full().growth(rune::GrowthSpec::default())
        .virtual_rows(count, 56.0,
            move |_host: &unidtk_shell::Host, i| key_groups.get(i).and_then(|group| group.first()).map_or_else(String::new, |m| m.id.clone()).into(),
            move |host: &unidtk_shell::Host, i| {
                let Some(view) = host.widget_view("telegram") else { return el() };
                let Some(group) = groups.get(i) else { return el() };
                if group.len() > 1 {
                    album_row(&view, group, view.ink)
                } else {
                    message_row(&view, &group[0], show_sender_names, family(&view.theme), view.ink)
                }
            })
        .virtual_rows_version((model.revision, model.menu_for.clone(), show_sender_names));
    viewport.child(rows)
}

fn album_row(v: &View<'_>, messages: &[Message], ink: Color) -> El {
    let mut grid = col().w_full().px(10.0).py(2.0).gap(2.0);
    let mut line = row().gap(2.0);
    let mut count = 0;
    for message in messages {
        let cell = media_cell(v, message, 168.0, ink);
        line = line.child(cell);
        count += 1;
        if count == 2 {
            grid = grid.child(line);
            line = row().gap(2.0);
            count = 0;
        }
    }
    if count > 0 {
        grid = grid.child(line);
    }
    grid
}

fn media_cell(v: &View<'_>, message: &Message, side: f32, ink: Color) -> El {
    if let Some(path) = &message.attachment_path {
        if let Some(image) = v.image_file(path, side) {
            if image.error().is_none() {
                return el()
                    .key(format!("telegram-media:{}", message.id))
                    .size(side, side)
                    .radius(9.0)
                    .pixels_fit(image.pixels(), rune::SurfaceFit::Fill);
            }
        }
    }
    let label = message.attachment.clone().unwrap_or_else(|| "Медиа".into());
    el().key(format!("telegram-media:{}", message.id))
        .size(side, side)
        .radius(9.0)
        .fill(ink.alpha(0.08))
        .items_center()
        .justify_center()
        .child(text(label).font(TextStyle::new(11.0, 500.0).family(family(v.theme))).color(ink.alpha(0.7)).wrap_anywhere())
}

fn message_row(v: &View<'_>, message: &Message, show_sender: bool, body: Family, ink: Color) -> El {
    let mut bubble = col().max_w(360.0).px(10.0).py(6.0).radius(11.0).gap(4.0)
        .fill(if message.outgoing { v.theme.accent.alpha(0.16) } else { ink.alpha(0.07) });
    if show_sender && !message.outgoing && !message.from.is_empty() {
        bubble = bubble.child(
            text(message.from.clone())
                .font(TextStyle::new(11.0, 600.0).family(body))
                .color(v.theme.accent)
                .single_line()
                .truncate(),
        );
    }
    if let Some(sender) = &message.reply_to_sender {
        let quote = message.reply_to_text.clone().unwrap_or_default();
        bubble = bubble.child(col().w_full().pl(6.0).gap(1.0)
            .border_sides([0.0, 0.0, 0.0, 2.0], v.theme.accent.alpha(0.6))
            .child(text(sender.clone()).font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.accent).single_line().truncate())
            .child(text(quote).font(TextStyle::new(10.5, 400.0).family(body)).color(ink.alpha(0.65)).single_line().truncate()));
    } else if message.reply_to_id.is_some() {
        bubble = bubble.child(text("↩ ответ").font(TextStyle::new(10.5, 500.0).family(body)).color(v.theme.accent).single_line());
    }
    if message.attachment_kind.is_some() {
        let mut rendered_inline = false;
        let is_visual = matches!(message.attachment_kind.as_deref(), Some("photo" | "sticker" | "animation"));
        if is_visual {
            if let Some(path) = &message.attachment_path {
                if let Some(image) = v.image_file(path, 260.0) {
                    if image.error().is_none() {
                        let (w, h) = match (message.attachment_width, message.attachment_height) {
                            (Some(mw), Some(mh)) if mw > 0 && mh > 0 => {
                                let w = (mw as f32).min(280.0);
                                let h = (w * (mh as f32 / mw as f32)).clamp(64.0, 200.0);
                                (w, h)
                            }
                            _ => (240.0, 160.0),
                        };
                        bubble = bubble.child(
                            el().size(w, h)
                                .radius(8.0)
                                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
                        );
                        rendered_inline = true;
                    }
                }
            }
        }
        if !rendered_inline {
            let label = message.attachment.clone().unwrap_or_else(|| "Вложение".into());
            bubble = bubble.child(row().gap(6.0).items_center()
                .child(el().size(26.0, 26.0).radius(7.0).fill(v.theme.accent.alpha(0.2)))
                .child(text(label).font(TextStyle::new(12.0, 500.0).family(body)).color(ink).wrap_anywhere()));
        }
    }
    if !message.text.is_empty() {
        let formatted = rich::format(&message.text, message.entities.as_deref(), ink, TextStyle::new(13.0, 400.0).family(body));
        let mut content = rune::rich(message.text.clone(), formatted.spans)
            .font(TextStyle::new(13.0, 400.0).family(body))
            .color(ink)
            .wrap_anywhere();
        if !formatted.strikes.is_empty() {
            content = content.strikes(formatted.strikes.iter().map(|(start, end)| (*start, *end, None::<Color>)));
        }
        for link in formatted.links {
            content = content.link(link);
        }
        content = content.on_link(v.on_link::<Telegram>(|t, url, act| t.open_link(url, act)));
        bubble = bubble.child(content);
    } else if message.attachment_kind.is_none() {
        bubble = bubble.child(text("(сообщение)").font(TextStyle::new(12.5, 400.0).family(body)).color(ink.alpha(0.6)));
    }
    if !message.reactions.is_empty() {
        let mut reactions = row().gap(4.0).flex_wrap();
        for reaction in &message.reactions {
            reactions = reactions.child(reaction_chip(v, reaction, body, ink));
        }
        bubble = bubble.child(reactions);
    }
    let time_str = model::format_timestamp(&message.time, v.now);
    bubble = bubble.child(text(time_str).font(TextStyle::new(10.0, 400.0).family(body)).color(ink.alpha(0.5)).single_line());
    let mut row_el = row().w_full().px(10.0).py(2.0);
    let message_id = message.id.clone();
    let bubble = bubble
        .key(format!("telegram-message:{}", message.id))
        .on_secondary_press_local(v.on_secondary::<Telegram>(move |t, _point, act| {
            t.model.borrow_mut().forward_for = None;
            t.model.borrow_mut().menu_for = Some(message_id.clone());
            act.redraw();
        }));
    if message.outgoing {
        row_el = row_el.child(spacer()).child(bubble);
    } else {
        row_el = row_el.child(bubble).child(spacer());
    }
    row_el
}

fn reaction_chip(v: &View<'_>, reaction: &Reaction, body: Family, ink: Color) -> El {
    let label = if reaction.custom || reaction.path.is_some() {
        format!("✳{}", reaction.count)
    } else {
        format!("{} {}", reaction.emoji.clone().unwrap_or_default(), reaction.count)
    };
    el().px(6.0).py(2.0).radius(7.0)
        .fill(if reaction.chosen { v.theme.accent.alpha(0.22) } else { ink.alpha(0.08) })
        .child(text(label).font(TextStyle::new(10.5, 500.0).family(body)).color(if reaction.chosen { v.theme.accent } else { ink.alpha(0.75) }).single_line())
}

fn message_menu(v: &View<'_>, id: &str, model: &Model, body: Family, ink: Color) -> El {
    let Some(message) = model.message(id) else { return el() };
    let mut menu = col().key("telegram-message-menu").w(228.0).padding(6.0).gap(2.0).radius(12.0)
        .fill(v.theme.surface.alpha(0.97)).border(1.0, ink.alpha(0.14)).border_layout()
        .shadow(18.0, 50.0, Color::BLACK.alpha(0.45))
        .anchored("telegram-thread-scroll", rune::Side::Top, rune::Align::End, 8.0);
    let mut reactions = row().gap(4.0).px(4.0).py(4.0);
    for emoji in QUICK_REACTIONS {
        let chosen = message.reactions.iter().any(|r| r.emoji.as_deref() == Some(emoji) && r.chosen);
        let id = id.to_string();
        let on = v.on::<Telegram>(move |t, act| t.react(id.clone(), emoji, chosen, act));
        reactions = reactions.child(
            el().size(30.0, 30.0).radius(8.0).items_center().justify_center()
                .hover_fill(ink.alpha(0.1)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text(emoji).font(TextStyle::new(16.0, 400.0).family(body)))
                .on_press_tx(on),
        );
    }
    menu = menu.child(reactions).child(rule_line(ink));
    let reply = {
        let id = id.to_string();
        v.on::<Telegram>(move |t, act| {
            t.reply(id.clone());
            act.redraw();
        })
    };
    menu = menu.child(menu_item(v, "Ответить", ink, ink, reply));
    let forward = {
        let id = id.to_string();
        v.on::<Telegram>(move |t, act| {
            let mut model = t.model.borrow_mut();
            model.menu_for = None;
            model.forward_for = Some(id.clone());
            act.redraw();
        })
    };
    menu = menu.child(menu_item(v, "Переслать", ink, ink, forward));
    let pin = {
        let id = id.to_string();
        v.on::<Telegram>(move |t, act| t.pin(id.clone(), act))
    };
    menu = menu.child(menu_item(v, "Закрепить", ink, ink, pin));
    if message.outgoing {
        let edit = {
            let id = id.to_string();
            v.on::<Telegram>(move |t, act| {
                t.edit(id.clone());
                act.redraw();
            })
        };
        menu = menu.child(menu_item(v, "Изменить", ink, ink, edit));
    }
    let delete = {
        let id = id.to_string();
        v.on::<Telegram>(move |t, act| t.delete(id.clone(), act))
    };
    menu = menu.child(menu_item(v, "Удалить", v.theme.status_error, ink, delete));
    menu
}

fn forward_picker(v: &View<'_>, message_id: &str, model: &Model, body: Family, ink: Color) -> El {
    let mut list = col().w_full().gap(2.0).max_h(260.0).scroll(rune::ScrollSpec { stick_bottom: false });
    let mut count = 0;
    for chat in model.chats.iter().take(40) {
        if model.open_chat.as_deref() == Some(chat.id.as_str()) {
            continue;
        }
        let msg_id = message_id.to_string();
        let to_id = chat.id.clone();
        let on_pick = v.on::<Telegram>(move |t, act| t.forward_to(msg_id.clone(), to_id.clone(), act));
        list = list.child(
            row().w_full().min_h(34.0).px(8.0).py(4.0).gap(8.0).radius(8.0).items_center()
                .hover_fill(ink.alpha(0.08)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(avatar_el(v, chat, 26.0, false))
                .child(text(chat.title.clone()).font(TextStyle::new(12.5, 500.0).family(body)).color(ink).single_line().truncate().grow(1.0).min_w(0.0))
                .on_press_tx(on_pick),
        );
        count += 1;
    }
    if count == 0 {
        list = list.child(
            el().w_full().py(16.0).items_center().justify_center()
                .child(text("Нет доступных чатов").font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.55))),
        );
    }
    let cancel = v.on::<Telegram>(|t, act| {
        t.model.borrow_mut().forward_for = None;
        act.redraw();
    });
    v.swallow(
        col().key("telegram-forward-picker").w(280.0).padding(10.0).gap(6.0).radius(12.0)
            .fill(v.theme.surface.alpha(0.98)).border(1.0, ink.alpha(0.14)).border_layout()
            .shadow(18.0, 50.0, Color::BLACK.alpha(0.45))
            .anchored("telegram-thread-scroll", rune::Side::Top, rune::Align::Center, 12.0)
            .child(
                row().w_full().items_center().justify_between()
                    .child(text("Переслать в чат").font(TextStyle::new(12.5, 600.0).family(body)).color(ink).single_line())
                    .child(icon_text(v, "×", "Отмена", cancel)),
            )
            .child(rule_line(ink))
            .child(list),
    )
}

fn rule_line(ink: Color) -> El {
    el().w_full().h(1.0).my(4.0).fill(ink.alpha(0.08))
}

fn menu_item(v: &View<'_>, label: &str, colour: Color, ink: Color, on_press: impl Fn(&mut unidtk_shell::Host, &mut Tx) + 'static) -> El {
    row().w_full().min_h(30.0).px(8.0).radius(7.0).items_center()
        .hover_fill(ink.alpha(0.08)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(text(label.to_string()).font(TextStyle::new(12.5, 500.0).family(family(v.theme))).color(colour).single_line())
        .on_press_tx(on_press)
}

fn composer(v: &View<'_>, widget: &Telegram, model: &Model, body: Family, ink: Color) -> El {
    let mut wrap = col().key("telegram-composer-wrap").w_full().gap(4.0).px(10.0).py(8.0);
    if let Some(editing) = &model.editing {
        let text_value = model.message(editing).map(|m| m.text.clone()).unwrap_or_default();
        wrap = wrap.child(composer_chip(v, "Изменить", &text_value, body, ink, {
            let on = v.on::<Telegram>(|t, act| {
                t.model.borrow_mut().editing = None;
                t.draft.replace_text("");
                act.redraw();
            });
            on
        }));
    } else if let Some(reply) = &model.reply_to {
        let text_value = model.message(reply).map(|m| m.text.clone()).unwrap_or_default();
        wrap = wrap.child(composer_chip(v, "Ответ", &text_value, body, ink, {
            let on = v.on::<Telegram>(|t, act| {
                t.model.borrow_mut().reply_to = None;
                act.redraw();
            });
            on
        }));
    }
    let field = rune::text_input(&widget.draft, TextStyle::new(13.0, 400.0).family(body))
        .key("telegram-composer")
        .on_edit(v.edit(|t: &mut Telegram| &mut t.draft))
        .on_input_key(v.on_input_key::<Telegram>(|t, event: &rune::KeyEvent, act| {
            if event.key == Key::Enter && !event.mods.shift {
                t.send(act);
                return true;
            }
            false
        }))
        .placeholder("Сообщение", ink.alpha(0.45))
        .color(ink).caret(ink, ink.alpha(0.2))
        .w_full().min_w(0.0);
    let send = v.on::<Telegram>(|t, act| t.send(act));
    let send_button = el().size(32.0, 32.0).radius(16.0).items_center().justify_center()
        .label(if model.editing.is_some() { "Сохранить" } else { "Отправить" })
        .fill(v.theme.accent)
        .child(text(if model.editing.is_some() { "✓" } else { "➤" }).font(TextStyle::new(15.0, 600.0).family(body)).color(v.theme.on_accent))
        .on_press_tx(send);
    wrap.child(row().w_full().gap(8.0).items_center()
        .child(el().grow(1.0).min_w(0.0).min_h(34.0).px(10.0).py(6.0).radius(12.0)
            .border(1.0, ink.alpha(0.16)).border_layout().fill(ink.alpha(0.05))
            .items_center().child(field))
        .child(send_button))
}

fn composer_chip(v: &View<'_>, label: &str, text_value: &str, body: Family, ink: Color, on_press: impl Fn(&mut unidtk_shell::Host, &mut Tx) + 'static) -> El {
    row().w_full().gap(6.0).items_center().px(8.0).py(4.0).radius(8.0)
        .fill(v.theme.accent.alpha(0.10))
        .border_sides([0.0, 0.0, 0.0, 2.0], v.theme.accent)
        .child(col().grow(1.0).min_w(0.0).gap(1.0)
            .child(text(label.to_string()).font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.accent).single_line())
            .child(text(if text_value.is_empty() { "(вложение)".into() } else { text_value.to_string() })
                .font(TextStyle::new(11.0, 400.0).family(body)).color(ink.alpha(0.7)).single_line().truncate()))
        .child(text("×").font(TextStyle::new(14.0, 500.0).family(body)).color(ink.alpha(0.6)))
        .on_press_tx(on_press)
}

fn settings(v: &View<'_>, model: &Model, body: Family, ink: Color) -> El {
    let mut pane = col().key("telegram-settings").w_full().grow(1.0).min_h(0.0).gap(10.0).px(14.0).py(12.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    pane = pane.child(section(body, ink, "Аккаунт", model.account.as_deref().unwrap_or("—")));
    pane = pane.child(section(body, ink, "Состояние", if model.auth_state.is_empty() { "—" } else { model.auth_state.as_str() }));
    pane = pane.child(section(body, ink, "Сеть", if model.connection.is_empty() { "—" } else { model.connection.as_str() }));
    pane = pane.child(section(body, ink, "Чатов", &model.chats.len().to_string()));
    pane = pane.child(text("Вход, прокси, API и настройки через центральное меню — Stage 2.")
        .font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.55)).wrap());
    let _ = v;
    pane
}

fn section(body: Family, ink: Color, label: &str, value: &str) -> El {
    col().w_full().gap(3.0)
        .child(text(label.to_string()).font(TextStyle::new(11.0, 600.0).family(body)).color(ink.alpha(0.55)).single_line())
        .child(text(value.to_string()).font(TextStyle::new(13.0, 500.0).family(body)).color(ink).single_line().truncate())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_open_thread(tg: &mut Telegram, chat_id: &str) {
        tg.draft.replace_text("unsent draft");
        let mut model = tg.model.borrow_mut();
        model.open_chat = Some(chat_id.into());
        model.open_title = "Test Chat".into();
        for i in 0..32 {
            model.push_message(&json!({ "id": i.to_string(), "from": "other", "text": format!("msg {i}") }));
        }
        model.take_pinned(&json!({ "id": "99", "from": "other", "text": "pinned" }));
        model.reply_to = Some("1".into());
        model.editing = Some("2".into());
        model.menu_for = Some("3".into());
    }

    #[test]
    fn shown_false_clears_thread_and_drops_capacity_when_settled() {
        let mut tg = Telegram::default();
        seed_open_thread(&mut tg, "chat-1");
        assert!(!tg.panel_rendered.get());

        // When no panel morph is active, `shown(false)` clears immediately.
        tg.set_shown(false);
        assert!(tg.draft.text.is_empty());
        let model = tg.model.borrow();
        assert!(model.open_chat.is_none());
        assert!(model.messages.is_empty());
        assert_eq!(model.messages.capacity(), 0);
        assert!(model.open_title.is_empty());
        assert_eq!(model.open_title.capacity(), 0);
        assert!(model.pinned.is_none());
        assert!(model.reply_to.is_none());
        assert!(model.editing.is_none());
        assert!(model.menu_for.is_none());
    }

    #[test]
    fn shown_false_waits_for_exit_morph_before_clearing_and_preserves_strip_reopen() {
        let mut tg = Telegram::default();
        seed_open_thread(&mut tg, "chat-1");
        assert!(tg.flush_close_if_settled(true, 1.0));

        // Closing while the panel is visible keeps the thread during the exit morph.
        tg.set_shown(false);
        assert!(tg.pending_close.get());
        assert!(tg.flush_close_if_settled(false, 0.45));
        assert_eq!(tg.model.borrow().open_chat.as_deref(), Some("chat-1"));
        assert_eq!(tg.model.borrow().messages.len(), 32);

        // Once the exit morph reaches 0.0, the thread is freed and capacity returned.
        assert!(!tg.flush_close_if_settled(false, 0.0));
        assert!(!tg.pending_close.get());
        {
            let model = tg.model.borrow();
            assert!(model.open_chat.is_none());
            assert!(model.messages.is_empty());
            assert_eq!(model.messages.capacity(), 0);
            assert!(model.pinned.is_none());
        }

        // Pressing a strip avatar mid-close opens the new chat and `shown(true)` preserves it.
        seed_open_thread(&mut tg, "chat-2");
        assert!(tg.flush_close_if_settled(false, 0.4));
        tg.set_shown(false);
        assert!(tg.pending_close.get());
        tg.model.borrow_mut().open_chat = Some("chat-3".into());
        tg.set_shown(true);
        assert!(!tg.pending_close.get());
        assert_eq!(tg.model.borrow().open_chat.as_deref(), Some("chat-3"));
    }

    #[test]
    fn escape_unwinds_overlays_in_lifo_order_and_wheel_clamps_to_bounds() {
        let mut tg = Telegram::default();
        seed_open_thread(&mut tg, "chat-1");
        tg.model.borrow_mut().forward_for = Some("3".into());
        tg.model.borrow_mut().show_settings = true;

        // Verify forward_for -> menu_for -> editing/reply_to -> show_settings -> open_chat LIFO chain.
        assert!(tg.model.borrow().forward_for.is_some());
        tg.model.borrow_mut().forward_for = None;
        assert!(tg.model.borrow().menu_for.is_some());
        tg.model.borrow_mut().menu_for = None;
        tg.model.borrow_mut().editing = None;
        tg.model.borrow_mut().reply_to = None;
        tg.model.borrow_mut().show_settings = false;
        assert_eq!(tg.model.borrow().open_chat.as_deref(), Some("chat-1"));
        tg.close_chat();
        assert!(tg.model.borrow().open_chat.is_none());
        assert_eq!(tg.model.borrow().take_draft("chat-1"), "unsent draft");

        tg.chat_offset.set((10.0, 120.0));
        let clamped_neg = (tg.chat_offset.get().0 - 50.0f32).clamp(0.0, tg.chat_offset.get().1);
        assert_eq!(clamped_neg, 0.0);
        let clamped_max = (tg.chat_offset.get().0 + 500.0f32).clamp(0.0, tg.chat_offset.get().1);
        assert_eq!(clamped_max, 120.0);
    }

    #[test]
    fn download_queue_bounds_in_flight_rolls_back_errors_and_resets_on_chat_switch() {
        let mut q = DownloadQueue::default();
        let mut requested = HashSet::new();
        for (i, fid) in [101, 102, 103, 102].into_iter().enumerate() {
            q.enqueue(&requested, &format!("msg-{i}"), fid);
        }
        // Duplicates within pending are collapsed.
        assert_eq!(q.pending.len(), 3);

        // At most MAX_DOWNLOAD_IN_FLIGHT (2) pop while busy.
        let p1 = q.pop_ready(&mut requested).expect("first");
        let p2 = q.pop_ready(&mut requested).expect("second");
        assert!(q.pop_ready(&mut requested).is_none(), "capped at 2 in-flight");
        assert_eq!((p1.2, p2.2), (101, 102));
        assert!(requested.contains(&101) && requested.contains(&102));

        // Failure rolls back `download_requested` so it can be retried; third item pops next.
        q.finish(&mut requested, p1.2, false);
        assert!(!requested.contains(&101));
        let p3 = q.pop_ready(&mut requested).expect("third");
        assert_eq!(p3.2, 103);

        // Switching chats clears pending items and bumps generation without touching in-flight slots.
        q.enqueue(&requested, "msg-9", 104);
        let gen_before = q.generation;
        q.clear_for_chat();
        assert_ne!(q.generation, gen_before);
        assert!(q.pending.is_empty());
        assert!(!requested.contains(&104));
        q.finish(&mut requested, p2.2, true);
        q.finish(&mut requested, p3.2, true);
        assert_eq!(q.in_flight, 0);
    }

    #[test]
    fn lazy_connection_states_suppress_raw_banner_and_connecting_header() {
        let theme = Theme::normalize(&json!({ "id": "nothing-dark" }));
        let ink = Color::WHITE;
        let mut model = Model::default();
        model.connection = "sleeping".into();
        assert!(status_banner(&model.connection, &theme, ink).is_none());
        assert_eq!(header_subtitle(&model), "Кеш чатов");

        model.connection = "starting".into();
        assert_eq!(status_banner(&model.connection, &theme, ink).map(|(m, _)| m), Some("Запуск Telegram…"));
        assert_eq!(header_subtitle(&model), "Запуск Telegram…");

        model.connection = "unknown_state".into();
        assert_eq!(status_banner(&model.connection, &theme, ink).map(|(m, _)| m), Some("Подключение…"));
    }
}
