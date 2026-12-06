//! Telegram's native half (`r[modules.vertical-slice]`): the dock strip and the side panel of
//! `modules/telegram/ui` on the native desk, through the shell's widget contract
//! (`unidtk_shell::widget`). The shell draws the bare card (`"chrome": "bare"`), runs the morph
//! into the panel and its nesting zone; this crate draws the strip, the chat list, the thread,
//! the composer and the in-card settings.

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

use model::{Chat, Message, Model};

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
        "telegram-open-uri",
    ],
    make,
    settings: None,
};

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Telegram::default())
}

/// How long a per-chat read waits (`long`, `r[ipc.long-commands-off-thread]`).
const READ_WAIT: Duration = Duration::from_secs(12);
/// How long a send waits.
const SEND_WAIT: Duration = Duration::from_secs(15);
/// More rows than this in one plain list is not drawn; Stage 2 virtualizes it.
const MAX_CHATS: usize = 120;
const MAX_MESSAGES: usize = 500;

#[derive(Default)]
struct Telegram {
    model: Rc<std::cell::RefCell<Model>>,
    draft: TextEdit,
    chat_offset: Rc<Cell<f32>>,
    thread_offset: Rc<Cell<f32>>,
    /// The chat open request this view asked for: an older answer is ignored.
    view_request: u64,
    /// A `telegram-chat-update` arrived; the next tick refetches the list once.
    chats_dirty: bool,
    /// A send is in flight, so the composer disables.
    sending: bool,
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
        }
        act.send("telegram_open_chat", json!({ "chatId": id.clone() }));
        act.call_within::<Telegram>("telegram_messages", json!({ "chatId": id }), READ_WAIT, move |t, result, act| {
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
        act.redraw();
    }

    fn send(&mut self, act: &mut Act<'_>) {
        if self.sending {
            return;
        }
        let Some(chat_id) = self.model.borrow().open_chat.clone() else { return };
        let value = self.draft.text.trim().to_string();
        if value.is_empty() {
            return;
        }
        self.sending = true;
        self.draft.replace_text("");
        act.call_within::<Telegram>("telegram_send_message", json!({ "chatId": chat_id, "text": value }), SEND_WAIT, move |t, result, act| {
            t.sending = false;
            match result {
                Ok(message) => {
                    t.model.borrow_mut().push_message(&message);
                    act.tx.scroll_to_bottom_instant("telegram-thread-scroll");
                }
                Err(error) => t.model.borrow_mut().error = Some(format!("Не отправлено: {error}")),
            }
            act.redraw();
        });
        act.redraw();
    }

    fn close_chat(&mut self) {
        self.view_request += 1;
        let mut model = self.model.borrow_mut();
        model.open_chat = None;
        model.open_title.clear();
        model.messages.clear();
        model.loading_messages = false;
    }

    fn show_settings(&mut self) {
        self.model.borrow_mut().show_settings = true;
    }

    fn hide_settings(&mut self) {
        self.model.borrow_mut().show_settings = false;
    }
}

