//! Telegram's native half (`r[modules.vertical-slice]`): the dock strip and the side panel of
//! `modules/telegram/ui` on the native desk, through the shell's widget contract
//! (`unidtk_shell::widget`). The shell draws the bare card (`"chrome": "bare"`), runs the morph
//! into the panel and its nesting zone; this crate draws the strip, the chat list, the thread,
//! the composer, the message menu and the in-card settings.

mod model;
mod rich;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use rune::el::{col, el, row, spacer, text, El};
use rune::{Color, Family, Key, TextStyle, TextEdit, Tx};
use serde_json::{json, Value};
use unidtk_shell::theme::Theme;
use unidtk_shell::widget::{Act, Init, Surface, SurfaceAnchor, SurfaceSize, View, Widget, WidgetType};

use model::{Chat, Message, Model, Reaction};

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
        "telegram-open-uri",
    ],
    make,
    settings: None,
};

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Telegram::default())
}

const READ_WAIT: Duration = Duration::from_secs(12);
const SEND_WAIT: Duration = Duration::from_secs(15);
const MAX_CHATS: usize = 120;
const MAX_MESSAGES: usize = 500;
const QUICK_REACTIONS: [&str; 6] = ["👍", "❤️", "🔥", "😂", "😮", "🙏"];

#[derive(Default)]
struct Telegram {
    model: Rc<std::cell::RefCell<Model>>,
    draft: TextEdit,
    search: TextEdit,
    chat_offset: Rc<Cell<f32>>,
    thread_offset: Rc<Cell<f32>>,
    /// The chat open request this view asked for: an older answer is ignored.
    view_request: u64,
    chats_dirty: bool,
    sending: bool,
    /// A message action is in flight; the menu hides until it answers.
    busy: bool,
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

    fn open_chat(&mut self, id: String, title: String, act: &mut Act<'_>) {
        let request = self.next_request();
        {
            let mut model = self.model.borrow_mut();
            model.open_chat = Some(id.clone());
            model.open_title = title;
            model.messages.clear();
            model.loading_messages = true;
            model.show_settings = false;
            model.error = None;
            model.reply_to = None;
            model.editing = None;
            model.menu_for = None;
            model.pinned = None;
        }
        act.send("telegram_open_chat", json!({ "chatId": id.clone() }));
        act.call_within::<Telegram>("telegram_messages", json!({ "chatId": id.clone() }), READ_WAIT, move |t, result, act| {
            if t.view_request != request {
                return;
            }
            match result {
                Ok(value) => {
                    t.model.borrow_mut().take_messages(&value);
                    act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                }
                Err(error) => {
                    let mut model = t.model.borrow_mut();
                    model.loading_messages = false;
                    model.error = Some(error);
                }
            }
            act.redraw();
        });
        self.load_pinned(id, act);
        act.redraw();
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
        let mut model = self.model.borrow_mut();
        model.open_chat = None;
        model.open_title.clear();
        model.messages.clear();
        model.loading_messages = false;
        model.reply_to = None;
        model.editing = None;
        model.menu_for = None;
        model.pinned = None;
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

    fn forward(&mut self, id: String, act: &mut Act<'_>) {
        // The first cut forwards to the chat selected in the list; a picker follows.
        let (Some(from), Some(to)) = (self.model.borrow().open_chat.clone(), self.model.borrow().chats.iter().find(|chat| Some(&chat.id) != self.model.borrow().open_chat.as_ref()).map(|chat| chat.id.clone())) else { return };
        self.model.borrow_mut().menu_for = None;
        self.busy = true;
        act.call_within::<Telegram>("telegram_forward_messages", json!({ "fromChatId": from, "toChatId": to, "messageIds": [id] }), SEND_WAIT, move |t, result, act| {
            t.busy = false;
            match result {
                Ok(_) => {},
                Err(error) => t.model.borrow_mut().error = Some(format!("Не переслано: {error}")),
            }
            act.redraw();
        });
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
        if v.open || v.progress > 0.0 {
            out = out.child(panel(v, self));
        }
        out = out.child(strip(v, &self.model));
        let _ = tile;
        Some(out)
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
                self.model.borrow_mut().take_status(payload);
                act.redraw();
            }
            "telegram-chat-update" => {
                if !snapshot {
                    self.chats_dirty = true;
                }
            }
            "telegram-message-new" => {
                let chat_id = payload["chatId"].as_str().unwrap_or_default();
                if self.model.borrow().open_chat.as_deref() == Some(chat_id) {
                    self.model.borrow_mut().push_message(&payload["message"]);
                    act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                    act.redraw();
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
        self.chats_dirty.then_some(0.4)
    }

    fn tick(&mut self, _now: &unidtk_shell::widget::LocalTime, act: &mut Act<'_>) -> bool {
        if self.chats_dirty {
            self.chats_dirty = false;
            self.load_chats(act);
            return true;
        }
        false
    }

    fn escape(&mut self, _act: &mut Act<'_>) -> bool {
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
        // collapse it (`closeOnOutsideClick: false`). An open message menu closes first.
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
        let next = (cell.get() - delta * 0.8).max(0.0);
        cell.set(next);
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
    let mut bar = col().absolute(tile.x, tile.y).size(tile.w, tile.h).gap(gap).padding(pad).items_center();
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
/// and its badge in the ink instead.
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
    if chat.muted {
        holder = holder.opacity(0.62);
    }
    holder = holder.child(avatar_el(v, chat, side));
    if chat.unread > 0 {
        let label = if chat.unread > 99 { "99+".to_string() } else { chat.unread.to_string() };
        let ink = if chat.muted { v.ink } else { v.theme.on_accent };
        holder = holder
            .label(format!("{}, непрочитанных: {}", chat.title, chat.unread))
            .child(
                el().absolute(side - 13.0, 0.0).min_w(15.0).h(15.0).px(3.0).radius(7.5)
                    .items_center().justify_center()
                    .fill(if chat.muted { v.ink.alpha(0.8) } else { v.theme.accent })
                    .child(text(label).font(TextStyle::new(9.5, 700.0).family(family(v.theme))).color(ink).single_line()),
            );
    }
    holder
}

fn avatar_el(v: &View<'_>, chat: &Chat, side: f32) -> El {
    let mut holder = el().size(side, side).radius(side / 2.0).clip_rounded(side / 2.0)
        .items_center().justify_center()
        .fill(v.theme.bg_elevated.alpha(0.22));
    if let Some(path) = &chat.photo_path {
        if let Some(image) = v.image_file(path, side) {
            if image.error().is_none() {
                holder = holder.child(el().size(side, side).pixels_fit(image.pixels(), rune::SurfaceFit::Fill));
                return holder.label(chat.title.clone());
            }
        }
    }
    let initials = if chat.initials.is_empty() {
        chat.title.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    } else {
        chat.initials.clone()
    };
    holder.child(
        text(initials).font(TextStyle::new((side * 0.34).max(11.0), 600.0).family(family(v.theme))).color(v.ink),
    ).label(chat.title.clone())
}

fn panel(v: &View<'_>, widget: &Telegram) -> El {
    let model = widget.model.borrow();
    let body = family(v.theme);
    let ink = v.ink;
    let mut panel = col().absolute(0.0, 0.0).size(v.frame.w, v.frame.h);
    panel = panel.child(header(v, &model, widget, body, ink));
    if model.connection != "ready" && !model.connection.is_empty() {
        panel = panel.child(banner_text(v, match model.connection.as_str() {
            "connecting" => "Подключение…",
            "connecting_to_proxy" => "Подключение через прокси…",
            "updating" => "Обновление…",
            "waiting_for_network" => "Нет сети",
            other => other,
        }, v.theme.status_warn, body));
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
        if let Some(id) = &model.menu_for {
            panel = panel.child(message_menu(v, id, &model, body, ink));
        }
    } else {
        panel = panel.child(search_bar(v, widget, body, ink));
        panel = panel.child(chat_list(v, &model, &widget.chat_offset, &widget.search, body, ink));
    }
    panel
}

fn header(v: &View<'_>, model: &Model, widget: &Telegram, body: Family, ink: Color) -> El {
    let title = if model.open_chat.is_some() && !model.show_settings {
        model.open_title.clone()
    } else if model.show_settings {
        "Настройки".into()
    } else {
        "Telegram".into()
    };
    let account = model.account.clone().unwrap_or_else(|| "Подключение…".into());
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

fn chat_list(v: &View<'_>, model: &Model, offset: &Rc<Cell<f32>>, search: &TextEdit, body: Family, ink: Color) -> El {
    let offset = offset.clone();
    let mut viewport = col().key("telegram-chat-scroll").w_full().grow(1.0).min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .on_scroll_offset(move |at| offset.set(at.offset[1]));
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
    let count = chats.len();
    let rows_data: Vec<Chat> = chats.into_iter().cloned().collect();
    let key_ids: Vec<String> = rows_data.iter().map(|chat| chat.id.clone()).collect();
    let build_data = rows_data.clone();
    let rows = col().key("telegram-chat-rows").w_full().growth(rune::GrowthSpec::default())
        .virtual_rows(count, 60.0,
            move |_host: &unidtk_shell::Host, i| key_ids.get(i).cloned().unwrap_or_default().into(),
            move |host: &unidtk_shell::Host, i| {
                let Some(view) = host.widget_view("telegram") else { return el() };
                let Some(chat) = build_data.get(i) else { return el() };
                chat_row(&view, chat, family(&view.theme), view.ink)
            })
        .virtual_rows_version((model.revision, query.clone()));
    viewport.child(rows)
}

fn chat_row(v: &View<'_>, chat: &Chat, body: Family, ink: Color) -> El {
    let id = chat.id.clone();
    let title = chat.title.clone();
    let subtitle = if chat.preview.is_empty() { chat.time.clone() } else { chat.preview.clone() };
    let mut line = row().key(format!("telegram-chat:{}", chat.id)).w_full().h(60.0).px(10.0).py(4.0).gap(9.0).items_center()
        .hover_fill(ink.alpha(0.06)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .on_press_tx(v.on::<Telegram>(move |t, act| {
            let title = title.clone();
            let id = id.clone();
            t.open_chat(id, title, act);
        }));
    line = line.child(avatar_el(v, chat, 42.0));
    let name = text(chat.title.clone()).font(TextStyle::new(13.5, 600.0).family(body)).color(ink).single_line().truncate();
    let preview = text(subtitle).font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.62)).single_line().truncate();
    let mut right = col().grow(1.0).min_w(0.0).gap(2.0).child(name).child(preview);
    if chat.unread > 0 {
        let badge = el().min_w(18.0).h(18.0).px(5.0).radius(9.0).items_center().justify_center()
            .fill(if chat.muted { ink.alpha(0.18) } else { v.theme.accent })
            .child(text(chat.unread.to_string()).font(TextStyle::new(11.0, 600.0).family(body)).color(if chat.muted { ink } else { v.theme.on_accent }));
        right = row().w_full().items_center().gap(8.0).child(right).child(badge);
    }
    line.child(right)
}

fn pin_bar(v: &View<'_>, pinned: &Message, body: Family, ink: Color) -> El {
    row().key("telegram-pin-bar").w_full().px(12.0).py(5.0).gap(8.0).items_center()
        .fill(v.theme.accent.alpha(0.10))
        .child(el().size(3.0, 22.0).radius(1.5).fill(v.theme.accent))
        .child(col().grow(1.0).min_w(0.0).gap(1.0)
            .child(text("Закреплённое сообщение").font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.accent).single_line())
            .child(text(if pinned.text.is_empty() { "(вложение)".into() } else { pinned.text.clone() })
                .font(TextStyle::new(11.5, 400.0).family(body)).color(ink.alpha(0.75)).single_line().truncate()))
}

fn thread(v: &View<'_>, model: &Model, offset: &Rc<Cell<f32>>, body: Family, ink: Color) -> El {
    let offset = offset.clone();
    let mut viewport = col().key("telegram-thread-scroll").w_full().grow(1.0).min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: true })
        .on_scroll_offset(move |at| offset.set(at.offset[1]));
    if model.messages.is_empty() {
        return viewport.child(
            el().w_full().py(40.0).items_center().justify_center()
                .child(text(if model.loading_messages { "Загрузка сообщений…" } else { "Сообщений нет" })
                    .font(TextStyle::new(13.0, 400.0).family(body)).color(ink.alpha(0.55))),
        );
    }
    // Groups: one row per message, or one row per album (its members collapse into it).
    let mut groups: Vec<Vec<Message>> = Vec::new();
    let mut index = 0;
    while index < model.messages.len().min(MAX_MESSAGES) {
        let message = &model.messages[index];
        if let Some(album) = message.album.clone() {
            let mut group = Vec::new();
            while index < model.messages.len() && model.messages[index].album.as_deref() == Some(album.as_str()) {
                group.push(model.messages[index].clone());
                index += 1;
            }
            groups.push(group);
            continue;
        }
        groups.push(vec![message.clone()]);
        index += 1;
    }
    let count = groups.len();
    let keys: Vec<String> = groups.iter().map(|group| group[0].id.clone()).collect();
    let build_groups = groups.clone();
    let rows = col().key("telegram-thread-rows").w_full().growth(rune::GrowthSpec::default())
        .virtual_rows(count, 56.0,
            move |_host: &unidtk_shell::Host, i| keys.get(i).cloned().unwrap_or_default().into(),
            move |host: &unidtk_shell::Host, i| {
                let Some(view) = host.widget_view("telegram") else { return el() };
                let Some(group) = build_groups.get(i) else { return el() };
                if group.len() > 1 {
                    album_row(&view, group, family(&view.theme), view.ink)
                } else {
                    message_row(&view, &group[0], family(&view.theme), view.ink)
                }
            })
        .virtual_rows_version((model.revision, model.menu_for.clone()));
    viewport.child(rows)
}