impl Widget for Telegram {
    fn sync(&mut self, record: &Value) {
        let mut model = self.model.borrow_mut();
        model.show_settings = record["showSettings"].as_bool().unwrap_or(false);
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
        // collapse it (`closeOnOutsideClick: false`).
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

/// The dock strip: the first few chats' avatars, or their initials, over the bare tile.
fn strip(v: &View<'_>, model: &Rc<std::cell::RefCell<Model>>) -> El {
    let tile = v.tile;
    let model = model.borrow();
    let mut bar = col().absolute(tile.x, tile.y).size(tile.w, tile.h).gap(8.0).padding(6.0).items_center();
    let avatar = (tile.w - 12.0).min(46.0);
    let mut shown = 0;
    for chat in model.chats.iter().filter(|chat| !chat.muted || chat.unread > 0).take(6) {
        bar = bar.child(avatar_el(v, chat, avatar));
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

fn family(theme: &Theme) -> Family {
    Theme::family(theme.font_body)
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
    panel = panel.child(header(v, &model, body, ink));
    if model.connection != "ready" && !model.connection.is_empty() {
        panel = panel.child(banner(v, &model, body));
    } else if let Some(error) = &model.error {
        panel = panel.child(banner_text(v, error, v.theme.status_error, body));
    }
    if model.show_settings {
        panel = panel.child(settings(v, &model, body, ink));
    } else if model.open_chat.is_some() {
        panel = panel.child(thread(v, &model, &widget.thread_offset, body, ink));
        panel = panel.child(composer(v, widget, body, ink));
    } else {
        panel = panel.child(chat_list(v, &model, &widget.chat_offset, body, ink));
    }
    panel
}

fn header(v: &View<'_>, model: &Model, body: Family, ink: Color) -> El {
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
    bar
}

fn icon_text(v: &View<'_>, glyph: &str, label: &str, on_press: impl Fn(&mut unidtk_shell::Host, &mut Tx) + 'static) -> El {
    el().size(30.0, 30.0).radius(9.0).items_center().justify_center()
        .label(label.to_string())
        .hover_fill(v.ink.alpha(0.10)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(text(glyph).font(TextStyle::new(17.0, 500.0).family(family(v.theme))).color(v.ink.alpha(0.85)))
        .on_press_tx(on_press)
}

fn banner(v: &View<'_>, model: &Model, body: Family) -> El {
    let word = match model.connection.as_str() {
        "connecting" => "Подключение…",
        "connecting_to_proxy" => "Подключение через прокси…",
        "updating" => "Обновление…",
        "waiting_for_network" => "Нет сети",
        other if other.is_empty() => "Подключение…",
        other => other,
    };
    banner_text(v, word, v.theme.status_warn, body)
}

fn banner_text(_v: &View<'_>, word: &str, colour: Color, body: Family) -> El {
    row().key("telegram-banner").w_full().px(12.0).py(5.0).gap(6.0).items_center()
        .fill(colour.alpha(0.10))
        .child(el().size(6.0, 6.0).radius(3.0).fill(colour))
        .child(text(word).font(TextStyle::new(11.5, 500.0).family(body)).color(colour).single_line().truncate())
}

fn chat_list(v: &View<'_>, model: &Model, offset: &Rc<Cell<f32>>, body: Family, ink: Color) -> El {
    let offset = offset.clone();
    let mut viewport = col().key("telegram-chat-scroll").w_full().grow(1.0).min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: false })
        .on_scroll_offset(move |at| offset.set(at.offset[1]));
    if model.chats.is_empty() {
        return viewport.child(
            el().w_full().py(40.0).items_center().justify_center()
                .child(text(if model.loading_chats { "Загрузка чатов…" } else { "Чатов нет" })
                    .font(TextStyle::new(13.0, 400.0).family(body)).color(ink.alpha(0.55)),
        ),
    );
    }
    let mut rows = col().w_full();
    for chat in model.chats.iter().take(MAX_CHATS) {
        rows = rows.child(chat_row(v, chat, body, ink));
    }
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

fn thread(v: &View<'_>, model: &Model, offset: &Rc<Cell<f32>>, body: Family, ink: Color) -> El {
    let offset = offset.clone();
    let mut viewport = col().key("telegram-thread-scroll").w_full().grow(1.0).min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: true })
        .on_scroll_offset(move |at| offset.set(at.offset[1]));
    if model.messages.is_empty() {
        return viewport.child(
            el().w_full().py(40.0).items_center().justify_center()
                .child(text(if model.loading_messages { "Загрузка сообщений…" } else { "Сообщений нет" })
                    .font(TextStyle::new(13.0, 400.0).family(body)).color(ink.alpha(0.55)),
        ),
    );
    }
    let mut rows = col().w_full();
    for message in model.messages.iter().take(MAX_MESSAGES) {
        rows = rows.child(message_row(v, message, body, ink));
    }
    viewport.child(rows)
}

fn message_row(v: &View<'_>, message: &Message, body: Family, ink: Color) -> El {
    let value = if message.text.is_empty() { "(вложение)".to_string() } else { message.text.clone() };
    let formatted = rich::format(&value, message.entities.as_deref(), ink, TextStyle::new(13.0, 400.0).family(body));
    let mut content = rune::rich(value, formatted.spans).font(TextStyle::new(13.0, 400.0).family(body)).color(ink).wrap_anywhere();
    if !formatted.strikes.is_empty() {
        content = content.strikes(formatted.strikes.iter().map(|(start, end)| (*start, *end, None::<Color>)));
    }
    let mut bubble = col().max_w(360.0).px(10.0).py(6.0).radius(11.0).gap(2.0)
        .fill(if message.outgoing { v.theme.accent.alpha(0.16) } else { ink.alpha(0.07) })
        .child(content)
        .child(text(message.time.clone()).font(TextStyle::new(10.0, 400.0).family(body)).color(ink.alpha(0.5)).single_line());
    let _ = &message.from;
    let mut row_el = row().w_full().px(10.0).py(2.0);
    if message.outgoing {
        row_el = row_el.child(spacer()).child(bubble);
    } else {
        row_el = row_el.child(bubble).child(spacer());
    }
    row_el
}

fn composer(v: &View<'_>, widget: &Telegram, body: Family, ink: Color) -> El {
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
        .label("Отправить")
        .fill(v.theme.accent)
        .child(text("➤").font(TextStyle::new(15.0, 600.0).family(body)).color(v.theme.on_accent))
        .on_press_tx(send);
    row().key("telegram-composer-row").w_full().px(10.0).py(8.0).gap(8.0).items_center()
        .child(el().grow(1.0).min_w(0.0).min_h(34.0).px(10.0).py(6.0).radius(12.0)
            .border(1.0, ink.alpha(0.16)).border_layout().fill(ink.alpha(0.05))
            .items_center().child(field))
        .child(send_button)
}

fn settings(v: &View<'_>, model: &Model, body: Family, ink: Color) -> El {
    let mut pane = col().key("telegram-settings").w_full().grow(1.0).min_h(0.0).gap(10.0).px(14.0).py(12.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    pane = pane.child(section(body, ink, "Аккаунт", model.account.as_deref().unwrap_or("—")));
    pane = pane.child(section(body, ink, "Состояние", if model.auth_state.is_empty() { "—" } else { model.auth_state.as_str() }));
    pane = pane.child(section(body, ink, "Сеть", if model.connection.is_empty() { "—" } else { model.connection.as_str() }));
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