fn album_row(v: &View<'_>, messages: &[Message], body: Family, ink: Color) -> El {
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
    let mut cell = el().size(side, side).radius(9.0).clip_rounded(9.0).fill(ink.alpha(0.08));
    if let Some(path) = &message.attachment_path {
        if let Some(image) = v.image_file(path, side) {
            if image.error().is_none() {
                cell = cell.child(el().size(side, side).pixels_fit(image.pixels(), rune::SurfaceFit::Fill));
            }
        }
    } else {
        let label = message.attachment.clone().unwrap_or_else(|| "Медиа".into());
        cell = cell.child(el().absolute(0.0, 0.0).size(side, side).items_center().justify_center()
            .child(text(label).font(TextStyle::new(11.0, 500.0).family(family(v.theme))).color(ink.alpha(0.7)).wrap_anywhere()));
    }
    cell.key(format!("telegram-media:{}", message.id))
}

fn message_row(v: &View<'_>, message: &Message, body: Family, ink: Color) -> El {
    let value = if message.text.is_empty() {
        message.attachment.clone().unwrap_or_else(|| "(вложение)".into())
    } else {
        message.text.clone()
    };
    let formatted = rich::format(&value, message.entities.as_deref(), ink, TextStyle::new(13.0, 400.0).family(body));
    let mut content = rune::rich(value, formatted.spans).font(TextStyle::new(13.0, 400.0).family(body)).color(ink).wrap_anywhere();
    if !formatted.strikes.is_empty() {
        content = content.strikes(formatted.strikes.iter().map(|(start, end)| (*start, *end, None::<Color>)));
    }
    let mut bubble = col().max_w(360.0).px(10.0).py(6.0).radius(11.0).gap(3.0)
        .fill(if message.outgoing { v.theme.accent.alpha(0.16) } else { ink.alpha(0.07) });
    if let Some(sender) = &message.reply_to_sender {
        let quote = message.reply_to_text.clone().unwrap_or_default();
        bubble = bubble.child(col().w_full().pl(6.0).gap(1.0)
            .border_sides([0.0, 0.0, 0.0, 2.0], v.theme.accent.alpha(0.6))
            .child(text(sender.clone()).font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.accent).single_line().truncate())
            .child(text(quote).font(TextStyle::new(10.5, 400.0).family(body)).color(ink.alpha(0.65)).single_line().truncate()));
    } else if message.reply_to_id.is_some() {
        bubble = bubble.child(text("↩ ответ").font(TextStyle::new(10.5, 500.0).family(body)).color(v.theme.accent).single_line());
    }
    if message.attachment_kind.is_some() && message.text.is_empty() {
        let label = message.attachment.clone().unwrap_or_else(|| "Вложение".into());
        bubble = bubble.child(row().gap(6.0).items_center()
            .child(el().size(26.0, 26.0).radius(7.0).fill(v.theme.accent.alpha(0.2)))
            .child(text(label).font(TextStyle::new(12.0, 500.0).family(body)).color(ink)));
    } else {
        bubble = bubble.child(content);
    }
    if !message.reactions.is_empty() {
        let mut reactions = row().gap(4.0).flex_wrap();
        for reaction in &message.reactions {
            reactions = reactions.child(reaction_chip(v, reaction, body, ink));
        }
        bubble = bubble.child(reactions);
    }
    bubble = bubble.child(text(message.time.clone()).font(TextStyle::new(10.0, 400.0).family(body)).color(ink.alpha(0.5)).single_line());
    let id = message.id.clone();
    let menu = v.on::<Telegram>(move |t, act| {
        t.model.borrow_mut().menu_for = Some(id.clone());
        act.redraw();
    });
    let mut row_el = row().w_full().px(10.0).py(2.0);
    let message_id = message.id.clone();
    let hit = bubble
        .key(format!("telegram-message:{}", message.id))
        .on_secondary_press_local(v.on_secondary::<Telegram>(move |t, _point, act| {
            t.model.borrow_mut().menu_for = Some(message_id.clone());
            act.redraw();
        }));
    let bubble = hit.on_press_tx(menu);
    if message.outgoing {
        row_el = row_el.child(spacer()).child(bubble);
    } else {
        row_el = row_el.child(bubble).child(spacer());
    }
    row_el
}

fn reaction_chip(v: &View<'_>, reaction: &Reaction, body: Family, ink: Color) -> El {
    let label = if let Some(path) = &reaction.path {
        // A custom emoji is an image; fall back to a dot until it loads.
        if let Some(image) = v.image_file(path, 15.0) {
            if image.error().is_none() {
                let _ = image;
            }
        }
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
    menu = menu.child(reactions).child(rule_line(v, ink));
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
        v.on::<Telegram>(move |t, act| t.forward(id.clone(), act))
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

fn rule_line(v: &View<'_>, ink: Color) -> El {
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
