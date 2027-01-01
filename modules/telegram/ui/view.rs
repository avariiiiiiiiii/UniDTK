//! Two-pane Rune UI for the native Telegram surface (`r[theme.tokens-only]`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use rune::el::{col, el, row, spacer, text, El};
use rune::{Color, Family, Key, TextEdit, TextStyle, Tx};
use unidtk_ui::surface::{Clip, Pose as MorphPose};
use unidtk_ui::theme::{contrast_ratio, readable_on, Theme};
use unidtk_ui::widget::{Placement, View};

use crate::model::{
    self, Chat, ChatListTab, ConfirmAction, ForumTopic, InlineButton, Lightbox, Member, Message,
    Model, ProxyKind, Reaction, ThreadItem,
};
use crate::{rich, Telegram, CONFIRM_RECT, FORWARD_RECT, MAIN_RECT, PANEL_H, PANEL_W, QUICK_REACTIONS, SIDEBAR_W, MAX_CHATS};

fn full_pose(radius: f32) -> MorphPose {
    MorphPose {
        clip: Clip { insets: [0.0; 4], radius },
        progress: 1.0,
        opacity: 1.0,
        wash: 0.0,
        done: true,
        open: true,
    }
}

/// Local morph frame/pose, or a settled full-open pose before the first transition.
/// A settled popup whose content geometry changed since it opened (async rights, changed
/// account/mention count) is drawn at its current target; a running or closing morph keeps
/// its sampled frame so the clip is continuous.
fn pose_for(v: &View<'_>, key: &str, target: Placement, radius: f32) -> (Placement, MorphPose) {
    match v.morph(key) {
        Some((_, pose)) if pose.done && pose.open => (target, full_pose(radius)),
        Some((frame, pose)) => (frame, pose),
        None => (target, full_pose(radius)),
    }
}

/// The fill of a nested container inside the Telegram window (a bar, pill, banner or bubble).
///
/// The window's outer Liquid Glass is already painted by the card chrome (`r[shell.one-morph]`),
/// so a nested element never mounts a GPU glass slot of its own: under the glass shader it
/// becomes a faint theme wash the refracted light still reads through while dense chat text
/// keeps `>= 4.5:1` (`r[theme.contrast]`); the tinted card themes keep the plain surface at
/// `surface_opacity`, exactly as before (`r[theme.tokens-only]`).
fn nested_surface_fill(v: &View<'_>) -> Color {
    if v.theme.uses_glass_shader() {
        if v.theme.is_light_surface() {
            v.theme.bg_elevated.alpha(0.08)
        } else {
            v.theme.surface_deep.alpha(0.38)
        }
    } else {
        v.theme.surface.alpha(v.theme.surface_opacity)
    }
}

/// The fill of a floating popup's content (`r[theme.tokens-only]`).
///
/// A popup is drawn through `surface::clip_el_surface` with a `SurfaceSpec::popup`, whose own
/// live-refraction layer paints the material (`r[shell.one-morph]`); under the glass shader the
/// content therefore adds no wash on top of it (no alpha compounding). The tinted card themes
/// keep the plain surface at `surface_opacity`.
fn popup_surface_fill(v: &View<'_>) -> Color {
    if v.theme.uses_glass_shader() {
        Color::TRANSPARENT
    } else {
        v.theme.surface.alpha(v.theme.surface_opacity)
    }
}

fn track_key(v: &View<'_>, key: &str) -> impl Fn(&mut unidtk_ui::Host, [f32; 4], &mut Tx) + 'static {
    let key = key.to_string();
    v.on_drawn_layout::<Telegram>(move |t, rect, act| {
        t.menu_anchor.track(&key, rect);
        act.tx.live_only();
    })
}

fn track_layout(v: &View<'_>, key: String) -> impl Fn(&mut unidtk_ui::Host, [f32; 4], &mut Tx) + 'static {
    v.on_drawn_layout::<Telegram>(move |t, rect, act| {
        t.menu_anchor.track(&key, rect);
        act.tx.live_only();
    })
}

fn mention_rect(count: usize) -> Placement {
    let n = count.clamp(0, 5) as f32;
    let h = if n <= 0.0 { 0.0 } else { 8.0 + n * 28.0 + (n - 1.0).max(0.0) * 2.0 };
    Placement { x: crate::MAIN_X + 8.0, y: (PANEL_H - 64.0 - h).max(0.0), w: crate::MAIN_W - 16.0, h }
}



fn family(theme: &Theme) -> Family {
    Theme::family(theme.font_body)
}

fn rule_h(ink: Color) -> El {
    el().w_full().h(1.0).fill(ink.alpha(0.09))
}

fn rule_v(ink: Color) -> El {
    el().w(1.0).h_full().fill(ink.alpha(0.09))
}

// Geometric glyphs in a 24-unit box, so a control's mark is centred by construction instead of
// by a font's ascent, descent and leading (`r[theme.tokens-only]`: the colour is the only token).
const GLYPH_BOX: f32 = 24.0;

fn stroked(strokes: &[([f32; 2], [f32; 2])], color: Color, width: f32) -> rune::Shape {
    strokes
        .iter()
        .fold(rune::Shape::new().view_box(GLYPH_BOX, GLYPH_BOX), |shape, (a, b)| {
            shape.line(*a, *b, width, rune::LineCap::Round, color)
        })
}

/// The composer's attach mark: two strokes crossing at the exact centre of the box.
fn plus_glyph(color: Color) -> rune::Shape {
    stroked(&[([12.0, 5.0], [12.0, 19.0]), ([5.0, 12.0], [19.0, 12.0])], color, 2.0)
}

/// The send mark: a filled triangle whose centroid sits on the box centre, so it stays centred
/// whether the button paints it at 12 pt or 16 pt.
fn send_glyph(color: Color) -> rune::Shape {
    rune::Shape::new()
        .view_box(GLYPH_BOX, GLYPH_BOX)
        .fill([[6.5, 4.0], [20.0, 12.0], [6.5, 20.0]], color)
}

fn pin_glyph(color: Color) -> rune::Shape {
    stroked(&[([12.0, 3.5], [12.0, 16.0]), ([8.5, 16.0], [15.5, 16.0]), ([12.0, 16.0], [12.0, 20.5])], color, 2.0)
}

fn chevron_left_glyph(color: Color) -> rune::Shape {
    stroked(&[([15.0, 5.0], [8.5, 12.0]), ([8.5, 12.0], [15.0, 19.0])], color, 2.4)
}

fn chevron_glyph(color: Color) -> rune::Shape {
    stroked(&[([9.0, 5.0], [15.5, 12.0]), ([15.5, 12.0], [9.0, 19.0])], color, 2.4)
}

fn cross_glyph(color: Color) -> rune::Shape {
    stroked(&[([6.0, 6.0], [18.0, 18.0]), ([18.0, 6.0], [6.0, 18.0])], color, 2.2)
}

/// Collapsed vertical dock strip of chat avatars anchored on the desk edge.
pub(crate) fn strip(v: &View<'_>, model: &Rc<RefCell<Model>>) -> El {
    let tile = v.tile;
    let model = model.borrow();
    let pad = 6.0;
    let gap = 8.0;
    // Whole points: the strip's width follows the card, and a fractional avatar would ask the
    // image cache for a new decode on every pixel of a resize.
    let avatar = ((tile.w - pad * 2.0).clamp(20.0, 46.0)).round();
    let step = avatar + gap;
    let fit = (((tile.h - pad * 2.0 + gap) / step).floor() as usize).max(1);
    let mut bar = col()
        .absolute(tile.x, tile.y)
        .size(tile.w, tile.h)
        .gap(gap)
        .padding(pad)
        .items_center()
        .justify_center();
    let mut shown = 0;
    for chat in model.chats.iter().take(fit) {
        bar = bar.child(strip_avatar(v, &model, chat, avatar));
        shown += 1;
    }
    if shown == 0 {
        let accent = v.accent_ink();
        bar = bar.child(
            el().size(avatar, avatar)
                .radius(avatar / 2.0)
                .items_center()
                .justify_center()
                .fill(accent.alpha(0.22))
                .child(text("TG").font(TextStyle::new(15.0, 700.0).family(family(v.theme))).color(v.ink))
                .on_press(v.on::<Telegram>(|_t, act| act.open())),
        );
    }
    bar
}

/// Dimming stays on leaf elements so muted avatars never allocate isolated `Rgba16Float` targets.
fn strip_avatar(v: &View<'_>, model: &Model, chat: &Chat, side: f32) -> El {
    let id = chat.id.clone();
    let title = model.display_chat_title(chat).to_string();
    let saved = model.is_saved_chat(&chat.id);
    let strip_key = format!("telegram-strip:{}", chat.id);
    let mut holder = el()
        .key(strip_key.clone())
        .size(side, side)
        .radius(side / 2.0)
        .hover_fill(v.ink.alpha(0.10))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .on_drawn_layout_tx(track_layout(v, strip_key))
        .on_press(v.on::<Telegram>(move |t, act| {
            t.menu_anchor.forget(&format!("telegram-chat:{id}"));
            t.open_chat(id.clone(), title.clone(), act);
            act.open();
        }));
    holder = holder.child(avatar_el(v, chat, side, chat.muted, saved));
    if chat.unread > 0 || chat.is_marked_unread {
        let dim = if chat.muted { 0.62 } else { 1.0 };
        let label = if chat.unread > 99 {
            "99+".to_string()
        } else if chat.unread > 0 {
            chat.unread.to_string()
        } else {
            String::new()
        };
        let fg = if chat.muted { v.ink.alpha(dim) } else { v.theme.on_accent };
        let badge = if label.is_empty() {
            el().absolute(side - 10.0, 1.0)
                .size(10.0, 10.0)
                .radius(5.0)
                .fill(if chat.muted { v.ink.alpha(0.55) } else { v.theme.accent })
        } else {
            el().absolute(side - 13.0, 0.0)
                .min_w(15.0)
                .h(15.0)
                .px(3.0)
                .radius(7.5)
                .items_center()
                .justify_center()
                .fill(if chat.muted { v.ink.alpha(0.8 * dim) } else { v.theme.accent })
                .child(text(label).font(TextStyle::new(9.5, 700.0).family(family(v.theme))).color(fg).single_line())
        };
        holder = holder
            .label(format!("{}, непрочитанных: {}", chat.title, chat.unread))
            .child(badge);
    }
    holder
}

/// The decode target for an avatar: `side` snapped to whole points so a dock strip that resizes
/// with the card reuses one `ImageCache` entry per size step instead of one per pixel width.
/// Rune decodes straight to this box at the host scale (`ImageCache::file_resized`), so a 32-44 pt
/// avatar never pulls a full-resolution JPEG into memory.
fn avatar_px(side: f32) -> f32 {
    side.round().clamp(12.0, 64.0)
}

fn avatar_el(v: &View<'_>, chat: &Chat, side: f32, dim: bool, saved: bool) -> El {
    let alpha = if dim { 0.52 } else { 1.0 };
    if saved {
        return el()
            .size(side, side)
            .radius(side / 2.0)
            .items_center()
            .justify_center()
            .fill(v.theme.accent.alpha(0.85 * alpha))
            .child(
                text("★")
                    .font(TextStyle::new((side * 0.44).max(12.0), 700.0).family(family(v.theme)))
                    .color(v.theme.on_accent.alpha(alpha)),
            )
            .label("Избранное");
    }
    if let Some(path) = &chat.photo_path {
        let box_px = avatar_px(side);
        if let Some(image) = v.image_file_fit(path, [box_px, box_px], rune::SurfaceFit::Fill) {
            if image.error().is_none() {
                let paint = |opacity: f32| {
                    el()
                        .size(side, side)
                        .radius(side / 2.0)
                        .pixels_fit(image.pixels(), rune::SurfaceFit::Fill)
                        .opacity(opacity)
                };
                if v.theme.folder_icons_mono {
                    // `folderIcons: mono` (Nothing Classic) washes chat photos toward the theme
                    // ink so the dock, the list and the header read as one monochrome set, while
                    // `color` (Sea Glass) keeps them. Both stay on theme tokens
                    // (`r[theme.tokens-only]`) and keep the disc's contrast (`r[theme.contrast]`).
                    return el()
                        .size(side, side)
                        .radius(side / 2.0)
                        .fill(v.ink.alpha(0.16 * alpha))
                        .border(1.0, v.ink.alpha(0.16 * alpha))
                        .child(paint(0.62 * alpha))
                        .child(
                            el()
                                .absolute(0.0, 0.0)
                                .size(side, side)
                                .radius(side / 2.0)
                                .fill(v.ink.alpha(0.30 * alpha)),
                        )
                        .label(chat.title.clone());
                }
                return paint(alpha).label(chat.title.clone());
            }
        }
    }
    let initials = if chat.initials.trim().is_empty() {
        chat.title.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    } else {
        chat.initials.clone()
    };
    el().size(side, side)
        .radius(side / 2.0)
        .items_center()
        .justify_center()
        .fill(v.theme.bg_elevated.alpha(0.32 * alpha))
        .border(1.0, v.ink.alpha(0.08 * alpha))
        .border_layout()
        .child(
            text(initials)
                .font(TextStyle::new((side * 0.34).max(11.0), 600.0).family(family(v.theme)))
                .color(v.ink.alpha(alpha)),
        )
        .label(chat.title.clone())
}

/// Expanded two-pane Telegram messenger panel.
pub(crate) fn panel(v: &View<'_>, widget: &Telegram) -> El {
    let model = widget.model.borrow();
    let body = family(v.theme);
    let ink = v.ink;
    let mut root = el()
        .key("telegram-panel-root")
        .drawn_rect_into(&widget.menu_anchor.drawn)
        .absolute(0.0, 0.0)
        .size(v.frame.w, v.frame.h)
        .on_press(v.on::<Telegram>(|t, act| {
            if t.model.borrow().show_accounts {
                t.dismiss_accounts(act);
            } else if t.model.borrow().chat_menu_for.is_some() {
                t.dismiss_chat_menu(act);
            } else if t.model.borrow().menu_for.is_some() {
                t.dismiss_message_menu(act);
            }
        }));

    if model.needs_auth() && !model.show_settings {
        let auth = auth_screen(v, widget, &model, body, ink);
        let (frame, pose) = pose_for(v, "tg-auth", Placement { x: 0.0, y: 0.0, w: PANEL_W, h: PANEL_H }, 0.0);
        root = root.child(unidtk_ui::surface::clip_el("telegram-auth-clip", frame, pose, auth));
        return root;
    }

    let split = row()
        .w_full()
        .h_full()
        .child(sidebar(v, widget, &model, body, ink))
        .child(rule_v(ink))
        .child(el().grow(1.0).min_w(0.0).h_full());
    root = root.child(split);

    let (main_frame, main_pose) = pose_for(v, "tg-main", MAIN_RECT, 0.0);
    // While a pane transition unfolds, the previous pane stays drawn underneath the clip
    // (`r[motion.clip-morph]`): the new surface expands over it with no blank gap. The
    // underlay is inert and namespaced under `prev-` so its keys, scroll state, and layout
    // observers never collide with the live pane; the live pane gets the surface wash while
    // unfolding so it covers the underlay instead of ghosting transparently over it.
    //
    // The wash carries the theme's `surface_opacity`, never an opaque 1.0: the window's outer
    // Liquid Glass is already painted by the card chrome (`r[shell.one-morph]`), so the
    // unfolding pane glides in as translucent glass instead of flashing an opaque slab, and a
    // tinted card theme (`surface_opacity` 0.97 / 1.0) keeps its exact look
    // (`r[theme.tokens-only]`, `r[motion.clip-morph]`).
    let main_running = matches!(v.morph("tg-main"), Some((_, pose)) if !(pose.done && pose.open));
    let surface_fill = v.theme.surface_wash(v.tint).alpha(v.theme.surface_opacity);
    if main_running {
        let prev = widget.prev_main.borrow();
        if let Some(prev) = prev.as_ref() {
            root = root.child(
                el().absolute(MAIN_RECT.x, MAIN_RECT.y).size(MAIN_RECT.w, MAIN_RECT.h).inert()
                    .child(main_pane(v, widget, prev, body, ink, "prev-")),
            );
            root = root.child(unidtk_ui::surface::underlay_scrim(MAIN_RECT, main_pose, surface_fill));
        }
    } else {
        widget.prev_main.borrow_mut().take();
    }
    let main = main_pane(v, widget, &model, body, ink, "");
    root = root.child(unidtk_ui::surface::clip_el_unfold(
        "telegram-main-clip",
        main_frame,
        main_pose,
        surface_fill,
        ink,
        main,
    ));

    if model.show_accounts || v.morph_alive("tg-accounts") {
        let target = widget.account_popover_rect();
        let (frame, pose) = pose_for(v, "tg-accounts", target, 11.0);
        root = root.child(account_popover(v, &model, frame, pose, body, ink));
    }
    if model.chat_menu_for.is_some() || v.morph_alive("tg-chat-menu") {
        let chat_id = model.chat_menu_for.clone().or_else(|| widget.last_chat_menu.clone());
        if let Some(chat_id) = chat_id {
            let target = widget.chat_menu_rect();
            let (frame, pose) = pose_for(v, "tg-chat-menu", target, 11.0);
            root = root.child(chat_context_menu(v, widget, &chat_id, &model, frame, pose, body, ink));
        }
    }
    if model.menu_for.is_some() || v.morph_alive("tg-message-menu") {
        let id = model.menu_for.clone().or_else(|| widget.last_menu_id.clone());
        if let Some(id) = id {
            let target = widget.message_menu_rect();
            let (frame, pose) = pose_for(v, "tg-message-menu", target, 12.0);
            root = root.child(message_menu(v, widget, &id, &model, frame, pose, body, ink));
        }
    }
    if model.forward_for.is_some() || v.morph_alive("tg-forward") {
        let id = model.forward_for.clone().or_else(|| widget.last_forward.clone());
        if let Some(id) = id {
            let (frame, pose) = pose_for(v, "tg-forward", FORWARD_RECT, 12.0);
            root = root.child(forward_picker(v, widget, &id, &model, frame, pose, body, ink));
        }
    }
    let confirm = if model.confirm.is_some() {
        model.confirm.as_ref()
    } else if v.morph_alive("tg-confirm") {
        widget.last_confirm.as_ref()
    } else {
        None
    };
    if let Some(confirm) = confirm {
        let (frame, pose) = pose_for(v, "tg-confirm", CONFIRM_RECT, 12.0);
        root = root.child(confirm_dialog(v, confirm, frame, pose, body, ink));
    }
    if model.lightbox.is_some() || v.morph_alive("tg-lightbox") {
        let lb = model.lightbox.clone().or_else(|| widget.last_lightbox.clone());
        if let Some(lb) = lb {
            let export = model.message(&lb.message_id).is_some_and(|msg| msg.can_save)
                && model.open_chat.as_deref().and_then(|id| model.find_chat(id)).is_some_and(|chat| !chat.protected);
            let (frame, pose) = pose_for(v, "tg-lightbox", Placement { x: 0.0, y: 0.0, w: PANEL_W, h: PANEL_H }, 0.0);
            root = root.child(lightbox_overlay(v, &lb, export, frame, pose, body, ink));
        }
    }
    if model.mention_query.is_some() || v.morph_alive("tg-mention") {
        let members = if model.members.is_empty() { widget.last_mentions.clone() } else { model.members.clone() };
        if !members.is_empty() {
            let target = mention_rect(members.len());
            let (frame, pose) = pose_for(v, "tg-mention", target, 9.0);
            root = root.child(mention_popup(v, &members, frame, pose, body, ink));
        }
    }
    if widget.player.is_some() || v.morph_alive("tg-player") {
        root = root.child(crate::player::overlay(v, widget));
    }
    root
}

fn sidebar(v: &View<'_>, widget: &Telegram, model: &Model, body: Family, ink: Color) -> El {
    let acc_label = model.account.as_deref().unwrap_or("Telegram");
    let multi = model.accounts.len() > 1;
    let account_btn = row()
        .key("telegram-account-btn")
        .grow(1.0)
        .min_w(0.0)
        .h(32.0)
        .px(8.0)
        .gap(5.0)
        .radius(9.0)
        .items_center()
        .hover_fill(ink.alpha(0.08))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(
            text(if multi { format!("{acc_label} ▾") } else { acc_label.to_string() })
                .font(TextStyle::new(13.5, 600.0).family(body))
                .color(ink)
                .single_line()
                .truncate(),
        )
        .on_drawn_layout_tx(track_key(v, "telegram-account-btn"))
        .on_press(v.on::<Telegram>(|t, act| {
            if t.model.borrow().show_accounts {
                t.dismiss_accounts(act);
                return;
            }
            let target = t.account_popover_rect();
            let origin = t.menu_anchor.local_rect_or("telegram-account-btn", Placement { x: 8.0, y: 8.0, w: 200.0, h: 32.0 });
            let origin = unidtk_ui::surface::project_origin(origin, target);
            t.dismiss_chat_menu(act);
            t.dismiss_message_menu(act);
            {
                let mut m = t.model.borrow_mut();
                m.show_accounts = true;
                m.chat_menu_for = None;
                m.menu_for = None;
            }
            act.open_popup("tg-accounts", target, origin, 9.0, 11.0);
            act.redraw();
        }));

    let saved_btn = icon_btn(
        v,
        "★",
        "Избранное",
        !model.show_settings && model.open_chat.as_deref().is_some_and(|id| model.is_saved_chat(id)),
        v.on::<Telegram>(|t, act| t.open_saved_messages(act)),
    ).on_drawn_layout_tx(track_key(v, "telegram-saved-btn"));
    let settings_btn = icon_btn(
        v,
        "⚙",
        "Настройки Telegram",
        model.show_settings,
        v.on::<Telegram>(|t, act| {
            if t.model.borrow().show_settings {
                t.close_settings(act);
            } else {
                t.open_settings(act);
            }
        }),
    ).on_drawn_layout_tx(track_key(v, "telegram-settings-btn"));

    let top = row()
        .w_full()
        .h(48.0)
        .px(8.0)
        .gap(3.0)
        .items_center()
        .child(account_btn)
        .child(saved_btn)
        .child(settings_btn);

    let search_field = rune::text_input(&widget.search, TextStyle::new(12.0, 400.0).family(body))
        .key("telegram-search")
        .on_edit(v.edit(|t: &mut Telegram| &mut t.search))
        .on_input_change(v.on::<Telegram>(|t, act| {
            let val = t.search.text.clone();
            t.on_sidebar_search_changed(&val, act);
        }))
        .single_line()
        .placeholder("Поиск чатов и @имен", ink.alpha(0.45))
        .color(ink)
        .caret(ink, ink.alpha(0.22))
        .w_full()
        .min_w(0.0);

    let mut search_box = row()
        .w_full()
        .h(30.0)
        .px(9.0)
        .gap(4.0)
        .radius(9.0)
        .items_center()
        .border(1.0, ink.alpha(0.13))
        .border_layout()
        .fill(ink.alpha(0.05))
        .child(search_field);
    if !widget.search.text.is_empty() {
        search_box = search_box.child(
            el().size(18.0, 18.0)
                .radius(9.0)
                .items_center()
                .justify_center()
                .hover_fill(ink.alpha(0.12))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text("×").font(TextStyle::new(13.0, 500.0).family(body)).color(ink.alpha(0.65)))
                .on_press(v.on::<Telegram>(|t, act| {
                    t.search.replace_text("");
                    t.on_sidebar_search_changed("", act);
                })),
        );
    }

    let mut tab_strip = row()
        .px(8.0)
        .py(5.0)
        .gap(4.0)
        .items_center();
    let accent = v.accent_ink();
    for (title, tab, unread) in model.ordered_tabs() {
        let active = model.active_tab == tab;
        let tab_key = match tab {
            ChatListTab::All => "telegram-tab:all".to_string(),
            ChatListTab::Folder(id) => format!("telegram-tab:folder:{id}"),
            ChatListTab::Archive => "telegram-tab:archive".to_string(),
        };
        let label = if matches!(tab, ChatListTab::Folder(_)) && unread > 0 {
            format!("{title} {}", unread.min(999))
        } else {
            title
        };
        tab_strip = tab_strip.child(
            el().key(tab_key.clone())
                .shrink_by(0.0)
                .px(8.0)
                .py(3.5)
                .radius(7.0)
                .max_w(140.0)
                .fill(if active { accent.alpha(0.20) } else { ink.alpha(0.05) })
                .hover_fill(if active { accent.alpha(0.26) } else { ink.alpha(0.10) })
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .on_drawn_layout_tx(track_layout(v, tab_key.clone()))
                .child(
                    text(label)
                        .font(TextStyle::new(10.5, if active { 600.0 } else { 500.0 }).family(body))
                        .color(if active { accent } else { ink.alpha(0.74) })
                        .single_line()
                        .truncate(),
                )
                .on_press(v.on::<Telegram>(move |t, act| t.set_tab(tab, act))),
        );
    }
    let tabs_scroll = widget.tabs_scroll.clone();
    let tabs = el()
        .key("telegram-folder-tabs")
        .w_full()
        .h(34.0)
        .shrink_by(0.0)
        .scroll_x()
        .on_scroll_offset(move |at: rune::ScrollPos| tabs_scroll.set((at.offset[0], at.max[0])))
        .on_wheel(v.on_wheel::<Telegram>(|t, ev, act| {
            let (cur, max) = t.tabs_scroll.get();
            if max <= 0.5 {
                return false;
            }
            let delta = if ev.dx.abs() > ev.dy.abs() { -ev.dx } else { -ev.dy };
            if delta.abs() < 0.01 {
                return false;
            }
            let next = (cur + delta).clamp(0.0, max);
            t.tabs_scroll.set((next, max));
            act.tx.scroll_to("telegram-folder-tabs", next, 0.0);
            true
        }))
        .child(tab_strip);

    let chat = chat_list(model, &widget.chat_offset, &widget.search, body, ink, model.active_tab, "")
        .on_drawn_layout_tx(track_key(v, "telegram-chat-scroll"));
    let mut bar = col()
        .key("telegram-sidebar")
        .w(SIDEBAR_W)
        .h_full()
        .child(top)
        .child(el().w_full().px(8.0).child(search_box))
        .child(tabs)
        .child(rule_h(ink));
    match v.morph("tg-chat-list") {
        Some((frame, pose)) if !(pose.done && pose.open) => {
            // The previous tab's list stays drawn underneath the unfolding clip
            // (`r[motion.clip-morph]`), inert so its stale rows take no clicks mid-flight,
            // with a dissolve scrim softening it into the panel surface.
            // The wash carries the theme's `surface_opacity` so a tab switch unfolds as
            // translucent Liquid Glass over the scrim instead of an opaque slab
            // (`r[theme.tokens-only]`, `r[motion.clip-morph]`).
            let surface_fill = v.theme.surface_wash(v.tint).alpha(v.theme.surface_opacity);
            match widget.prev_tab.get() {
                Some(prev) => {
                    bar = bar.child(
                        chat_list(model, &widget.prev_chat_offset, &widget.search, body, ink, prev, "prev-").inert(),
                    );
                    bar = bar.child(unidtk_ui::surface::underlay_scrim(frame, pose, surface_fill));
                }
                None => bar = bar.child(el().w_full().grow(1.0).min_h(0.0)),
            }
            bar = bar.child(unidtk_ui::surface::clip_el_unfold(
                "telegram-chat-list-clip",
                frame,
                pose,
                surface_fill,
                ink,
                col().instant_changes().w_full().h_full().child(chat),
            ));
        }
        _ => {
            widget.prev_tab.set(None);
            bar = bar.child(chat);
        }
    }
    bar
}

fn chat_list(
    model: &Model,
    offset: &Rc<Cell<(f32, f32)>>,
    search: &TextEdit,
    body: Family,
    ink: Color,
    tab: ChatListTab,
    ns: &str,
) -> El {
    let offset = offset.clone();
    let live = ns.is_empty();
    let scroll_key = if live { "telegram-chat-scroll".to_string() } else { format!("{ns}telegram-chat-scroll") };
    let mut viewport = col()
        .key(scroll_key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .py(4.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    if live {
        viewport = viewport.on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])));
    }

    let query = search.text.trim().to_lowercase();
    let source: &[Chat] = match tab {
        ChatListTab::All => &model.chats,
        ChatListTab::Archive => &model.archived_chats,
        ChatListTab::Folder(fid) => model.folder_chats.get(&fid).map(Vec::as_slice).unwrap_or(&[]),
    };
    let mut rows_vec: Vec<Chat> = source
        .iter()
        .filter(|c| {
            query.is_empty()
                || c.title.to_lowercase().contains(&query)
                || model.display_chat_title(c).to_lowercase().contains(&query)
                || c.preview.to_lowercase().contains(&query)
        })
        .take(MAX_CHATS)
        .cloned()
        .collect();

    if !query.is_empty() {
        for remote in &model.server_chats {
            if !rows_vec.iter().any(|c| c.id == remote.id) {
                rows_vec.push(remote.clone());
            }
        }
    }

    if rows_vec.is_empty() {
        let loading_current_folder = matches!(tab, ChatListTab::Folder(fid) if model.loading_folder == Some(fid));
        let empty = if (tab == ChatListTab::Archive && model.loading_archive)
            || loading_current_folder
            || model.loading_chats
            || model.searching_chats
        {
            "Загрузка…"
        } else if !query.is_empty() {
            "Ничего не найдено"
        } else if tab == ChatListTab::Archive {
            "Архив пуст"
        } else if matches!(tab, ChatListTab::Folder(_)) {
            "В папке нет чатов"
        } else {
            "Чатов нет"
        };
        return viewport.child(
            el().w_full()
                .py(36.0)
                .items_center()
                .justify_center()
                .child(text(empty).font(TextStyle::new(12.5, 400.0).family(body)).color(ink.alpha(0.5))),
        );
    }

    let rows_data: Rc<[Chat]> = rows_vec.into();
    let count = rows_data.len();
    let key_data = Rc::clone(&rows_data);
    let active_id = model.open_chat.clone();
    let saved_id = model.saved_chat_id();
    let rows_ns = ns.to_string();
    let key_ns = ns.to_string();
    let rows = col()
        .key(format!("{ns}telegram-chat-rows"))
        .w_full()
        .growth(rune::GrowthSpec::default())
        .virtual_rows(
            count,
            58.0,
            move |_host: &unidtk_ui::Host, i| {
                key_data.get(i).map_or_else(String::new, |c| format!("{key_ns}{}", c.id)).into()
            },
            move |host: &unidtk_ui::Host, i| {
                let Some(view) = host.widget_view("telegram") else { return el() };
                let Some(chat) = rows_data.get(i) else { return el() };
                let selected = active_id.as_deref() == Some(chat.id.as_str());
                let saved = saved_id.as_deref() == Some(chat.id.as_str());
                chat_row(&view, chat, selected, saved, family(&view.theme), view.ink, &rows_ns)
            },
        )
        .virtual_rows_version((model.revision, tab, query, model.open_chat.clone()));
    viewport.child(rows)
}

fn chat_row(v: &View<'_>, chat: &Chat, selected: bool, saved: bool, body: Family, ink: Color, ns: &str) -> El {
    let id = chat.id.clone();
    let id_ctx = chat.id.clone();
    let row_key = format!("{ns}telegram-chat:{}", chat.id);
    let title = if saved { "Избранное".to_string() } else { chat.title.clone() };
    let open_title = title.clone();
    let time_str = model::format_timestamp(&chat.time, v.now);
    let preview_str = if chat.preview.is_empty() {
        if saved { "Заметки и файлы".into() } else { String::new() }
    } else {
        chat.preview.clone()
    };

    let accent = v.accent_ink();
    let mut av = el().size(40.0, 40.0).child(avatar_el(v, chat, 40.0, false, saved));
    if !saved && chat.kind == "private" && chat.status.as_deref() == Some("online") {
        av = av.child(
            el().absolute(29.0, 29.0)
                .size(10.0, 10.0)
                .radius(5.0)
                .fill(accent)
                .border(1.5, v.theme.surface)
                .border_layout(),
        );
    }

    let mut top = row().w_full().items_center().gap(4.0).child(
        text(title)
            .font(TextStyle::new(12.8, 600.0).family(body))
            .color(ink)
            .single_line()
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    );
    if chat.is_forum || chat.has_subchats {
        top = top.child(text("#").font(TextStyle::new(10.0, 600.0).family(body)).color(ink.alpha(0.45)).single_line());
    }
    if chat.muted && !saved {
        top = top.child(text("🔇").font(TextStyle::new(9.0, 400.0).family(body)).color(ink.alpha(0.4)).single_line());
    }
    if chat.favorite {
        top = top.child(text("📌").font(TextStyle::new(9.0, 400.0).family(body)).color(ink.alpha(0.5)).single_line());
    }
    if !time_str.is_empty() {
        top = top.child(text(time_str).font(TextStyle::new(10.0, 400.0).family(body)).color(ink.alpha(0.46)).single_line());
    }

    let mut bottom = row().w_full().items_center().gap(6.0).child(
        text(preview_str)
            .font(TextStyle::new(11.5, 400.0).family(body))
            .color(ink.alpha(0.58))
            .single_line()
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    );
    if chat.unread > 0 {
        bottom = bottom.child(
            el().min_w(17.0)
                .h(17.0)
                .px(4.5)
                .radius(8.5)
                .items_center()
                .justify_center()
                .fill(if chat.muted { ink.alpha(0.18) } else { v.theme.accent })
                .child(
                    text(if chat.unread > 999 { "999+".into() } else { chat.unread.to_string() })
                        .font(TextStyle::new(10.0, 600.0).family(body))
                        .color(if chat.muted { ink.alpha(0.85) } else { v.theme.on_accent })
                        .single_line(),
                ),
        );
    } else if chat.is_marked_unread {
        bottom = bottom.child(
            el().size(9.0, 9.0)
                .radius(4.5)
                .fill(if chat.muted { ink.alpha(0.32) } else { v.theme.accent }),
        );
    }

    let bg = if selected { accent.alpha(0.15) } else { Color::TRANSPARENT };
    let hover = if selected { accent.alpha(0.19) } else { ink.alpha(0.06) };
    let mut row_el = row()
        .key(row_key.clone())
        .w_full()
        .h_full()
        .px(7.0)
        .gap(8.0)
        .radius(9.0)
        .items_center()
        .clip_corners([9.0; 4])
        .fill(bg)
        .hover_fill(hover)
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(av)
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(top).child(bottom))
        .on_press(v.on::<Telegram>(move |t, act| {
            t.open_chat(id.clone(), open_title.clone(), act);
        }))
        .on_secondary_press_local(v.on_secondary::<Telegram>(move |t, pt, act| {
            t.menu_anchor.capture(pt, act.tx, None);
            t.dismiss_accounts(act);
            t.dismiss_message_menu(act);
            t.dismiss_forward(act);
            {
                let mut m = t.model.borrow_mut();
                m.show_accounts = false;
                m.menu_for = None;
                m.forward_for = None;
                m.chat_menu_for = Some(id_ctx.clone());
            }
            t.last_chat_menu = Some(id_ctx.clone());
            let target = t.chat_menu_rect();
            let origin = unidtk_ui::surface::project_origin(t.menu_anchor.point_origin(20.0), target);
            act.open_popup("tg-chat-menu", target, origin, 10.0, 11.0);
            act.redraw();
        }));
    // Only the live list tracks its rows as popup/transition origins; the underlay's
    // namespaced keys must not overwrite them.
    if ns.is_empty() {
        row_el = row_el.on_drawn_layout_tx(track_layout(v, row_key));
    }
    el().w_full().h(58.0).px(5.0).py(1.5).child(row_el)
}

fn main_pane(v: &View<'_>, widget: &Telegram, model: &Model, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let mut pane = col().key(format!("{ns}telegram-main-pane")).w_full().h_full();
    pane = pane.child(main_header(v, widget, model, body, ink, ns));
    pane = pane.child(rule_h(ink).key(format!("{ns}telegram-rule-top")));

    if model.open_chat.is_none() || model.show_settings {
        if let Some((msg, color)) = status_banner(&model.connection, v.theme, ink) {
            pane = pane.child(banner(v, msg, color, false, body).key(format!("{ns}telegram-status-banner")));
        }
        if let Some(error) = &model.error {
            pane = pane.child(banner(v, error, v.theme.status_error, true, body).key(format!("{ns}telegram-error-banner")));
        }
    }

    if model.show_settings {
        return pane.child(settings_view(v, widget, model, body, ink, ns));
    }
    let Some(chat_id) = model.open_chat.as_deref() else {
        return pane.child(empty_thread(v, body, ink));
    };
    if model.show_topics {
        let mut field = rune::text_input(&widget.topic_search, TextStyle::new(12.0, 400.0).family(body))
            .key(format!("{ns}telegram-topic-search"))
            .single_line()
            .placeholder(if model.linked_only { "Поиск связанных чатов" } else { "Поиск тем" }, ink.alpha(0.55))
            .color(ink).caret(ink, ink.alpha(0.22)).grow(1.0).min_w(0.0);
        if live {
            field = field
                .on_edit(v.edit(|t: &mut Telegram| &mut t.topic_search))
                .on_input_change(v.on::<Telegram>(|t, act| t.on_topic_search(act)))
                .on_input_key(v.on_input_key::<Telegram>(|t, ev, act| {
                    if ev.key == Key::Enter { t.load_topics(false, false, act); return true; }
                    false
                }));
        }
        let mut search = row().w_full().h(32.0).px(10.0).gap(8.0).items_center()
            .radius(9.0).fill(ink.alpha(0.055)).child(field);
        if !widget.topic_search.text.is_empty() {
            search = search.child(icon_btn(v, "×", "Сбросить поиск", false,
                v.on::<Telegram>(|t, act| { t.topic_search.replace_text(""); t.on_topic_search(act); })));
        }
        let pane = pane.child(el().w_full().px(10.0).pt(7.0).child(search));
        return pane.child(topics_view(v, model, &widget.topics_offset, body, ink, ns));
    }
    if model.show_in_chat_search {
        pane = pane.child(in_chat_search_bar(v, widget, model, body, ink, ns).key(format!("{ns}telegram-in-chat-search")));
    }

    let (scroll_y, scroll_max) = widget.thread_offset.get();
    let show_jump_bottom = live && (model.detached_history || (scroll_max > 120.0 && (scroll_max - scroll_y) > 140.0));
    let mut thread_wrap = el()
        .key(format!("{ns}telegram-thread-wrap"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(thread_view(v, widget, model, chat_id, body, ink, ns));
    if let Some(pin) = model.pinned.as_ref().filter(|_| !model.show_topics) {
        thread_wrap = thread_wrap.child(pin_bar(v, model, pin, !model.composer_read_only(), body, ns));
    }
    if show_jump_bottom {
        thread_wrap = thread_wrap.child(
            el().key(format!("{ns}telegram-scroll-bottom"))
                .absolute(v.frame.w - SIDEBAR_W - 46.0, (v.frame.h - 156.0).max(16.0))
                .w(34.0)
                .h(34.0)
                .radius(17.0)
                .items_center()
                .justify_center()
                .fill(nested_surface_fill(v))
                .border(1.0, ink.alpha(0.18))
                .border_layout()
                .hover_fill(v.accent_ink().alpha(0.22))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .label("К последним сообщениям")
                .child(text("↓").font(TextStyle::new(15.0, 600.0).family(body)).color(ink))
                .on_press(v.on::<Telegram>(|t, act| t.scroll_to_latest(act))),
        );
    }
    pane = pane.child(thread_wrap);
    pane = pane.child(rule_h(ink).key(format!("{ns}telegram-rule-bottom")));
    if model.composer_read_only() {
        return pane.child(row().key(format!("{ns}telegram-read-only-composer")).w_full().h(50.0).px(14.0).items_center()
            .child(text("Только чтение · нет права отправлять сообщения")
                .font(TextStyle::new(12.5, 400.0).family(body)).color(ink.alpha(0.65))));
    }
    pane.child(composer(v, widget, model, chat_id, body, ink, ns))
}

fn main_header(v: &View<'_>, _widget: &Telegram, model: &Model, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let mut bar = row().key(format!("{ns}telegram-header")).w_full().h(48.0).px(12.0).items_center().gap(8.0);
    if model.show_settings {
        let mut back = icon_btn(
            v,
            "×",
            "Закрыть настройки",
            false,
            v.on::<Telegram>(|t, act| t.close_settings(act)),
        )
        .key(format!("{ns}telegram-settings-back"));
        if live {
            back = back.on_drawn_layout_tx(track_key(v, "telegram-settings-back"));
        }
        bar = bar
            .child(
                text("Настройки Telegram")
                    .font(TextStyle::new(14.5, 600.0).family(body))
                    .color(ink)
                    .single_line()
                    .grow(1.0),
            )
            .child(back);
    } else if let Some(cid) = model.open_chat.as_deref() {
        if model.can_return_to_topics() {
            let mut back = icon_btn(
                v,
                "‹",
                if model.open_thread_title.is_some() { "К темам" } else { "К связанным чатам" },
                false,
                v.on::<Telegram>(|t, act| t.back_to_topics(act)),
            )
            .key(format!("{ns}telegram-back-btn"));
            if live {
                back = back.on_drawn_layout_tx(track_key(v, "telegram-back-btn"));
            }
            bar = bar.child(back);
        }
        let saved = model.is_saved_chat(cid);
        if let Some(chat) = model.find_chat(cid) {
            bar = bar.child(
                el().key(format!("{ns}tg-header-av-slot"))
                    .instant_changes()
                    .child(avatar_el(v, chat, 32.0, false, saved).key(format!("{ns}tg-header-av:{cid}"))),
            );
        }
        let title = match &model.open_thread_title {
            Some(tt) if !model.show_topics => format!("{} · {tt}", model.open_title),
            _ if saved => "Избранное".to_string(),
            _ => model.open_title.clone(),
        };
        let (subtitle, accent_sub) = thread_subtitle(model, cid, v.now);
        let mut meta = col().grow(1.0).min_w(0.0).gap(1.0).child(
            text(title)
                .font(TextStyle::new(14.0, 600.0).family(body))
                .color(ink)
                .single_line()
                .truncate(),
        );
        // Late connection events, errors, and pins must not displace the reading position.
        if let Some(error) = model.error.as_ref() {
            meta = meta.child(row().key(format!("{ns}telegram-error-banner"))
                .h(17.0).w_full().items_center().gap(4.0)
                .label(format!("{error} · Скрыть ошибку"))
                .child(text(error.clone()).font(TextStyle::new(11.0, 500.0).family(body))
                    .color(v.theme.status_error).grow(1.0).min_w(0.0).single_line().truncate())
                .child(text("×").font(TextStyle::new(13.0, 600.0).family(body))
                    .color(v.theme.status_error))
                .on_press(v.on::<Telegram>(|t, act| {
                    t.model.borrow_mut().error = None;
                    act.redraw();
                })));
        } else if let Some((status, color)) = status_banner(&model.connection, v.theme, ink) {
            meta = meta.child(text(status).key(format!("{ns}telegram-status-banner"))
                .font(TextStyle::new(11.0, 500.0).family(body)).color(color).single_line().truncate());
        } else if !subtitle.is_empty() {
            meta = meta.child(
                text(subtitle)
                    .font(TextStyle::new(11.0, if accent_sub { 500.0 } else { 400.0 }).family(body))
                    .color(if accent_sub { v.accent_ink() } else { ink.alpha(0.56) })
                    .single_line()
                    .truncate(),
            );
        }
        bar = bar.child(meta);
        let peer = model.find_chat(cid);
        if model.show_topics {
            bar = bar.child(icon_btn(v, "↻", "Обновить список", false,
                v.on::<Telegram>(|t, act| t.load_topics(false, false, act))).key(format!("{ns}telegram-refresh-topics")));
            let mut all_btn = icon_btn(v, "☰", "Все сообщения", false,
                v.on::<Telegram>(|t, act| t.open_all_messages(act))).key(format!("{ns}telegram-all-messages"));
            if live {
                all_btn = all_btn.on_drawn_layout_tx(track_key(v, "telegram-all-messages"));
            }
            bar = bar.child(all_btn);
        } else if peer.is_some_and(|chat| chat.is_forum) && !model.can_return_to_topics() {
            let mut topics_btn = icon_btn(v, "#", "Темы форума", false,
                v.on::<Telegram>(|t, act| t.show_topic_list(false, act))).key(format!("{ns}telegram-open-topics"));
            if live {
                topics_btn = topics_btn.on_drawn_layout_tx(track_key(v, "telegram-open-topics"));
            }
            bar = bar.child(topics_btn);
        }
        if !(model.show_topics && model.linked_only) && peer.is_some_and(|c|
            c.has_subchats || matches!(c.kind.as_str(), "channel" | "supergroup"))
        {
            let mut linked_btn = icon_btn(v, "⇄", "Связанные чаты и обсуждение", false,
                v.on::<Telegram>(|t, act| t.show_topic_list(true, act))).key(format!("{ns}telegram-linked-chats"));
            if live {
                linked_btn = linked_btn.on_drawn_layout_tx(track_key(v, "telegram-linked-chats"));
            }
            bar = bar.child(linked_btn);
        }
        if !model.show_topics {
            bar = bar.child(icon_btn(
                v,
                "⌕",
                "Поиск в чате",
                model.show_in_chat_search,
                v.on::<Telegram>(|t, act| t.toggle_in_chat_search(act)),
            ));
        }
        let cid_menu = cid.to_string();
        let mut menu_btn = icon_btn(
            v,
            "⋯",
            "Действия с чатом",
            model.chat_menu_for.as_deref() == Some(cid),
            v.on::<Telegram>(move |t, act| {
                if t.model.borrow().chat_menu_for.as_deref() == Some(cid_menu.as_str()) {
                    t.dismiss_chat_menu(act);
                    return;
                }
                t.menu_anchor.clear();
                t.dismiss_accounts(act);
                t.dismiss_message_menu(act);
                t.dismiss_forward(act);
                {
                    let mut m = t.model.borrow_mut();
                    m.menu_for = None;
                    m.chat_menu_for = Some(cid_menu.clone());
                }
                t.last_chat_menu = Some(cid_menu.clone());
                let target = t.chat_menu_rect();
                let origin = t.menu_anchor.local_rect_or("telegram-chat-menu-btn", Placement { x: PANEL_W - 60.0, y: 10.0, w: 28.0, h: 28.0 });
                let origin = unidtk_ui::surface::project_origin(origin, target);
                act.open_popup("tg-chat-menu", target, origin, 9.0, 11.0);
                act.redraw();
            }),
        )
        .key(format!("{ns}telegram-chat-menu-btn"));
        if live {
            menu_btn = menu_btn.on_drawn_layout_tx(track_key(v, "telegram-chat-menu-btn"));
        }
        bar = bar.child(menu_btn);
    } else {
        bar = bar.child(
            text("Telegram")
                .font(TextStyle::new(14.5, 600.0).family(body))
                .color(ink.alpha(0.85))
                .grow(1.0),
        );
    }

    bar.child(icon_btn(
        v,
        "—",
        "Свернуть Telegram",
        false,
        v.on::<Telegram>(|_t, act| act.close()),
    ))
}

#[cfg(test)]
pub(crate) fn thread_subtitle_for_test(model: &Model, chat_id: &str) -> (String, bool) {
    thread_subtitle(model, chat_id, unidtk_ui::desk::LocalTime::from_unix_secs(1_767_438_000).unwrap())
}

fn thread_subtitle(model: &Model, chat_id: &str, now: unidtk_ui::desk::LocalTime) -> (String, bool) {
    if model.is_saved_chat(chat_id) {
        return ("Заметки и файлы".into(), false);
    }
    let chat = model.find_chat(chat_id);
    let is_private = chat.is_some_and(|c| c.kind == "private");
    if let Some((sender, action)) = model.active_peer_action(chat_id, Instant::now()).filter(|_|
        !model.show_topics && model.open_thread_id.is_none()) {
        let label = model::format_chat_action(sender, action, is_private);
        if !label.is_empty() {
            return (label, true);
        }
    }
    if model.show_topics {
        return (if model.linked_only { "Связанные чаты" } else { "Темы форума" }.into(), false);
    }
    let Some(chat) = chat else { return (String::new(), false) };
    if is_private {
        if let Some(st) = chat.status.as_deref() {
            return model::format_user_status(st, now);
        }
        return ("Личный чат".into(), false);
    }
    // Member and online counts belong to the open chat's header only, never to the
    // sidebar rows. Counts are space-grouped (`1 250`) like Telegram prints them.
    let members = chat.member_count.filter(|&n| n > 0);
    let online = chat.online_member_count.filter(|&n| n > 0);
    if chat.kind == "channel" {
        return match members {
            Some(n) => (format!("Канал · {} подп.", model::format_count(n)), false),
            None => ("Канал".into(), false),
        };
    }
    match (members, online) {
        (Some(n), Some(online)) => (
            format!("{} участн., {} в сети", model::format_count(n), model::format_count(online)),
            false,
        ),
        (Some(n), None) => (format!("{} участн.", model::format_count(n)), false),
        (None, Some(online)) => (format!("{} в сети", model::format_count(online)), true),
        (None, None) => ("Группа".into(), false),
    }
}

fn empty_thread(v: &View<'_>, body: Family, ink: Color) -> El {
    col()
        .w_full()
        .grow(1.0)
        .items_center()
        .justify_center()
        .gap(10.0)
        .child(
            text("Выберите чат слева")
                .font(TextStyle::new(13.5, 500.0).family(body))
                .color(ink.alpha(0.55)),
        )
        .child(
            el().px(14.0)
                .py(7.0)
                .radius(9.0)
                .fill(v.accent_ink().alpha(0.16))
                .hover_fill(v.accent_ink().alpha(0.24))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text("★ Открыть Избранное").font(TextStyle::new(12.0, 500.0).family(body)).color(v.accent_ink()).single_line())
                .on_press(v.on::<Telegram>(|t, act| t.open_saved_messages(act))),
        )
}

fn topics_view(
    v: &View<'_>,
    model: &Model,
    offset: &Rc<Cell<(f32, f32)>>,
    body: Family,
    ink: Color,
    ns: &str,
) -> El {
    let live = ns.is_empty();
    let offset = offset.clone();
    let mut list = col()
        .key(format!("{ns}telegram-topics-scroll"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(8.0)
        .gap(3.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    if live {
        list = list.on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])));
    }
    for topic in &model.topics {
        list = list.child(topic_row(v, topic, body, ink, ns));
    }
    let more = model.next_cursor.is_some();
    if model.loading_topics {
        let label = if more { "Загрузка…" } else if model.linked_only { "Поиск связанных чатов…" } else { "Загрузка тем…" };
        return list.child(el().key(format!("{ns}telegram-topics-loading")).w_full().py(24.0).items_center().justify_center()
            .child(text(label).font(TextStyle::new(12.5, 400.0).family(body)).color(ink.alpha(0.65))));
    }
    if let Some(error) = &model.topics_error {
        list = list.child(col().w_full().py(18.0).gap(8.0).items_center()
            .child(text(error.clone()).font(TextStyle::new(12.5, 500.0).family(body)).color(ink.alpha(0.8)))
            .child(action_pill("Повторить", ink.alpha(0.09), ink, body,
                v.on::<Telegram>(move |t, act| t.load_topics(more, false, act))).key(format!("{ns}telegram-topics-retry"))));
    } else if more {
        list = list.child(row().w_full().py(10.0).justify_center().child(
            action_pill("Ещё темы", ink.alpha(0.08), ink, body,
                v.on::<Telegram>(|t, act| t.load_topics(true, false, act))).key(format!("{ns}telegram-topics-more"))));
    } else if model.topics.is_empty() {
        let label = if !model.topic_query.is_empty() { "Ничего не найдено" } else if model.linked_only {
            "Нет доступных связанных чатов" } else { "В этом форуме пока нет тем" };
        list = list.child(col().key(format!("{ns}telegram-topics-empty")).w_full().py(36.0).gap(10.0).items_center()
            .child(text(label).font(TextStyle::new(12.5, 400.0).family(body)).color(ink.alpha(0.65)))
            .child(action_pill("Открыть историю", ink.alpha(0.08), ink, body,
                v.on::<Telegram>(|t, act| t.open_all_messages(act)))));
    }
    list
}

fn topic_row(v: &View<'_>, topic: &ForumTopic, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let chosen = topic.clone();
    let (key, glyph, hint) = if let Some(id) = &topic.subchat_id {
        (format!("telegram-subchat:{id}"), if topic.is_forum { "#" } else { "↗" },
            if topic.is_forum { "Форум сообщества" } else { "Связанный чат" })
    } else { (format!("telegram-topic:{}", topic.thread_id), "#", "Тема") };
    let preview = if topic.preview.trim().is_empty() { hint.to_string() } else { topic.preview.clone() };
    let track = key.clone();
    let mut r = row()
        .key(format!("{ns}{key}"))
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(8.0)
        .radius(9.0)
        .items_center()
        .hover_fill(ink.alpha(0.07))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(text(glyph).font(TextStyle::new(15.0, 600.0).family(body)).color(v.accent_ink()))
        .child(
            col().grow(1.0).min_w(0.0).gap(1.0)
                .child(text(topic.name.clone()).font(TextStyle::new(13.0, 600.0).family(body)).color(ink).single_line().truncate())
                .child(text(preview).font(TextStyle::new(11.5, 400.0).family(body)).color(ink.alpha(0.55)).single_line().truncate()),
        );
    if live {
        r = r.on_drawn_layout_tx(track_layout(v, track));
    }
    if topic.pinned || topic.closed {
        let label = match (topic.pinned, topic.closed) {
            (true,true) => "Закреплена · закрыта",
            (true,false) => "Закреплена",
            _ => "Закрыта",
        };
        r = r.child(text(label).font(TextStyle::new(10.0, 500.0).family(body)).color(ink.alpha(0.58)).single_line());
    }
    if topic.unread > 0 {
        r = r.child(
            el().min_w(18.0).h(18.0).px(5.0).radius(9.0).items_center().justify_center()
                .fill(v.theme.accent)
                .child(text(topic.unread.to_string()).font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.on_accent).single_line()),
        );
    }
    r.on_press(v.on::<Telegram>(move |t, act| t.open_topic(chosen.clone(), act)))
}

fn in_chat_search_bar(v: &View<'_>, widget: &Telegram, model: &Model, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let mut field = rune::text_input(&widget.thread_search, TextStyle::new(12.0, 400.0).family(body))
        .key(format!("{ns}telegram-thread-search"))
        .single_line()
        .placeholder("Найти сообщение (Enter)…", ink.alpha(0.45))
        .color(ink)
        .caret(ink, ink.alpha(0.22))
        .w_full()
        .min_w(0.0);
    if live {
        field = field
            .on_edit(v.edit(|t: &mut Telegram| &mut t.thread_search))
            .on_input_key(v.on_input_key::<Telegram>(|t, ev, act| {
                if ev.key == Key::Enter {
                    if t.model.borrow().search_results.is_empty() {
                        t.run_in_chat_search(act);
                    } else {
                        t.step_search_result(if ev.mods.shift { -1 } else { 1 }, act);
                    }
                    return true;
                }
                false
            }));
    }

    let counter = if model.searching_messages {
        "…".to_string()
    } else if !model.search_results.is_empty() {
        format!("{}/{}", model.search_cursor + 1, model.search_results.len())
    } else {
        String::new()
    };

    let mut r = row()
        .w_full()
        .px(10.0)
        .py(6.0)
        .gap(6.0)
        .items_center()
        .fill(ink.alpha(0.03))
        .child(
            el().grow(1.0).min_w(0.0).h(28.0).px(8.0).radius(8.0)
                .border(1.0, ink.alpha(0.14)).border_layout().items_center()
                .child(field),
        );
    if !counter.is_empty() {
        r = r.child(text(counter).font(TextStyle::new(11.0, 500.0).family(body)).color(ink.alpha(0.6)).single_line());
    }
    r.child(icon_btn(v, "⌕", "Искать", false, v.on::<Telegram>(|t, act| t.run_in_chat_search(act))))
        .child(icon_btn(v, "↑", "Предыдущее", false, v.on::<Telegram>(|t, act| t.step_search_result(1, act))))
        .child(icon_btn(v, "↓", "Следующее", false, v.on::<Telegram>(|t, act| t.step_search_result(-1, act))))
        .child(icon_btn(v, "×", "Закрыть поиск", false, v.on::<Telegram>(|t, act| t.toggle_in_chat_search(act))))
}

/// Floating pin strip overlaid at the top of the message viewport so late pins never displace
/// `telegram-thread-scroll` (`r[motion.widget-integrity]`) and never hide the peer's status line
/// in `main_header`. Clicking the preview jumps to the shown pin; `‹`/`›` step through multiple
/// pins and `×` unpins in place as sibling controls so their clicks never double-trigger a jump.
fn pin_bar(v: &View<'_>, model: &Model, pinned: &Message, can_unpin: bool, body: Family, ns: &str) -> El {
    let ink = v.ink;
    let accent = v.theme.accent_ink_on(v.theme.surface);
    let hidden_spoiler = pinned.entities.as_deref().unwrap_or_default().iter().any(|e| e["kind"] == "spoiler");
    let preview = if hidden_spoiler { "Спойлер".into() } else if pinned.text.is_empty() {
        pinned.attachment.clone().unwrap_or_else(|| "Вложение".into())
    } else { model::flatten_line_breaks(&pinned.text) };
    let id = pinned.id.clone();
    let total = model.pins.len().max(1);
    let shown = model.pin_index.min(total.saturating_sub(1)) + 1;
    let segments = total.clamp(1, 5);
    let active_seg = ((shown - 1) * segments) / total;
    let mut rail = col().w(3.0).h(26.0).gap(2.0).shrink_by(0.0);
    for idx in 0..segments {
        rail = rail.child(
            el().w(3.0)
                .grow(1.0)
                .radius(1.5)
                .fill(if idx == active_seg { accent } else { accent.alpha(0.26) }),
        );
    }
    let heading = if total > 1 {
        format!("Закреплённое сообщение · {shown}/{total}")
    } else {
        "Закреплённое сообщение".into()
    };
    let jump = col()
        .key(format!("{ns}telegram-pin-jump"))
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .justify_center()
        .gap(1.0)
        .label(format!("Закреплённое сообщение: {preview}"))
        .child(
            row()
                .w_full()
                .gap(4.0)
                .items_center()
                .child(el().size(10.0, 10.0).shrink_by(0.0).shape(pin_glyph(accent)))
                .child(
                    text(heading)
                        .font(TextStyle::new(10.5, 600.0).family(body))
                        .color(accent)
                        .single_line()
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        )
        .child(
            text(preview)
                .font(TextStyle::new(11.5, 400.0).family(body))
                .color(ink.alpha(0.84))
                .single_line()
                .truncate()
                .w_full()
                .min_w(0.0),
        )
        .on_press(v.on::<Telegram>(move |t, act| t.jump_to_message(id.clone(), act)));

    let bar_w = (v.frame.w - SIDEBAR_W - 20.0).max(160.0);
    let mut bar = row()
        .key(format!("{ns}telegram-pin-bar"))
        .absolute(10.0, 8.0)
        .w(bar_w)
        .h(42.0)
        .px(10.0)
        .gap(8.0)
        .radius(10.0)
        .items_center()
        .fill(nested_surface_fill(v))
        .border(1.0, ink.alpha(0.14))
        .border_layout()
        .child(rail)
        .child(jump);

    if total > 1 {
        bar = bar
            .child(
                el().key(format!("{ns}telegram-pin-prev"))
                    .size(24.0, 24.0)
                    .radius(7.0)
                    .shrink_by(0.0)
                    .items_center()
                    .justify_center()
                    .label("Предыдущее закреплённое сообщение")
                    .hover_fill(ink.alpha(0.10))
                    .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                    .child(el().size(10.0, 10.0).shape(chevron_left_glyph(ink.alpha(0.78))))
                    .on_press(v.on::<Telegram>(|t, act| t.step_pinned(-1, act))),
            )
            .child(
                el().key(format!("{ns}telegram-pin-next"))
                    .size(24.0, 24.0)
                    .radius(7.0)
                    .shrink_by(0.0)
                    .items_center()
                    .justify_center()
                    .label("Следующее закреплённое сообщение")
                    .hover_fill(ink.alpha(0.10))
                    .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                    .child(el().size(10.0, 10.0).shape(chevron_glyph(ink.alpha(0.78))))
                    .on_press(v.on::<Telegram>(|t, act| t.step_pinned(1, act))),
            );
    }
    if can_unpin {
        bar = bar.child(
            el().key(format!("{ns}telegram-pin-unpin"))
                .size(24.0, 24.0)
                .radius(7.0)
                .shrink_by(0.0)
                .items_center()
                .justify_center()
                .label("Открепить сообщение")
                .hover_fill(ink.alpha(0.10))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(el().size(10.0, 10.0).shape(cross_glyph(ink.alpha(0.74))))
                .on_press(v.on::<Telegram>(|t, act| t.unpin_shown(act))),
        );
    }
    bar
}

fn thread_view(
    v: &View<'_>,
    widget: &Telegram,
    model: &Model,
    chat_id: &str,
    body: Family,
    ink: Color,
    ns: &str,
) -> El {
    let live = ns.is_empty();
    let offset_cb = widget.thread_offset.clone();
    let auto_cb = widget.auto_load_older.clone();
    let eligible = live && v.open && v.progress >= 0.999 && widget.may_read(model);
    let read = widget.reads.scope(widget.view_request, eligible);
    let mut viewport = col()
        .key(format!("{ns}telegram-thread-scroll"))
        .instant_changes()
        .w_full()
        .h_full()
        .py(6.0)
        .scroll(rune::ScrollSpec { stick_bottom: !model.detached_history });
    if live {
        viewport = viewport.on_scroll_offset(move |at| {
            let (prev_y, _) = offset_cb.get();
            offset_cb.set((at.offset[1], at.max[1]));
            if at.max[1] > 160.0 && prev_y > 40.0 && at.offset[1] <= 40.0 {
                auto_cb.set(true);
            }
        });
    }

    if model.messages.is_empty() {
        if model.initial_history_failed && !model.loading_messages {
            return viewport.child(col().w_full().py(45.0).gap(8.0).items_center()
                .child(text("Не удалось загрузить историю").font(TextStyle::new(13.0, 400.0).family(body)).color(ink.alpha(0.65)))
                .child(action_pill("Повторить", ink.alpha(0.09), ink, body,
                    v.on::<Telegram>(|t, act| t.retry_initial_history(act))).key(format!("{ns}telegram-retry-history"))));
        }
        return viewport.child(
            el().w_full()
                .py(48.0)
                .items_center()
                .justify_center()
                .child(
                    text(if model.loading_messages { "Загрузка сообщений…" } else { "Сообщений пока нет" })
                        .font(TextStyle::new(13.0, 400.0).family(body))
                        .color(ink.alpha(0.52)),
                ),
        );
    }

    if model.has_more_older {
        let mut load_btn = row()
            .key(format!("{ns}telegram-load-older"))
            .w_full()
            .py(6.0)
            .items_center()
            .justify_center()
            .child(
                el().px(12.0)
                    .py(4.0)
                    .radius(999.0)
                    .fill(ink.alpha(0.08))
                    .hover_fill(ink.alpha(0.14))
                    .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                    .child(
                        text(if model.loading_older { "Загрузка…" } else { "Загрузить ранние" })
                            .font(TextStyle::new(11.0, 500.0).family(body))
                            .color(ink.alpha(0.75))
                            .single_line(),
                    ),
            );
        if live && !model.loading_older {
            load_btn = load_btn.on_press(v.on::<Telegram>(|t, act| t.load_older(act)));
        }
        viewport = viewport.child(load_btn);
    }

    let viewport = if live { read.viewport(viewport) } else { viewport };
    let can_export = model.find_chat(chat_id).is_some_and(|chat| !chat.protected);
    let last_read = model.find_chat(chat_id).and_then(|c| {
        c.last_read_inbox_id
            .as_deref()
            .and_then(|id| id.parse::<u64>().ok())
            .or((c.unread > 0).then_some(0))
    });
    let first = model.first_unread.clone();
    let show_sender = model.find_chat(chat_id).is_some_and(|c| c.kind != "private");
    let last_read_outbox = model.find_chat(chat_id).and_then(|c| c.last_read_outbox_id.clone());
    let is_saved = model.is_saved_chat(chat_id);
    let items: Rc<[ThreadItem]> = model.timeline_items(v.now).into();
    let count = items.len();
    let key_items = Rc::clone(&items);
    let highlighted = model.highlighted_msg.clone();
    let revealed = Rc::new(model.revealed_spoilers.clone());
    let downloading = Rc::new(model.downloading_ids.clone());
    // The one inline clip (voice note / video note) paints inside its own message row; the
    // inert underlay pane never duplicates it. The snapshot's hashed fields version the
    // virtual rows, so a loading or playing clip repaints while it runs and costs nothing
    // once paused (`r[shell.wake-schedule]`).
    let inline = if live { widget.inline_media.as_ref().map(InlineSnap::of) } else { None };
    let inline_version = inline.as_ref().map(InlineSnap::version);

    let visible_items = Rc::clone(&items);
    let scope = read.clone();
    let ns_key = ns.to_string();
    let ns_row = ns.to_string();
    let rows = col()
        .key(format!("{ns}telegram-thread-rows"))
        .w_full()
        .growth(rune::GrowthSpec::default())
        .instant_changes()
        .virtual_rows(
            count,
            56.0,
            move |_host: &unidtk_ui::Host, i| {
                let raw = key_items.get(i).map_or_else(String::new, ThreadItem::row_key);
                if ns_key.is_empty() { raw.into() } else { format!("{ns_key}{raw}").into() }
            },
            move |host: &unidtk_ui::Host, i| {
                let Some(view) = host.widget_view("telegram") else { return el() };
                let Some(item) = items.get(i) else { return el() };
                let body = family(&view.theme);
                let ink = view.ink;
                let row = match item {
                    ThreadItem::Day { label, .. } => return day_pill(label, body, ink),
                    ThreadItem::Album(group) => album_row(&view, group, can_export, &revealed, &scope, last_read,
                        is_saved || group.last().is_some_and(|msg| model::is_outgoing_read(&msg.id, last_read_outbox.as_deref())), body, ink, &ns_row),
                    ThreadItem::Message { msg, grouped_with_prev } => {
                        let is_hl = highlighted.as_deref() == Some(msg.id.as_str());
                        let reveal = revealed.contains(&msg.id);
                        let is_dl = msg.attachment_file_id.is_some_and(|fid| downloading.contains(&fid));
                        let read = is_saved || model::is_outgoing_read(&msg.id, last_read_outbox.as_deref());
                        let inline_row = inline.as_ref().filter(|s| s.msg_id == msg.id);
                        message_row(&view, msg, show_sender && !grouped_with_prev, *grouped_with_prev, is_hl, reveal, is_dl, read, can_export, inline_row, body, ink, &ns_row)
                    }
                };
                let group: &[Message] = match item {
                    ThreadItem::Album(group) => group,
                    ThreadItem::Message { msg, .. } => std::slice::from_ref(msg),
                    ThreadItem::Day { .. } => return row,
                };
                let row = if live {
                    if let ThreadItem::Message { msg, .. } = item {
                        scope.row(row, item.row_key(), msg.id.clone(), unread_id(msg, last_read))
                    } else { row }
                } else { row };
                if group.iter().any(|msg| first.as_deref() == Some(&msg.id)) {
                    let accent = view.accent_ink();
                    col().w_full().instant_changes()
                        .child(el().key(format!("{ns_row}telegram-first-unread")).w_full().py(4.0).items_center()
                            .justify_center().fill(accent.alpha(0.10))
                            .child(text("Непрочитанные сообщения").font(TextStyle::new(11.0, 600.0)
                                .family(body)).color(accent)))
                        .child(row)
                } else { row }
            },
        )
        .virtual_rows_version((widget.view_request, model.revision, read.version(), eligible, show_sender,
            can_export, last_read, highlighted_key(&model.highlighted_msg), live, inline_version));
    let rows = if live {
        read.rows(rows, move |i| visible_items.get(i).map_or_else(String::new, ThreadItem::row_key))
    } else {
        rows
    };
    viewport.child(rows)
}

fn highlighted_key(id: &Option<String>) -> String {
    id.clone().unwrap_or_default()
}

fn day_pill(label: &str, body: Family, ink: Color) -> El {
    row()
        .w_full()
        .py(6.0)
        .items_center()
        .justify_center()
        .child(
            el().px(10.0)
                .py(2.5)
                .radius(999.0)
                .fill(ink.alpha(0.08))
                .child(text(label.to_string()).font(TextStyle::new(10.5, 500.0).family(body)).color(ink.alpha(0.68)).single_line()),
        )
}

fn unread_id(msg: &Message, last_read: Option<u64>) -> Option<String> {
    (!msg.outgoing && last_read.is_some_and(|last| msg.id.parse::<u64>().is_ok_and(|id| id > last)))
        .then(|| msg.id.clone())
}

#[allow(clippy::too_many_arguments)]
fn album_row(v: &View<'_>, messages: &[Message], can_export: bool,
    revealed: &std::collections::HashSet<String>, scope: &crate::reads::ReadScope,
    last_read: Option<u64>, is_read: bool, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let outgoing = messages.first().is_some_and(|m| m.outgoing);
    let accent = v.accent_ink();
    let mut grid = col().max_w(348.0).padding(4.0).radius(12.0).gap(3.0)
        .fill(if outgoing { accent.alpha(0.16) } else { ink.alpha(0.07) });
    let mut line = row().gap(3.0);
    for (idx, msg) in messages.iter().enumerate() {
        let tile = media_tile(v, msg, 166.0, body, ink, ns);
        let tile = if live {
            scope.row(tile, msg.timeline_row_key(), msg.id.clone(), unread_id(msg, last_read))
        } else {
            tile
        };
        line = line.child(tile);
        if idx % 2 == 1 {
            grid = grid.child(line);
            line = row().gap(3.0);
        }
    }
    if messages.len() % 2 == 1 {
        grid = grid.child(line);
    }
    for cap in messages.iter().filter(|m| !m.text.is_empty()) {
        let mid = cap.id.clone();
        let caption = message_text(v, cap, revealed.contains(&cap.id), can_export, body, ink);
        grid = grid.child(
            el().px(5.0).py(2.0).child(caption).on_secondary_press_local(
                v.on_secondary::<Telegram>(move |t, pt, act| t.open_message_menu(&mid, pt, act))),
        );
    }
    if let Some(last) = messages.last() {
        grid = grid.child(message_footer(v, last, is_read, body, ink, ns));
    }
    if outgoing {
        row().w_full().px(12.0).py(3.0).child(spacer()).child(grid)
    } else {
        row().w_full().px(12.0).py(3.0).child(grid).child(spacer())
    }
}

fn media_tile(v: &View<'_>, msg: &Message, side: f32, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let mid = msg.id.clone();
    let menu_id = msg.id.clone();
    let preview_path = msg.attachment_path.as_deref().or(msg.thumbnail_path.as_deref());
    let cell = if let Some(p) = preview_path {
        if let Some(img) = v.image_file_fit(p, [side, side], rune::SurfaceFit::Fill) {
            if img.error().is_none() {
                el().key(format!("{ns}telegram-media:{}", msg.id))
                    .size(side, side)
                    .radius(8.0)
                    .pixels_fit(img.pixels(), rune::SurfaceFit::Fill)
            } else {
                media_placeholder(msg, side, body, ink, ns)
            }
        } else {
            media_placeholder(msg, side, body, ink, ns)
        }
    } else {
        media_placeholder(msg, side, body, ink, ns)
    };
    let mut cell = cell
        .on_press(v.on::<Telegram>(move |t, act| t.activate_media(mid.clone(), act)))
        .on_secondary_press_local(v.on_secondary::<Telegram>(
            move |t, pt, act| t.open_message_menu(&menu_id, pt, act)));
    if live {
        let media_track = format!("telegram-media:{}", msg.id);
        cell = cell.on_drawn_layout_tx(track_layout(v, media_track));
    }
    cell
}

fn media_placeholder(msg: &Message, side: f32, body: Family, ink: Color, ns: &str) -> El {
    let label = msg.attachment.clone().unwrap_or_else(|| "Медиа".into());
    el().key(format!("{ns}telegram-media:{}", msg.id))
        .size(side, side)
        .radius(8.0)
        .px(6.0)
        .fill(ink.alpha(0.09))
        .items_center()
        .justify_center()
        .child(text(label).font(TextStyle::new(11.0, 500.0).family(body)).color(ink.alpha(0.7)).wrap_anywhere())
}

#[allow(clippy::too_many_arguments)]
fn message_row(
    v: &View<'_>,
    message: &Message,
    show_sender: bool,
    grouped: bool,
    highlighted: bool,
    reveal_spoilers: bool,
    downloading: bool,
    is_read: bool,
    can_export: bool,
    inline: Option<&InlineSnap>,
    body: Family,
    ink: Color,
    ns: &str,
) -> El {
    let accent = v.accent_ink();
    let base_fill = if highlighted {
        accent.alpha(0.24)
    } else if message.outgoing {
        accent.alpha(0.14)
    } else {
        ink.alpha(0.075)
    };
    let mut bubble = col()
        .max_w(386.0)
        .px(10.0)
        .py(6.0)
        .radius(12.0)
        .gap(4.0)
        .fill(base_fill);
    if highlighted {
        bubble = bubble.border(1.0, accent.alpha(0.75)).border_layout();
    }

    if show_sender && !message.outgoing && !message.from.is_empty() {
        let sender_line = match &message.author_signature {
            Some(sig) => format!("{} · {sig}", message.from),
            None => message.from.clone(),
        };
        bubble = bubble.child(
            text(sender_line)
                .font(TextStyle::new(11.0, 600.0).family(body))
                .color(accent)
                .single_line()
                .truncate(),
        );
    }

    if let Some(fwd) = &message.forward_from {
        bubble = bubble.child(
            text(format!("↪ Переслано от {fwd}"))
                .font(TextStyle::new(10.5, 500.0).family(body))
                .color(accent.alpha(0.85))
                .single_line()
                .truncate(),
        );
    }

    if let Some(rid) = &message.reply_to_id {
        let jump_id = rid.clone();
        let sender = message.reply_to_sender.as_deref().unwrap_or("Ответ");
        let quote = message.reply_to_text.as_deref().unwrap_or("Перейти к сообщению");
        bubble = bubble.child(
            col().w_full()
                .min_h(32.0)
                .instant_changes()
                .pl(7.0)
                .pr(4.0)
                .py(2.0)
                .radius(4.0)
                .gap(1.0)
                .fill(ink.alpha(0.05))
                .border_sides([0.0, 0.0, 0.0, 2.0], accent.alpha(0.75))
                .hover_fill(ink.alpha(0.10))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text(sender.to_string()).font(TextStyle::new(10.5, 600.0).family(body)).color(accent).single_line().truncate())
                .child(text(quote.to_string()).font(TextStyle::new(10.5, 400.0).family(body)).color(ink.alpha(0.68)).single_line().truncate())
                .on_press(v.on::<Telegram>(move |t, act| t.jump_to_message(jump_id.clone(), act))),
        );
    }

    if message.attachment_kind.is_some() {
        bubble = bubble.child(attachment_block(v, message, downloading, can_export, body, ink, inline));
    }

    if !message.text.is_empty() {
        bubble = bubble.child(message_text(v, message, reveal_spoilers, can_export, body, ink));
    } else if message.attachment_kind.is_none() {
        bubble = bubble.child(
            text("(служебное сообщение)")
                .font(TextStyle::new(12.0, 400.0).family(body))
                .color(ink.alpha(0.55)),
        );
    }

    if !message.reactions.is_empty() {
        let mut rrow = row().gap(4.0).flex_wrap();
        for reaction in &message.reactions {
            rrow = rrow.child(reaction_chip(v, &message.id, reaction, body, ink));
        }
        bubble = bubble.child(rrow);
    }

    bubble = bubble.child(message_footer(v, message, is_read, body, ink, ns));

    let live = ns.is_empty();
    let msg_id = message.id.clone();
    let mut bubble = bubble
        .key(format!("{ns}telegram-message:{}", message.id))
        .on_secondary_press_local(v.on_secondary::<Telegram>(move |t, pt, act| {
            t.open_message_menu(&msg_id, pt, act);
        }));
    if live {
        let row_track = format!("telegram-message:{}", message.id);
        bubble = bubble.on_drawn_layout_tx(track_layout(v, row_track));
    }

    let mut stack = col().gap(3.0).child(bubble);
    if !message.reply_markup.is_empty() {
        stack = stack.child(inline_keyboard(v, &message.id, &message.reply_markup, body, ink));
    }

    let top_pad = if grouped { 1.5 } else { 5.0 };
    let line = row().w_full().px(12.0).pt(top_pad).pb(1.5);
    if message.outgoing {
        line.child(spacer()).child(stack)
    } else {
        line.child(stack).child(spacer())
    }
}

fn message_text(v: &View<'_>, message: &Message, reveal_spoilers: bool, can_export: bool, body: Family, ink: Color) -> El {
        let accent = v.accent_ink();
        let mut bubble = col().max_w(366.0).gap(4.0);
        let formatted = rich::format(
            &message.text,
            message.entities.as_deref(),
            ink,
            accent,
            TextStyle::new(13.0, 400.0).family(body),
            reveal_spoilers,
        );
        let has_spoiler = formatted.has_spoiler;
        let mut content = rune::rich(message.text.clone(), formatted.spans)
            .key(format!("telegram-text:{}", message.id))
            .selectable(can_export && message.can_save && (!has_spoiler || reveal_spoilers))
            .font(TextStyle::new(13.0, 400.0).family(body))
            .color(ink)
            .wrap_anywhere();
        if !formatted.strikes.is_empty() {
            content = content.strikes(formatted.strikes.iter().map(|(s, e)| (*s, *e, None::<Color>)));
        }
        if !has_spoiler || reveal_spoilers {
            for link in formatted.links {
                content = content.link(link);
            }
        }
        content = content.on_link(v.on_link::<Telegram>(|t, url, act| t.open_link(url, act)));
        bubble = bubble.child(content);
        if has_spoiler && !reveal_spoilers {
            let sid = message.id.clone();
            bubble = bubble.child(
                text("Показать спойлер")
                    .font(TextStyle::new(10.5, 500.0).family(body))
                    .color(accent.alpha(0.85))
                    .single_line()
                    .on_press(v.on::<Telegram>(move |t, act| {
                        let mut m = t.model.borrow_mut();
                        m.revealed_spoilers.insert(sid.clone());
                        m.revision += 1;
                        drop(m);
                        act.redraw();
                    })),
            );
        }
        bubble
}

/// A paint-only snapshot of the widget's one inline clip (voice note or video note),
/// extracted without holding a borrow of the widget across the row builders. The virtual
/// row version hashes these fields, so any visible change repaints just the affected row.
#[derive(Clone)]
struct InlineSnap {
    msg_id: String,
    is_video: bool,
    player: Option<rune::Player>,
    progress: f32,
    current: f64,
    duration: f64,
    playing: bool,
    loading: bool,
    muted: bool,
    speed_label: &'static str,
    error: Option<&'static str>,
}

impl InlineSnap {
    fn of(media: &crate::voice_player::InlineMedia) -> Self {
        let is_video = media.kind() == crate::voice_player::InlineKind::VideoNote;
        Self {
            msg_id: media.message_id().to_string(),
            is_video,
            player: if is_video { media.player().cloned() } else { None },
            progress: media.progress(),
            current: media.current_time(),
            duration: media.duration(),
            playing: media.is_playing(),
            loading: media.is_loading(),
            muted: media.is_muted(),
            speed_label: media.speed().label(),
            error: media.error_text(),
        }
    }

    /// Everything the row paints, in a hashable form for `virtual_rows_version`.
    fn version(&self) -> (String, bool, bool, bool, bool, &'static str, bool, u32, u64, u64) {
        (
            self.msg_id.clone(),
            self.is_video,
            self.playing,
            self.loading,
            self.muted,
            self.speed_label,
            self.error.is_some(),
            (self.progress.clamp(0.0, 1.0) * 200.0).round() as u32,
            self.current.max(0.0) as u64,
            self.duration.max(0.0) as u64,
        )
    }
}

/// A circular polyline starting at 12 o'clock and running clockwise, for progress rings.
fn ring_points(cx: f32, cy: f32, r: f32, segments: usize) -> Vec<[f32; 2]> {
    (0..=segments)
        .map(|i| {
            let angle = (i as f32 / segments as f32) * std::f32::consts::TAU
                - std::f32::consts::FRAC_PI_2;
            [cx + r * angle.cos(), cy + r * angle.sin()]
        })
        .collect()
}

fn media_dimensions(kind: &str, width: Option<i32>, height: Option<i32>) -> (f32, f32) {
    let max_w = if kind == "sticker" { 164.0 } else { 320.0 };
    match (width, height) {
        (Some(mw), Some(mh)) if mw > 0 && mh > 0 => {
            let scale = (max_w / mw as f32).min(240.0 / mh as f32).min(1.0);
            ((mw as f32 * scale).max(64.0), (mh as f32 * scale).max(64.0))
        }
        _ if kind == "sticker" => (148.0, 148.0),
        _ => (260.0, 172.0),
    }
}

fn attachment_block(v: &View<'_>, msg: &Message, downloading: bool, can_export: bool, body: Family, ink: Color, inline: Option<&InlineSnap>) -> El {
    let kind = msg.attachment_kind.as_deref().unwrap_or("document");
    // Voice notes and video notes render and play inline in their own row; both backend
    // spellings of the circle are normalized here (`r[theme.tokens-only]` for all paint).
    if model::is_voice(kind) {
        return voice_bubble(v, msg, downloading, can_export, body, ink, inline);
    }
    if model::is_video_note(kind) {
        return video_note_circle(v, msg, downloading, body, ink, inline);
    }
    let is_visual = matches!(kind, "photo" | "sticker" | "video" | "video_note" | "animation");
    if is_visual {
        // Reserve the TDLib dimensions before the first decoder or download callback.
        // The image, timeout and retry label share a keyed, fixed-size surface.
        let (w, h) = media_dimensions(kind, msg.attachment_width, msg.attachment_height);
        let mid = msg.id.clone();
        let mut surface = el().key(format!("telegram-media:{}", msg.id)).size(w, h)
            .instant_changes().radius(9.0).items_center().justify_center()
            .fill(ink.alpha(0.055))
            .on_press(v.on::<Telegram>(move |t, act| t.activate_media(mid.clone(), act)));
        // A video and a GIF draw their poster frame at the reserved size, so the row never jumps
        // when the file or its thumbnail lands and the play control appears over a real still.
        let candidates = if matches!(kind, "video" | "video_note" | "animation") {
            [msg.thumbnail_path.as_deref(), msg.attachment_path.as_deref()]
        } else {
            [msg.attachment_path.as_deref(), msg.thumbnail_path.as_deref()]
        };
        let painted = candidates
            .into_iter()
            .flatten()
            .find_map(|path| {
                v.image_file_fit(path, [w, h], rune::SurfaceFit::Fit)
                    .filter(|img| img.error().is_none())
            });
        if let Some(img) = painted.as_ref() {
            surface = surface.pixels_fit(img.pixels(), rune::SurfaceFit::Fit);
        }
        if painted.is_some() {
            let badge = match kind {
                "video" | "video_note" => Some("▶"),
                "animation" => Some("GIF"),
                _ => None,
            };
            if let Some(badge) = badge {
                surface = surface.child(
                    el().key(format!("telegram-play-badge:{}", msg.id)).size(38.0, 38.0).radius(19.0)
                        .items_center().justify_center()
                        .fill(v.theme.surface.alpha(0.72))
                        .child(text(badge).font(TextStyle::new(if badge == "GIF" { 9.5 } else { 13.0 }, 700.0).family(body))
                            .color(v.accent_ink()).single_line()),
                );
                if let Some(dur) = msg.attachment_duration.filter(|&d| d > 0) {
                    surface = surface.child(
                        el().absolute(w - 46.0, h - 22.0).h(17.0).px(5.0).radius(6.0)
                            .items_center().justify_center()
                            .fill(v.theme.surface.alpha(0.82))
                            .child(text(model::format_duration(dur))
                                .font(TextStyle::new(10.0, 600.0).family(body))
                                .color(ink.alpha(0.9)).single_line()),
                    );
                }
            }
        } else {
            let label = if downloading { "Загрузка…" } else if msg.attachment_path.is_some() {
                "Нет превью" } else if msg.attachment_file_id.is_some() { "↓ Загрузить" } else { "Недоступно" };
            surface = surface.child(text(label).font(TextStyle::new(11.0, 500.0).family(body))
                .color(ink.alpha(0.66)).single_line().truncate());
        }
        return surface;
    }

    let badge_glyph = match kind {
        "photo" => "🖼",
        "video" | "video_note" => "▶",
        "animation" => "GIF",
        "voice" => "🎤",
        "audio" => "♪",
        "sticker" => "☺",
        _ => "📄",
    };
    let primary = match (msg.attachment_performer.as_deref(), msg.attachment_title.as_deref()) {
        (Some(p), Some(t)) => format!("{p} — {t}"),
        (None, Some(t)) => t.to_string(),
        _ => msg.attachment.clone().unwrap_or_else(|| "Вложение".into()),
    };
    let mut meta_parts = Vec::new();
    if let Some(dur) = msg.attachment_duration.filter(|&d| d > 0) {
        meta_parts.push(model::format_duration(dur));
    }
    if let Some(sz) = msg.attachment_size.filter(|&s| s > 0) {
        meta_parts.push(model::format_bytes(sz));
    }
    meta_parts.push(if downloading {
        "загрузка…".into()
    } else if msg.attachment_path.is_some() {
        "открыть".into()
    } else {
        "скачать".into()
    });

    let mid = msg.id.clone();
    let local_reveal = msg.attachment_path.clone().filter(|_| can_export && msg.can_save);
    let mut card = row()
        .min_w(200.0)
        .max_w(350.0)
        .px(8.0)
        .py(6.0)
        .gap(8.0)
        .radius(9.0)
        .items_center()
        .fill(ink.alpha(0.06))
        .hover_fill(ink.alpha(0.11))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(
            el().size(34.0, 34.0)
                .radius(if kind == "video_note" || kind == "voice" { 17.0 } else { 9.0 })
                .items_center()
                .justify_center()
                .fill(v.accent_ink().alpha(0.20))
                .child(text(badge_glyph).font(TextStyle::new(if badge_glyph == "GIF" { 10.0 } else { 14.0 }, 700.0).family(body)).color(v.accent_ink())),
        )
        .child(
            col().grow(1.0).min_w(0.0).gap(1.0)
                .child(text(primary).font(TextStyle::new(12.0, 500.0).family(body)).color(ink).single_line().truncate())
                .child(text(meta_parts.join(" · ")).font(TextStyle::new(10.5, 400.0).family(body)).color(ink.alpha(0.58)).single_line().truncate()),
        )
        .on_press(v.on::<Telegram>(move |t, act| {
            t.activate_media(mid.clone(), act);
        }));

    if let Some(p) = local_reveal {
        card = card.child(
            el().size(24.0, 24.0)
                .radius(6.0)
                .items_center()
                .justify_center()
                .label("Показать в проводнике")
                .hover_fill(ink.alpha(0.14))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text("↗").font(TextStyle::new(12.0, 600.0).family(body)).color(ink.alpha(0.7)))
                .on_press(v.on::<Telegram>(move |t, act| t.reveal_local_file(p.clone(), act))),
        );
    }
    card
}

/// Inline voice message: a circular play button, an interactive waveform whose bars seek,
/// the elapsed/total time and a speed pill — all inside the bubble, never the modal player.
fn voice_bubble(
    v: &View<'_>,
    msg: &Message,
    downloading: bool,
    can_export: bool,
    body: Family,
    ink: Color,
    inline: Option<&InlineSnap>,
) -> El {
    let mid = msg.id.clone();
    let active = inline.filter(|s| s.msg_id == msg.id);
    let downloaded = msg.attachment_path.as_deref().is_some_and(|p| !p.is_empty());
    let bars = crate::voice_player::decode_waveform(
        msg.attachment_waveform.as_deref(),
        crate::voice_player::WAVE_BARS,
    );
    let progress = active.map_or(0.0, |s| s.progress);

    let glyph = match active {
        Some(s) if s.error.is_some() => "!",
        Some(s) if s.playing => "❚❚",
        Some(s) if s.loading => "…",
        Some(_) => "▶",
        None if downloading => "…",
        None if downloaded => "▶",
        None => "↓",
    };
    let play = el()
        .key(format!("telegram-voice-play:{}", msg.id))
        .size(34.0, 34.0)
        .radius(17.0)
        .shrink_by(0.0)
        .items_center()
        .justify_center()
        .label(if downloaded || active.is_some() {
            "Воспроизвести голосовое сообщение"
        } else {
            "Скачать голосовое сообщение"
        })
        .fill(v.theme.accent)
        .hover_fill(v.theme.accent.alpha(0.82))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(
            text(glyph)
                .font(TextStyle::new(if glyph == "❚❚" { 10.5 } else { 13.0 }, 700.0).family(body))
                .color(v.theme.on_accent)
                .single_line(),
        )
        .on_press(v.on::<Telegram>(move |t, act| t.toggle_inline_media(mid.clone(), act)));

    // The waveform is the seek control: each bar jumps to its own fraction of the clip.
    let total = bars.len().max(1);
    let mut wave = row()
        .key(format!("telegram-voice-wave:{}", msg.id))
        .w_full()
        .h(24.0)
        .gap(2.0)
        .items_center();
    for (index, amp) in bars.iter().enumerate() {
        let frac = (index as f32 + 0.5) / total as f32;
        let played = active.is_some() && frac <= progress;
        let bar_mid = msg.id.clone();
        wave = wave.child(
            el().key(format!("telegram-voice-bar:{}:{}", msg.id, index))
                .grow(1.0)
                .min_w(2.0)
                .h(4.0 + *amp * 18.0)
                .radius(1.5)
                .fill(if played { v.accent_ink() } else { ink.alpha(0.24) })
                .on_press(v.on::<Telegram>(move |t, act| {
                    t.seek_inline_voice(bar_mid.clone(), frac, act);
                })),
        );
    }

    let (time_label, time_color) = match active {
        Some(s) => match s.error {
            Some(err) => (err.to_string(), v.theme.status_error),
            None => (
                format!(
                    "{} / {}",
                    model::format_duration(s.current.max(0.0) as i32),
                    model::format_duration(s.duration.max(0.0) as i32)
                ),
                ink.alpha(0.66),
            ),
        },
        None if downloading => ("загрузка…".into(), ink.alpha(0.66)),
        None => (
            msg.attachment_duration
                .filter(|&d| d > 0)
                .map(model::format_duration)
                .unwrap_or_default(),
            ink.alpha(0.66),
        ),
    };
    let mut meta = row()
        .w_full()
        .gap(6.0)
        .items_center()
        .child(
            text(time_label)
                .font(TextStyle::new(10.5, 400.0).family(body))
                .color(time_color)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if active.is_some() || downloaded {
        let speed_mid = msg.id.clone();
        let label = active.map_or("1×", |s| s.speed_label);
        meta = meta.child(
            el().key(format!("telegram-voice-speed:{}", msg.id))
                .px(6.0)
                .py(2.0)
                .radius(6.0)
                .shrink_by(0.0)
                .items_center()
                .justify_center()
                .label("Скорость воспроизведения")
                .fill(ink.alpha(0.08))
                .hover_fill(ink.alpha(0.16))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(
                    text(label)
                        .font(TextStyle::new(10.0, 600.0).family(body))
                        .color(ink.alpha(0.78))
                        .single_line(),
                )
                .on_press(v.on::<Telegram>(move |t, act| {
                    t.cycle_inline_speed(speed_mid.clone(), act);
                })),
        );
    }
    if let Some(p) = msg.attachment_path.clone().filter(|_| can_export && msg.can_save) {
        meta = meta.child(
            el().size(24.0, 24.0)
                .radius(6.0)
                .shrink_by(0.0)
                .items_center()
                .justify_center()
                .label("Показать в проводнике")
                .hover_fill(ink.alpha(0.14))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text("↗").font(TextStyle::new(12.0, 600.0).family(body)).color(ink.alpha(0.7)))
                .on_press(v.on::<Telegram>(move |t, act| t.reveal_local_file(p.clone(), act))),
        );
    }

    row()
        .key(format!("telegram-voice:{}", msg.id))
        .min_w(228.0)
        .max_w(320.0)
        .px(9.0)
        .py(7.0)
        .gap(9.0)
        .radius(12.0)
        .items_center()
        .fill(ink.alpha(0.06))
        .child(play)
        .child(col().grow(1.0).min_w(0.0).gap(4.0).child(wave).child(meta))
}

/// Inline circular video note ("кружок"): a 188 pt circle that plays the clip inside the
/// row itself, with a progress ring along the perimeter and compact overlay controls.
fn video_note_circle(
    v: &View<'_>,
    msg: &Message,
    downloading: bool,
    body: Family,
    ink: Color,
    inline: Option<&InlineSnap>,
) -> El {
    const SIDE: f32 = 188.0;
    let mid = msg.id.clone();
    let active = inline.filter(|s| s.msg_id == msg.id);
    let downloaded = msg.attachment_path.as_deref().is_some_and(|p| !p.is_empty());
    let mut surface = el()
        .key(format!("telegram-media:{}", msg.id))
        .size(SIDE, SIDE)
        .radius(SIDE / 2.0)
        .instant_changes()
        .items_center()
        .justify_center()
        .fill(ink.alpha(0.055))
        .on_press(v.on::<Telegram>(move |t, act| t.toggle_inline_media(mid.clone(), act)));

    if let Some(media) = active {
        // The clip itself, clipped to the circular frame.
        if let Some(player) = &media.player {
            surface = surface.child(
                el().size(SIDE, SIDE)
                    .radius(SIDE / 2.0)
                    .clip_rounded(SIDE / 2.0)
                    .video(player, rune::SurfaceFit::Fill),
            );
        }
        // Progress ring along the perimeter: a dim track plus the played arc trimmed to
        // the clip's progress, the same zero-allocation Shape pattern the mp3 card uses.
        let points = ring_points(SIDE / 2.0, SIDE / 2.0, SIDE / 2.0 - 2.5, 72);
        surface = surface
            .child(
                el().absolute(0.0, 0.0).size(SIDE, SIDE).shape(
                    rune::Shape::new().stroke_with(
                        points.clone(),
                        true,
                        3.0,
                        rune::LineCap::Round,
                        ink.alpha(0.20),
                    ),
                ),
            )
            .child(
                el().absolute(0.0, 0.0).size(SIDE, SIDE).shape(
                    rune::Shape::new()
                        .stroke_with(points, false, 3.0, rune::LineCap::Round, v.accent_ink())
                        .trimmed(0.0, media.progress),
                ),
            );
        if let Some(err) = media.error {
            surface = surface.child(
                el().px(20.0)
                    .py(8.0)
                    .radius(10.0)
                    .fill(v.theme.surface.alpha(0.85))
                    .child(
                        text(err)
                            .font(TextStyle::new(10.5, 500.0).family(body))
                            .color(v.theme.status_error)
                            .wrap(),
                    ),
            );
        } else if media.loading || !media.playing {
            let glyph = if media.loading { "…" } else { "▶" };
            surface = surface.child(
                el().key(format!("telegram-circle-badge:{}", msg.id))
                    .size(46.0, 46.0)
                    .radius(23.0)
                    .items_center()
                    .justify_center()
                    .fill(v.theme.surface.alpha(0.75))
                    .child(
                        text(glyph)
                            .font(TextStyle::new(15.0, 700.0).family(body))
                            .color(v.accent_ink())
                            .single_line(),
                    ),
            );
        }
        // Controls sit in a compact centered pill bar right below the circle so they never get
        // clipped by the circular mask or poke out of the curved bottom corners.
        let mut controls = row()
            .w(SIDE)
            .h(26.0)
            .gap(6.0)
            .items_center()
            .justify_center();
        let speed_mid = msg.id.clone();
        controls = controls.child(
            el().key(format!("telegram-circle-speed:{}", msg.id))
                .px(7.0)
                .py(3.0)
                .radius(7.0)
                .shrink_by(0.0)
                .items_center()
                .justify_center()
                .label("Скорость воспроизведения")
                .fill(ink.alpha(0.08))
                .hover_fill(ink.alpha(0.16))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(
                    text(media.speed_label)
                        .font(TextStyle::new(10.0, 600.0).family(body))
                        .color(ink.alpha(0.85))
                        .single_line(),
                )
                .on_press(v.on::<Telegram>(move |t, act| {
                    t.cycle_inline_speed(speed_mid.clone(), act);
                })),
        );
        controls = controls.child(
            el().px(7.0)
                .py(3.0)
                .radius(7.0)
                .shrink_by(0.0)
                .items_center()
                .justify_center()
                .fill(ink.alpha(0.06))
                .child(
                    text(format!(
                        "{} / {}",
                        model::format_duration(media.current.max(0.0) as i32),
                        model::format_duration(media.duration.max(0.0) as i32)
                    ))
                    .font(TextStyle::new(10.0, 600.0).family(body))
                    .color(ink.alpha(0.78))
                    .single_line(),
                ),
        );
        let mute_mid = msg.id.clone();
        controls = controls.child(
            el().key(format!("telegram-circle-mute:{}", msg.id))
                .size(26.0, 26.0)
                .radius(13.0)
                .shrink_by(0.0)
                .items_center()
                .justify_center()
                .label(if media.muted { "Включить звук" } else { "Выключить звук" })
                .fill(ink.alpha(0.08))
                .hover_fill(ink.alpha(0.16))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(
                    text(if media.muted { "🔇" } else { "🔊" })
                        .font(TextStyle::new(11.0, 500.0).family(body))
                        .color(ink)
                        .single_line(),
                )
                .on_press(v.on::<Telegram>(move |t, act| {
                    t.toggle_inline_mute(mute_mid.clone(), act);
                })),
        );
        return col().items_center().gap(6.0).child(surface).child(controls);
    }

    // Idle circle: the circular poster frame (from TDLib's JPEG thumbnail) with a centered
    // play/download pill and duration badge; never hand the `.mp4` attachment to the still
    // image decoder.
    let painted = msg
        .thumbnail_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .and_then(|path| {
            v.image_file_fit(path, [SIDE, SIDE], rune::SurfaceFit::Fill)
                .filter(|img| img.error().is_none())
        });
    if let Some(img) = painted.as_ref() {
        surface = surface.pixels_fit(img.pixels(), rune::SurfaceFit::Fill);
    }
    let (glyph, label) = if downloading {
        ("…", "Загрузка…")
    } else if downloaded || painted.is_some() {
        ("▶", "Воспроизвести кружок")
    } else if msg.attachment_file_id.is_some() {
        ("↓", "Скачать кружок")
    } else {
        ("!", "Недоступно")
    };
    let badge = el()
        .key(format!("telegram-play-badge:{}", msg.id))
        .size(40.0, 40.0)
        .radius(20.0)
        .items_center()
        .justify_center()
        .fill(v.theme.surface.alpha(0.76))
        .child(
            text(glyph)
                .font(TextStyle::new(13.5, 700.0).family(body))
                .color(v.accent_ink())
                .single_line(),
        );
    if downloaded || painted.is_some() {
        surface = surface.child(badge);
        if let Some(dur) = msg.attachment_duration.filter(|&d| d > 0) {
            surface = surface.child(
                el().absolute(0.0, SIDE - 28.0)
                    .w(SIDE)
                    .items_center()
                    .justify_center()
                    .child(
                        el().px(6.0)
                            .py(2.0)
                            .radius(6.0)
                            .fill(v.theme.surface.alpha(0.82))
                            .child(
                                text(model::format_duration(dur))
                                    .font(TextStyle::new(10.0, 600.0).family(body))
                                    .color(ink.alpha(0.9))
                                    .single_line(),
                            ),
                    ),
            );
        }
    } else {
        surface = surface.child(
            col().items_center().gap(6.0).child(badge).child(
                el().px(8.0)
                    .py(2.0)
                    .radius(6.0)
                    .fill(v.theme.surface.alpha(0.76))
                    .child(
                        text(label)
                            .font(TextStyle::new(10.5, 500.0).family(body))
                            .color(ink.alpha(0.86))
                            .single_line(),
                    ),
            ),
        );
    }
    surface
}

fn message_footer(v: &View<'_>, msg: &Message, is_read: bool, body: Family, ink: Color, ns: &str) -> El {
    let mut foot = row().gap(5.0).items_center().child(spacer());
    if let Some(views) = msg.views {
        foot = foot.child(
            text(format!("{} просм.", model::format_views(views)))
                .font(TextStyle::new(9.5, 400.0).family(body))
                .color(ink.alpha(0.45))
                .single_line(),
        );
    }
    if msg.pinned {
        foot = foot.child(text("📌").font(TextStyle::new(9.0, 400.0).family(body)).color(ink.alpha(0.45)).single_line());
    }
    if msg.is_edited {
        foot = foot.child(text("ред.").font(TextStyle::new(9.5, 400.0).family(body)).color(ink.alpha(0.46)).single_line());
    }
    foot = foot.child(
        text(model::format_message_time(&msg.time))
            .font(TextStyle::new(9.8, 400.0).family(body))
            .color(ink.alpha(0.5))
            .single_line(),
    );
    if msg.outgoing {
        if msg.can_retry && msg.sending_state.as_deref() == Some("failed") {
            let id = msg.id.clone();
            foot = foot.child(text("Повторить").key(format!("{ns}telegram-retry:{}", msg.id))
                .font(TextStyle::new(10.5, 600.0).family(body)).color(v.theme.status_error).single_line()
                .on_press(v.on::<Telegram>(move |t, act| t.retry_failed(id.clone(), act))));
        }
        let (tick, color) = match msg.sending_state.as_deref() {
            Some("pending") => ("◷", ink.alpha(0.5)),
            Some("failed") => ("!", v.theme.status_error),
            _ if is_read => ("✓✓", v.accent_ink()),
            _ => ("✓", ink.alpha(0.58)),
        };
        foot = foot.child(text(tick).font(TextStyle::new(10.0, 600.0).family(body)).color(color).single_line());
    }
    foot
}

fn reaction_chip(v: &View<'_>, message_id: &str, reaction: &Reaction, body: Family, ink: Color) -> El {
    let image = reaction.path.as_deref().and_then(|path| v.image_file(path, 16.0))
        .filter(|img| img.error().is_none());
    let label = if image.is_some() { reaction.count.to_string() } else {
        format!("{} {}", reaction.emoji.as_deref().filter(|s| !s.is_empty()).unwrap_or("✳"), reaction.count)
    };
    let mid = message_id.to_string();
    let item = reaction.clone();
    let mut chip = row().gap(3.0).items_center().h(21.0).px(6.5);
    if let Some(img) = image {
        chip = chip.child(el().size(15.0, 15.0).pixels_fit(img.pixels(), rune::SurfaceFit::Fit));
    }
    let accent = v.accent_ink();
    chip.py(2.0)
        .radius(8.0)
        .fill(if reaction.chosen { accent.alpha(0.20) } else { ink.alpha(0.08) })
        .hover_fill(if reaction.chosen { accent.alpha(0.28) } else { ink.alpha(0.14) })
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(
            text(label)
                .font(TextStyle::new(10.5, 500.0).family(body))
                .color(if reaction.chosen { accent } else { ink.alpha(0.78) })
                .single_line(),
        )
        .on_press(v.on::<Telegram>(move |t, act| t.toggle_reaction(mid.clone(), item.clone(), act)))
}

fn inline_keyboard(v: &View<'_>, message_id: &str, rows: &[Vec<InlineButton>], body: Family, ink: Color) -> El {
    let mut box_el = col().max_w(386.0).gap(3.0);
    for btn_row in rows {
        let mut r = row().w_full().gap(3.0);
        for btn in btn_row {
            let label = if btn.url.is_some() { format!("{} ↗", btn.text) } else { btn.text.clone() };
            let url = btn.url.clone();
            let data = btn.callback_data.clone();
            let mid = message_id.to_string();
            r = r.child(
                el().grow(1.0)
                    .min_w(0.0)
                    .h(29.0)
                    .px(8.0)
                    .radius(8.0)
                    .items_center()
                    .justify_center()
                    .fill(ink.alpha(0.09))
                    .hover_fill(ink.alpha(0.16))
                    .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                    .child(text(label).font(TextStyle::new(11.5, 500.0).family(body)).color(ink.alpha(0.9)).single_line().truncate())
                    .on_press(v.on::<Telegram>(move |t, act| {
                        if let Some(u) = &url {
                            t.open_link(u, act);
                        } else if let Some(d) = &data {
                            t.press_callback_button(mid.clone(), d.clone(), act);
                        }
                    })),
            );
        }
        box_el = box_el.child(r);
    }
    box_el
}

fn mention_popup(v: &View<'_>, members: &[Member], frame: Placement, pose: MorphPose, body: Family, ink: Color) -> El {
    let mut list = col()
        .key("telegram-mention-popup")
        .instant_changes()
        .w(frame.w)
        .h(frame.h)
        .px(10.0)
        .py(4.0)
        .gap(2.0)
        .radius(9.0)
        .fill(popup_surface_fill(v))
        .border(1.0, ink.alpha(0.12))
        .border_layout()
        .on_press(|_: &mut unidtk_ui::Host| {});
    for member in members.iter().take(5) {
        let pick = member.clone();
        let sub = if member.username.is_empty() { String::new() } else { format!("@{}", member.username) };
        list = list.child(
            row().w_full().h(28.0).px(8.0).gap(8.0).radius(7.0).items_center()
                .hover_fill(ink.alpha(0.09)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text(member.name.clone()).font(TextStyle::new(12.0, 500.0).family(body)).color(ink).single_line().truncate())
                .child(text(sub).font(TextStyle::new(11.0, 400.0).family(body)).color(ink.alpha(0.5)).single_line().truncate())
                .on_press(v.on::<Telegram>(move |t, act| t.insert_mention(pick.clone(), act))),
        );
    }
    unidtk_ui::surface::clip_el_surface(
        "telegram-mention-clip",
        frame,
        pose,
        v.theme,
        &unidtk_ui::widget::SurfaceSpec::popup(v.theme.surface_wash(v.tint), 9.0).with_layer_depth(1),
        list,
    )
}

fn composer(v: &View<'_>, widget: &Telegram, model: &Model, chat_id: &str, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let mut wrap = col()
        .key(format!("{ns}telegram-composer-wrap"))
        .instant_changes()
        .w_full()
        .gap(5.0)
        .px(10.0)
        .py(8.0);
    if live {
        wrap = wrap.on_drawn_layout_tx(track_key(v, "telegram-composer-wrap"));
    }
    if let Some(editing) = &model.editing {
        let val = model.message(editing).map(|m| m.text.clone()).unwrap_or_default();
        wrap = wrap.child(
            composer_chip(v, "Редактирование", &val, body, ink, v.on::<Telegram>(|t, act| {
                t.cancel_edit(act);
            }))
            .key(format!("{ns}telegram-chip-edit")),
        );
    } else if let Some(reply) = &model.reply_to {
        let val = model.reply_quote.as_ref().map(|(text, _)| text.clone()).or_else(|| model.message(reply).map(|m| if m.text.is_empty() { "(вложение)".into() } else { m.text.clone() })).unwrap_or_default();
        wrap = wrap.child(
            composer_chip(v, if model.reply_quote.is_some() { "Цитата" } else { "Ответ" }, &val, body, ink, v.on::<Telegram>(|t, act| {
                let mut m = t.model.borrow_mut();
                m.reply_to = None;
                m.reply_quote = None;
                drop(m);
                act.redraw();
            }))
            .key(format!("{ns}telegram-chip-reply")),
        );
    }
    let editing = model.editing.is_some();
    let attachment = (!editing).then_some(model.pending_attachment.as_ref()).flatten();
    if let Some(path) = attachment {
        wrap = wrap.child(
            composer_chip(v, "Файл", &model::file_name_of(path), body, ink, v.on::<Telegram>(|t, act| {
                t.model.borrow_mut().pending_attachment = None;
                act.redraw();
            }))
            .key(format!("{ns}telegram-chip-file")),
        );
    }

    let placeholder = if editing {
        "Изменить сообщение…"
    } else if attachment.is_some() {
        "Подпись к файлу…"
    } else if model.is_saved_chat(chat_id) {
        "Написать в Избранное…"
    } else {
        "Сообщение… (Shift+Enter — перенос)"
    };
    let mut field = rune::text_input(&widget.draft, TextStyle::new(13.0, 400.0).family(body))
        .key(format!("{ns}telegram-composer"))
        .wrap_anywhere()
        .placeholder(placeholder, ink.alpha(0.42))
        .color(ink)
        .caret(ink, ink.alpha(0.24))
        .w_full()
        .min_w(0.0);
    if live {
        field = field
            .on_edit(v.edit(|t: &mut Telegram| &mut t.draft))
            .on_input_change(v.on::<Telegram>(|t, act| {
                let val = t.draft.text.clone();
                t.on_draft_changed(&val, act);
            }))
            .on_input_key(v.on_input_key::<Telegram>(|t, ev, act| t.on_composer_key(ev, act)));
    }
    // `El::max_lines` is a no-op on `text_input`; `auto_grow` caps the composer at 5 lines and
    // scrolls internally while keeping the caret visible inside the clipped box.
    let field = rune::auto_grow(field, 1, 5).w_full().min_w(0.0);

    // The attach mark is a vector cross centred in its own 34×34 box — matching the single-line
    // composer height and the send button so all three centres sit on one horizontal axis.
    let attach = el()
        .key(format!("{ns}telegram-attach-btn"))
        .size(34.0, 34.0)
        .radius(17.0)
        .shrink_by(0.0)
        .items_center()
        .justify_center()
        .label("Прикрепить файл")
        .fill(if attachment.is_some() { v.accent_ink().alpha(0.18) } else { Color::TRANSPARENT })
        .hover_fill(if attachment.is_some() { v.accent_ink().alpha(0.24) } else { ink.alpha(0.10) })
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(if widget.picking_file {
            text("…").font(TextStyle::new(13.0, 600.0).family(body)).color(v.accent_ink()).single_line()
        } else {
            el().key(format!("{ns}telegram-attach-glyph")).size(14.0, 14.0)
                .shape(plus_glyph(if attachment.is_some() { v.accent_ink() } else { ink.alpha(0.84) }))
        })
        .on_press(v.on::<Telegram>(|t, act| t.pick_attachment(act)));

    let can_send = !widget.sending && (!widget.draft.text.trim().is_empty() || attachment.is_some());
    let mut send_btn = el()
        .key(format!("{ns}telegram-send-btn"))
        .size(34.0, 34.0)
        .radius(17.0)
        .shrink_by(0.0)
        .items_center()
        .justify_center()
        .label(if model.editing.is_some() { "Сохранить" } else { "Отправить" })
        .fill(if can_send { v.theme.accent } else { ink.alpha(0.12) });
    send_btn = send_btn.child(if widget.sending {
        text("…").font(TextStyle::new(14.0, 600.0).family(body))
            .color(if can_send { v.theme.on_accent } else { ink.alpha(0.42) })
    } else if model.editing.is_some() {
        text("✓").font(TextStyle::new(14.5, 600.0).family(body))
            .color(if can_send { v.theme.on_accent } else { ink.alpha(0.42) })
    } else {
        el().key(format!("{ns}telegram-send-glyph")).size(13.5, 13.5)
            .shape(send_glyph(if can_send { v.theme.on_accent } else { ink.alpha(0.42) }))
    });
    send_btn = send_btn.on_press(v.on::<Telegram>(|t, act| t.send(act)));

    // One row, bottom-aligned: a growing multi-line draft pushes the field up while the two
    // round buttons stay on its last line, as Telegram draws them. A hidden button takes no
    // slot, so the row does not keep a phantom gap in edit mode.
    let mut line = row().key(format!("{ns}telegram-composer-row")).w_full().gap(7.0).items_end();
    if !editing && model.can_post != Some(false) {
        line = line.child(attach);
    }
    line = line
        .child(
            el().key(format!("{ns}telegram-composer-box"))
                .grow(1.0).min_w(0.0).min_h(34.0).px(10.0).py(6.0).radius(12.0)
                .border(1.0, ink.alpha(0.15)).border_layout().fill(ink.alpha(0.05))
                // `:focus-within`: the box lights while the field inside holds the keyboard.
                .focus_within_ring(1.0, -1.0, v.accent_ink().alpha(0.75))
                .items_center()
                .clip_rounded(12.0)
                .child(field),
        )
        .child(send_btn);
    wrap.child(line)
}

fn composer_chip(
    v: &View<'_>,
    label: &str,
    value: &str,
    body: Family,
    ink: Color,
    on_clear: impl Fn(&mut unidtk_ui::Host, &mut Tx) + 'static,
) -> El {
    let flat = model::flatten_line_breaks(value);
    let accent = v.accent_ink();
    row()
        .w_full()
        .gap(6.0)
        .items_center()
        .px(8.0)
        .py(4.0)
        .radius(8.0)
        .fill(accent.alpha(0.10))
        .border_sides([0.0, 0.0, 0.0, 2.0], accent)
        .child(
            col().grow(1.0).min_w(0.0).gap(1.0)
                .child(text(label.to_string()).font(TextStyle::new(10.5, 600.0).family(body)).color(accent).single_line())
                .child(text(flat).font(TextStyle::new(11.0, 400.0).family(body)).color(ink.alpha(0.72)).single_line().truncate()),
        )
        .child(text("×").font(TextStyle::new(14.0, 500.0).family(body)).color(ink.alpha(0.6)))
        .on_press(on_clear)
}

fn account_popover(v: &View<'_>, model: &Model, frame: Placement, pose: MorphPose, body: Family, ink: Color) -> El {
    let pop_accent = v.theme.accent_ink_on(v.theme.surface);
    let mut box_el = col()
        .key("telegram-accounts-popover")
        .instant_changes()
        .w(frame.w)
        .h(frame.h)
        .padding(6.0)
        .gap(2.0)
        .radius(11.0)
        .fill(popup_surface_fill(v))
        .border(1.0, ink.alpha(0.15))
        .border_layout();
    for acc in &model.accounts {
        let id = acc.id.clone();
        let active = acc.is_active;
        let sub = acc.username.as_deref().map(|u| format!("@{u}")).or_else(|| acc.phone.clone()).unwrap_or_default();
        box_el = box_el.child(
            row().w_full().h(40.0).px(8.0).gap(8.0).radius(8.0).items_center()
                .fill(if active { pop_accent.alpha(0.14) } else { Color::TRANSPARENT })
                .hover_fill(ink.alpha(0.09))
                .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(
                    col().grow(1.0).min_w(0.0).gap(1.0)
                        .child(text(acc.name.clone()).font(TextStyle::new(12.5, 600.0).family(body)).color(ink).single_line().truncate())
                        .child(text(sub).font(TextStyle::new(10.5, 400.0).family(body)).color(ink.alpha(0.55)).single_line().truncate()),
                )
                .child(text(if active { "✓" } else { "" }).font(TextStyle::new(12.0, 700.0).family(body)).color(pop_accent))
                .on_press(v.on::<Telegram>(move |t, act| {
                    if !active {
                        t.switch_account(id.clone(), act);
                    } else {
                        t.dismiss_accounts(act);
                    }
                })),
        );
    }
    let mut add = menu_item(
        v,
        "+ Добавить аккаунт",
        pop_accent,
        ink,
        v.on::<Telegram>(|t, act| t.add_account(act)),
    );
    add = add.h(32.0);
    box_el = box_el.child(rule_h(ink)).child(add);
    unidtk_ui::surface::clip_el_surface(
        "telegram-accounts-clip",
        frame,
        pose,
        v.theme,
        &unidtk_ui::widget::SurfaceSpec::popup(v.theme.surface_wash(v.tint), 11.0).with_layer_depth(1),
        v.swallow(box_el),
    )
}

fn chat_context_menu(v: &View<'_>, _widget: &Telegram, chat_id: &str, model: &Model, frame: Placement, pose: MorphPose, _body: Family, ink: Color) -> El {
    let Some(chat) = model.find_chat(chat_id) else { return el() };
    let pinned = chat.favorite;
    let muted = chat.muted;
    let archived = model.is_chat_archived(chat_id);
    let unread = chat.unread > 0 || chat.is_marked_unread;
    let title = model.display_chat_title(chat).to_string();
    let cid = chat_id.to_string();
    let menu_frame = frame;

    let mut menu = col()
        .key("telegram-chat-menu")
        .instant_changes()
        .keeps_text_selection()
        .w(frame.w)
        .h(frame.h)
        .padding(6.0)
        .gap(2.0)
        .radius(11.0);
    if !v.theme.uses_glass_shader() {
        menu = menu.fill(v.theme.surface.alpha(v.theme.surface_opacity));
    }
    let menu = menu
        .border(1.0, ink.alpha(0.15))
        .border_layout()
        .child(menu_item(v, if pinned { "Открепить чат" } else { "Закрепить чат" }, ink, ink, {
            let cid = cid.clone();
            v.on::<Telegram>(move |t, act| t.toggle_chat_pin(cid.clone(), !pinned, act))
        }))
        .child(menu_item(v, if muted { "Включить звук" } else { "Без звука" }, ink, ink, {
            let cid = cid.clone();
            v.on::<Telegram>(move |t, act| t.toggle_chat_mute(cid.clone(), !muted, act))
        }))
        .child(menu_item(v, if unread { "Пометить прочитанным" } else { "Пометить непрочитанным" }, ink, ink, {
            let cid = cid.clone();
            v.on::<Telegram>(move |t, act| t.toggle_chat_unread(cid.clone(), !unread, act))
        }))
        .child(menu_item(v, if archived { "Убрать из архива" } else { "В архив" }, ink, ink, {
            let cid = cid.clone();
            v.on::<Telegram>(move |t, act| t.toggle_chat_archive(cid.clone(), !archived, act))
        }))
        .child(rule_h(ink))
        .child(menu_item(v, "Очистить историю", v.theme.status_error, ink, {
            v.on::<Telegram>(move |t, act| {
                let confirm = ConfirmAction::ClearHistory { chat_id: cid.clone(), title: title.clone() };
                t.dismiss_chat_menu(act);
                {
                    let mut m = t.model.borrow_mut();
                    m.confirm = Some(confirm.clone());
                }
                t.last_confirm = Some(confirm);
                let target = CONFIRM_RECT;
                let origin = unidtk_ui::surface::project_origin(menu_frame, target);
                act.open_popup("tg-confirm", target, origin, 9.0, 12.0);
                act.redraw();
            })
        }));
    let spec = unidtk_ui::widget::SurfaceSpec::popup(v.theme.surface_wash(v.tint), 11.0).with_layer_depth(1);
    unidtk_ui::surface::clip_el_surface("telegram-chat-menu-clip", frame, pose, v.theme, &spec, v.swallow(menu))
}

fn message_menu(v: &View<'_>, widget: &Telegram, id: &str, model: &Model, frame: Placement, pose: MorphPose, body: Family, ink: Color) -> El {
    let Some(message) = model.message(id) else { return el() };
    let rights = &widget.interaction;
    let copy = widget.can_copy_message(model, message);
    let selected = copy && widget.menu_anchor.selected_for(id).is_some();
    let reply = rights.may(id, "can_be_replied") && model.can_post != Some(false);
    let quote = reply && selected && widget.quote_for(model, id).is_some();
    let forward = rights.may(id, "can_be_forwarded");
    let edit = rights.may(id, "can_be_edited") && message.outgoing && !message.text.is_empty()
        && message.attachment_kind.is_none() && model.can_edit_existing != Some(false);
    let pin = rights.may(id, "can_be_pinned");
    let self_delete = rights.may(id, "can_be_deleted_only_for_self");
    let all_delete = rights.may(id, "can_be_deleted_for_all_users");
    let retry = message.outgoing && message.can_retry && message.sending_state.as_deref() == Some("failed");
    let checking = rights.checking;
    let pop_accent = v.theme.accent_ink_on(v.theme.surface);
    let menu_frame = frame;
    let mut reactions = row().gap(4.0).px(4.0).py(4.0);
    for emoji in QUICK_REACTIONS {
        let chosen = message.reactions.iter().any(|r| r.emoji.as_deref() == Some(emoji) && r.chosen);
        let id_c = id.to_string();
        let em = emoji.to_string();
        reactions = reactions.child(
            el().size(30.0, 30.0).radius(8.0).items_center().justify_center()
                .fill(if chosen { pop_accent.alpha(0.20) } else { Color::TRANSPARENT })
                .hover_fill(ink.alpha(0.11)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text(emoji).font(TextStyle::new(15.5, 400.0).family(body)))
                .on_press(v.on::<Telegram>(move |t, act| t.react_emoji(id_c.clone(), em.clone(), chosen, act))),
        );
    }

    let mut menu = col()
        .key("telegram-message-menu")
        .instant_changes()
        .keeps_text_selection()
        .w(frame.w)
        .h(frame.h)
        .padding(6.0)
        .gap(2.0)
        .radius(12.0);
    if !v.theme.uses_glass_shader() {
        menu = menu.fill(v.theme.surface.alpha(v.theme.surface_opacity));
    }
    menu = menu
        .border(1.0, ink.alpha(0.15))
        .border_layout()
        .child(reactions)
        .child(rule_h(ink));
    if retry {
        let id = id.to_owned();
        menu = menu.child(menu_item(v, "Повторить отправку", pop_accent, ink,
            v.on::<Telegram>(move |t, act| t.retry_failed(id.clone(), act))).key("telegram-message-retry"));
    }
    if reply {
        let id = id.to_string();
        menu = menu.child(menu_item(v, if quote { "Цитировать выделенное" } else { "Ответить" }, ink, ink,
            v.on::<Telegram>(move |t, act| t.reply(id.clone(), act))).key("telegram-message-reply"));
    }
    if copy {
        let id = id.to_string();
        menu = menu.child(menu_item(v, if selected { "Копировать выделенное" } else { "Копировать текст" }, ink, ink,
            v.on::<Telegram>(move |t, act| t.copy_message(&id, act))).key("telegram-message-copy"));
    }
    if checking {
        menu = menu.child(row().h(28.0).px(9.0).items_center().child(
            text("Загрузка действий…").font(TextStyle::new(11.5, 400.0).family(body)).color(ink.alpha(0.55))));
    }
    if forward {
        let id = id.to_string();
        menu = menu.child(menu_item(v, "Переслать", ink, ink,
            v.on::<Telegram>(move |t, act| {
                t.dismiss_message_menu(act);
                {
                    let mut m = t.model.borrow_mut();
                    m.forward_for = Some(id.clone());
                }
                t.last_forward = Some(id.clone());
                t.forward_search.replace_text("");
                let target = FORWARD_RECT;
                let origin = unidtk_ui::surface::project_origin(menu_frame, target);
                act.open_popup("tg-forward", target, origin, 9.0, 12.0);
                act.tx.focus("telegram-forward-search", false);
                act.redraw();
            })).key("telegram-message-forward"));
    }
    if pin {
        let unpin = message.pinned || model.is_pinned(id);
        let id = id.to_string();
        menu = menu.child(menu_item(v, if unpin { "Открепить" } else { "Закрепить" }, ink, ink,
            v.on::<Telegram>(move |t, act| t.pin_message(id.clone(), unpin, act))).key("telegram-message-pin"));
    }
    if edit {
        let id = id.to_string();
        menu = menu.child(menu_item(v, "Изменить", ink, ink,
            v.on::<Telegram>(move |t, act| t.edit_message(id.clone(), act))).key("telegram-message-edit"));
    }
    if self_delete || all_delete { menu = menu.child(rule_h(ink)); }
    if self_delete {
        let id = id.to_string();
        menu = menu.child(menu_item(v, "Удалить для меня", v.theme.status_error, ink,
            v.on::<Telegram>(move |t, act| t.confirm_delete(id.clone(), false, act))).key("telegram-delete-self"));
    }
    if all_delete {
        let id = id.to_string();
        let label = if model.open_chat.as_deref().is_some_and(|c| model.is_saved_chat(c))
            { "Удалить" } else { "Удалить для всех" };
        menu = menu.child(menu_item(v, label, v.theme.status_error, ink,
            v.on::<Telegram>(move |t, act| t.confirm_delete(id.clone(), true, act))).key("telegram-delete-everyone"));
    }
    let spec = unidtk_ui::widget::SurfaceSpec::popup(v.theme.surface_wash(v.tint), 12.0).with_layer_depth(1);
    unidtk_ui::surface::clip_el_surface("telegram-message-menu-clip", frame, pose, v.theme, &spec, v.swallow(menu))
}

fn forward_picker(v: &View<'_>, widget: &Telegram, message_id: &str, model: &Model, frame: Placement, pose: MorphPose, body: Family, ink: Color) -> El {
    let q = widget.forward_search.text.trim().to_lowercase();
    let search = rune::text_input(&widget.forward_search, TextStyle::new(12.0, 400.0).family(body))
        .key("telegram-forward-search")
        .on_edit(v.edit(|t: &mut Telegram| &mut t.forward_search))
        .single_line()
        .placeholder("Поиск получателя…", ink.alpha(0.45))
        .color(ink)
        .caret(ink, ink.alpha(0.22))
        .w_full()
        .min_w(0.0);

    let list_h = (frame.h - 20.0 - 28.0 - 29.0 - 14.0).max(80.0);
    let mut list = col().w_full().gap(2.0).h(list_h).scroll(rune::ScrollSpec { stick_bottom: false });
    let mut count = 0;
    let mut recipients = std::collections::HashSet::new();
    for chat in model.chats.iter().chain(model.archived_chats.iter()).chain(model.server_chats.iter())
        .chain(model.folder_chats.values().flatten()).filter(|c| recipients.insert(c.id.as_str())).filter(|c| {
        q.is_empty()
            || c.title.to_lowercase().contains(&q)
            || model.display_chat_title(c).to_lowercase().contains(&q)
    }) {
        let saved = model.is_saved_chat(&chat.id);
        let msg_id = message_id.to_string();
        let to_id = chat.id.clone();
        let label = model.display_chat_title(chat).to_string();
        list = list.child(
            row().w_full().min_h(34.0).px(8.0).py(4.0).gap(8.0).radius(8.0).items_center()
                .hover_fill(ink.alpha(0.08)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(avatar_el(v, chat, 26.0, false, saved))
                .child(text(label).font(TextStyle::new(12.5, 500.0).family(body)).color(ink).single_line().truncate().grow(1.0).min_w(0.0))
                .on_press(v.on::<Telegram>(move |t, act| t.confirm_forward(msg_id.clone(), to_id.clone(), act))),
        );
        count += 1;
    }
    if count == 0 {
        list = list.child(
            el().w_full().py(18.0).items_center().justify_center()
                .child(text("Чаты не найдены").font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.55))),
        );
    }
    let mut picker = col().key("telegram-forward-picker")
        .instant_changes()
        .w(frame.w)
        .h(frame.h)
        .padding(10.0)
        .gap(7.0)
        .radius(12.0);
    if !v.theme.uses_glass_shader() {
        picker = picker.fill(v.theme.surface.alpha(v.theme.surface_opacity));
    }
    let content = v.swallow(
        picker
            .border(1.0, ink.alpha(0.15))
            .border_layout()
            .child(
                row().w_full().items_center().justify_between()
                    .child(text("Переслать в чат").font(TextStyle::new(13.0, 600.0).family(body)).color(ink))
                    .child(icon_btn(v, "×", "Отмена", false, v.on::<Telegram>(|t, act| t.dismiss_forward(act)))),
            )
            .child(el().w_full().h(29.0).px(8.0).radius(8.0).border(1.0, ink.alpha(0.14)).border_layout().items_center().child(search))
            .child(list),
    );
    let spec = unidtk_ui::widget::SurfaceSpec::popup(v.theme.surface_wash(v.tint), 12.0).with_layer_depth(1);
    unidtk_ui::surface::clip_el_surface("telegram-forward-clip", frame, pose, v.theme, &spec, content)
}

fn confirm_dialog(v: &View<'_>, confirm: &ConfirmAction, frame: Placement, pose: MorphPose, body: Family, ink: Color) -> El {
    let (heading, detail, ok_label) = match confirm {
        ConfirmAction::Delete { revoke, .. } => (
            if *revoke { "Удалить для всех?" } else { "Удалить для себя?" },
            if *revoke { "Сообщение исчезнет у всех участников. Отменить это нельзя.".into() }
            else { "Сообщение исчезнет только у вас. Отменить это нельзя.".into() },
            "Удалить",
        ),
        ConfirmAction::Forward { title, .. } => (
            "Переслать сообщение?",
            format!("Получатель: «{title}»."),
            "Переслать",
        ),
        ConfirmAction::ClearHistory { title, .. } => (
            "Очистить историю?",
            format!("Сообщения в чате «{title}» будут удалены у вас."),
            "Очистить",
        ),
        ConfirmAction::Logout => (
            "Выйти из аккаунта?",
            "Текущая сессия Telegram будет завершена.".into(),
            "Выйти",
        ),
    };
    let action_color = if matches!(confirm, ConfirmAction::Forward { .. }) { v.theme.accent } else { v.theme.status_error };
    let action_fg = readable_on(action_color, v.theme.on_accent);
    let mut confirm_btn = action_pill(ok_label, action_color, action_fg, body, v.on::<Telegram>(|t, act| {
        t.execute_confirm(act);
    }));
    if contrast_ratio(v.theme.surface, action_color) < 1.35 {
        confirm_btn = confirm_btn.border(1.0, ink.alpha(0.18)).border_layout();
    }
    let mut card = col().instant_changes().w(frame.w).h(frame.h).padding(14.0).gap(10.0).radius(12.0);
    if !v.theme.uses_glass_shader() {
        card = card.fill(v.theme.surface.alpha(v.theme.surface_opacity));
    }
    let card = card
        .border(1.0, ink.alpha(0.16)).border_layout()
        .child(text(heading).font(TextStyle::new(14.0, 600.0).family(body)).color(ink))
        .child(text(detail).font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.72)).wrap())
        .child(
            row().w_full().gap(8.0).justify_end()
                .child(action_pill("Отмена", ink.alpha(0.09), ink, body, v.on::<Telegram>(|t, act| t.dismiss_confirm(act))))
                .child(confirm_btn),
        );
    let spec = unidtk_ui::widget::SurfaceSpec::popup(v.theme.surface_wash(v.tint), 12.0).with_layer_depth(1);
    v.swallow(
        el().key("telegram-confirm").absolute(0.0, 0.0)
            .size(v.frame.w, v.frame.h)
            .fill(Color::BLACK.alpha(0.45 * pose.opacity.clamp(0.0, 1.0)))
            .child(unidtk_ui::surface::clip_el_surface("telegram-confirm-clip", frame, pose, v.theme, &spec, v.swallow(card))),
    )
}

fn lightbox_overlay(v: &View<'_>, lb: &Lightbox, export: bool, frame: Placement, pose: MorphPose, body: Family, ink: Color) -> El {
    let open_p = lb.path.clone();
    let reveal_p = lb.path.clone();
    let media = if let Some(img) = v.image_file(&lb.path, 560.0) {
        if img.error().is_none() {
            el().w(v.frame.w - 80.0)
                .h(v.frame.h - 124.0)
                .radius(10.0)
                .pixels_fit(img.pixels(), rune::SurfaceFit::Fit)
        } else {
            text("Не удалось отобразить изображение").font(TextStyle::new(13.0, 400.0).family(body)).color(ink)
        }
    } else {
        text("Загрузка…").font(TextStyle::new(13.0, 400.0).family(body)).color(ink)
    };
    let mut inner = col()
        .w(frame.w)
        .h(frame.h)
        .padding(16.0)
        .gap(10.0)
        .items_center()
        .justify_center()
        .child(
            {
                let mut controls = row().w_full().gap(8.0).items_center().justify_end();
                if export {
                    controls = controls
                        .child(action_pill("Открыть", Color::WHITE.alpha(0.14), Color::WHITE, body, v.on::<Telegram>(move |t, act| t.open_local_file(open_p.clone(), act))))
                        .child(action_pill("В проводнике", Color::WHITE.alpha(0.14), Color::WHITE, body, v.on::<Telegram>(move |t, act| t.reveal_local_file(reveal_p.clone(), act))));
                }
                controls
            }.child(action_pill("Закрыть", Color::WHITE.alpha(0.18), Color::WHITE, body, v.on::<Telegram>(|t, act| t.dismiss_lightbox(act)))),
        )
        .child(media);
    if !lb.caption.is_empty() {
        inner = inner.child(
            text(model::flatten_line_breaks(&lb.caption))
                .font(TextStyle::new(12.0, 400.0).family(body))
                .color(Color::WHITE.alpha(0.9))
                .single_line()
                .truncate(),
        );
    }
    let surface = el().key("telegram-lightbox")
        .w(frame.w)
        .h(frame.h)
        .fill(Color::BLACK.alpha(0.84))
        .child(inner)
        .on_press(v.on::<Telegram>(|t, act| t.dismiss_lightbox(act)));
    unidtk_ui::surface::clip_el("telegram-lightbox-clip", frame, pose, surface)
}

fn auth_screen(v: &View<'_>, widget: &Telegram, model: &Model, body: Family, ink: Color) -> El {
    let (title, placeholder, show_extra) = match model.auth_state.as_str() {
        "WaitPhoneNumber" | "waitPhoneNumber" => ("Вход по номеру", "+7 999 000 00 00", false),
        "WaitCode" | "waitCode" => ("Код подтверждения", "Код из Telegram", false),
        "WaitPassword" | "waitPassword" => ("Облачный пароль (2FA)", "Пароль", false),
        "WaitEmailAddress" | "waitEmailAddress" => ("Электронная почта", "name@example.com", false),
        "WaitEmailCode" | "waitEmailCode" => ("Код из письма", "Код", false),
        "WaitRegistration" | "waitRegistration" => ("Регистрация", "Имя", true),
        _ => ("Настройка Telegram", "Укажите API ID и Hash в настройках", false),
    };
    let mut card = col()
        .w(340.0)
        .padding(18.0)
        .gap(10.0)
        .radius(14.0)
        .fill(ink.alpha(0.04))
        .border(1.0, ink.alpha(0.12))
        .border_layout()
        .child(text(title).font(TextStyle::new(16.0, 600.0).family(body)).color(ink))
        .child(text(model.auth_hint.clone()).font(TextStyle::new(11.5, 400.0).family(body)).color(ink.alpha(0.6)).wrap());

    if let Some(err) = &model.error {
        card = card.child(text(err.clone()).font(TextStyle::new(11.5, 500.0).family(body)).color(v.theme.status_error).wrap());
    }
    if model.auth_state != "WaitTdlibParameters" {
        let input = rune::text_input(&widget.auth_input, TextStyle::new(13.0, 400.0).family(body))
            .key("telegram-auth-input")
            .on_edit(v.edit(|t: &mut Telegram| &mut t.auth_input))
            .on_input_key(v.on_input_key::<Telegram>(|t, ev, act| {
                if ev.key == Key::Enter {
                    t.submit_auth(act);
                    return true;
                }
                false
            }))
            .single_line()
            .placeholder(placeholder, ink.alpha(0.45))
            .color(ink)
            .caret(ink, ink.alpha(0.24))
            .w_full();
        card = card.child(input_box(input, ink));
        if show_extra {
            let last = rune::text_input(&widget.auth_extra, TextStyle::new(13.0, 400.0).family(body))
                .on_edit(v.edit(|t: &mut Telegram| &mut t.auth_extra))
                .single_line()
                .placeholder("Фамилия (необязательно)", ink.alpha(0.45))
                .color(ink)
                .caret(ink, ink.alpha(0.24))
                .w_full();
            card = card.child(input_box(last, ink));
        }
        card = card.child(action_pill(
            if widget.auth_busy { "Отправка…" } else { "Продолжить" },
            v.theme.accent,
            v.theme.on_accent,
            body,
            v.on::<Telegram>(|t, act| t.submit_auth(act)),
        ));
    }
    card = card
        .child(action_pill(
            "Открыть настройки API / прокси",
            ink.alpha(0.08),
            ink,
            body,
            v.on::<Telegram>(|t, act| t.open_settings(act)),
        ).key("telegram-auth-settings-btn").on_drawn_layout_tx(track_key(v, "telegram-auth-settings-btn")));

    col().w_full().h_full()
        .child(row().w_full().h(44.0).px(12.0).items_center().justify_end().child(
            icon_btn(v, "—", "Свернуть", false, v.on::<Telegram>(|_t, act| act.close())),
        ))
        .child(el().w_full().grow(1.0).items_center().justify_center().child(card))
}

fn settings_view(v: &View<'_>, widget: &Telegram, model: &Model, body: Family, ink: Color, ns: &str) -> El {
    let live = ns.is_empty();
    let offset = widget.settings_offset.clone();
    let mut pane = col()
        .key(format!("{ns}telegram-settings"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(14.0)
        .gap(12.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    if live {
        pane = pane.on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])));
    }

    let status_line = format!(
        "{} · сеть: {} · чатов: {}",
        model.account.as_deref().unwrap_or("—"),
        if model.connection.is_empty() { "—" } else { model.connection.as_str() },
        model.chats.len()
    );
    pane = pane.child(
        col().gap(3.0)
            .child(text("Состояние").font(TextStyle::new(11.0, 600.0).family(body)).color(ink.alpha(0.55)))
            .child(text(status_line).font(TextStyle::new(12.5, 500.0).family(body)).color(ink)),
    );

    let api_hash_hint = if model.api_hash_configured {
        "Сохранён (оставьте пустым, чтобы не менять)"
    } else {
        "32-значный API Hash"
    };
    pane = pane
        .child(labeled_input(v, "API ID", &widget.cfg_api_id, |t| &mut t.cfg_api_id, "12345678", body, ink))
        .child(labeled_input(v, "API Hash", &widget.cfg_api_hash, |t| &mut t.cfg_api_hash, api_hash_hint, body, ink))
        .child(labeled_input(v, "Путь к tdjson.dll", &widget.cfg_tdjson, |t| &mut t.cfg_tdjson, "авто", body, ink));

    let accent = v.accent_ink();
    let mut proxy_row = row().gap(5.0).flex_wrap();
    for kind in ProxyKind::ALL {
        let active = model.proxy_kind == kind;
        proxy_row = proxy_row.child(action_pill(
            kind.label(),
            if active { accent.alpha(0.20) } else { ink.alpha(0.07) },
            if active { accent } else { ink.alpha(0.8) },
            body,
            v.on::<Telegram>(move |t, act| {
                t.model.borrow_mut().proxy_kind = kind;
                act.redraw();
            }),
        ));
    }
    pane = pane.child(
        col().gap(5.0)
            .child(text("Прокси").font(TextStyle::new(11.0, 600.0).family(body)).color(ink.alpha(0.55)))
            .child(proxy_row),
    );
    if matches!(model.proxy_kind, ProxyKind::Socks5 | ProxyKind::Http) {
        pane = pane.child(
            row().w_full().gap(8.0)
                .child(el().grow(2.0).min_w(0.0).child(labeled_input(v, "Хост", &widget.cfg_proxy_host, |t| &mut t.cfg_proxy_host, "127.0.0.1", body, ink)))
                .child(el().grow(1.0).min_w(0.0).child(labeled_input(v, "Порт", &widget.cfg_proxy_port, |t| &mut t.cfg_proxy_port, "1080", body, ink))),
        );
    }

    let mut save_btn = action_pill("Сохранить", v.theme.accent, v.theme.on_accent, body, v.on::<Telegram>(|t, act| t.save_settings(act)));
    if contrast_ratio(v.theme.surface_wash(v.tint), v.theme.accent) < 1.35 {
        save_btn = save_btn.border(1.0, ink.alpha(0.18)).border_layout();
    }
    pane = pane.child(
        row().gap(8.0).flex_wrap()
            .child(save_btn)
            .child(action_pill("Перезапустить клиент", ink.alpha(0.09), ink, body, v.on::<Telegram>(|t, act| t.restart_client(act))))
            .child({
                let mut logout = action_pill("Выйти из аккаунта", v.theme.status_error.alpha(0.16), v.theme.status_error, body, v.on::<Telegram>(|t, act| {
                    let confirm = ConfirmAction::Logout;
                    t.model.borrow_mut().confirm = Some(confirm.clone());
                    t.last_confirm = Some(confirm);
                    let target = CONFIRM_RECT;
                    let origin = t.menu_anchor.local_rect_or("telegram-logout-btn", Placement { x: MAIN_RECT.x + 40.0, y: 240.0, w: 150.0, h: 32.0 });
                    let origin = unidtk_ui::surface::project_origin(origin, target);
                    act.open_popup("tg-confirm", target, origin, 9.0, 12.0);
                    act.redraw();
                })).key(format!("{ns}telegram-logout-btn"));
                if live {
                    logout = logout.on_drawn_layout_tx(track_key(v, "telegram-logout-btn"));
                }
                logout
            }),
    );

    pane = pane.child(rule_h(ink));
    let cache_text = match model.storage {
        Some(st) => format!(
            "Медиакеш: {} ({} файлов) · база аккаунта: {}",
            model::format_bytes(st.files_size),
            st.file_count,
            model::format_bytes(st.database_size),
        ),
        None => "Откройте чат или подождите запуска Telegram для подсчёта кеша.".into(),
    };
    pane.child(
        col().gap(6.0)
            .child(text("Хранилище TDLib").font(TextStyle::new(11.0, 600.0).family(body)).color(ink.alpha(0.55)))
            .child(text(cache_text).font(TextStyle::new(12.0, 400.0).family(body)).color(ink.alpha(0.8)).wrap())
            .child(action_pill(
                if model.optimizing_storage { "Очистка…" } else { "Очистить старый медиакеш (>256 МБ)" },
                ink.alpha(0.09),
                ink,
                body,
                v.on::<Telegram>(|t, act| t.optimize_storage(act)),
            )),
    )
}

fn labeled_input(
    v: &View<'_>,
    label: &str,
    state: &TextEdit,
    accessor: fn(&mut Telegram) -> &mut TextEdit,
    placeholder: &str,
    body: Family,
    ink: Color,
) -> El {
    let field = rune::text_input(state, TextStyle::new(12.0, 400.0).family(body))
        .on_edit(v.edit(accessor))
        .single_line()
        .placeholder(placeholder, ink.alpha(0.4))
        .color(ink)
        .caret(ink, ink.alpha(0.22))
        .w_full()
        .min_w(0.0);
    col().w_full().gap(3.0)
        .child(text(label.to_string()).font(TextStyle::new(11.0, 600.0).family(body)).color(ink.alpha(0.55)).single_line())
        .child(input_box(field, ink))
}

fn input_box(child: El, ink: Color) -> El {
    el().w_full()
        .h(32.0)
        .px(9.0)
        .radius(8.0)
        .border(1.0, ink.alpha(0.14))
        .border_layout()
        .fill(ink.alpha(0.04))
        .items_center()
        .child(child)
}

fn status_banner(connection: &str, theme: &Theme, ink: Color) -> Option<(&'static str, Color)> {
    match connection {
        "" | "ready" | "sleeping" => None,
        "starting" => Some(("Запуск Telegram…", ink.alpha(0.7))),
        "connecting" => Some(("Подключение…", theme.status_warn)),
        "connecting_to_proxy" => Some(("Подключение через прокси…", theme.status_warn)),
        "updating" => Some(("Обновление…", theme.status_warn)),
        "waiting_for_network" => Some(("Нет сети", theme.status_warn)),
        _ => Some(("Подключение…", theme.status_warn)),
    }
}

fn banner(v: &View<'_>, word: &str, color: Color, dismissible: bool, body: Family) -> El {
    let mut r = row()
        .key("telegram-banner")
        .w_full()
        .px(12.0)
        .py(5.0)
        .gap(6.0)
        .items_center()
        .fill(color.alpha(0.11))
        .child(el().size(6.0, 6.0).radius(3.0).fill(color))
        .child(
            text(word.to_string())
                .font(TextStyle::new(11.5, 500.0).family(body))
                .color(color)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
    if dismissible {
        r = r.child(
            el().size(20.0, 20.0).radius(6.0).items_center().justify_center()
                .hover_fill(color.alpha(0.18)).hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
                .child(text("×").font(TextStyle::new(13.0, 600.0).family(body)).color(color))
                .on_press(v.on::<Telegram>(|t, act| {
                    t.model.borrow_mut().error = None;
                    act.redraw();
                })),
        );
    }
    r
}

fn icon_btn(
    v: &View<'_>,
    glyph: &str,
    label: &str,
    active: bool,
    on_press: impl Fn(&mut unidtk_ui::Host, &mut Tx) + 'static,
) -> El {
    let wide = glyph.chars().count() > 1;
    let accent = v.accent_ink();
    let mut b = el()
        .h(28.0)
        .radius(8.0)
        .items_center()
        .justify_center()
        .label(label.to_string())
        .fill(if active { accent.alpha(0.18) } else { Color::TRANSPARENT })
        .hover_fill(if active { accent.alpha(0.24) } else { v.ink.alpha(0.10) })
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(
            text(glyph.to_string())
                .font(TextStyle::new(if wide { 11.0 } else { 15.0 }, 500.0).family(family(v.theme)))
                .color(if active { accent } else { v.ink.alpha(0.84) })
                .single_line(),
        )
        .on_press(on_press);
    b = if wide { b.px(8.0) } else { b.w(28.0) };
    b
}

fn action_pill(
    label: &str,
    bg: Color,
    fg: Color,
    body: Family,
    on_press: impl Fn(&mut unidtk_ui::Host, &mut Tx) + 'static,
) -> El {
    el().px(11.0)
        .py(6.0)
        .radius(8.0)
        .fill(bg)
        .hover_fill(bg.alpha((bg.a + 0.08).min(1.0)))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(text(label.to_string()).font(TextStyle::new(11.5, 500.0).family(body)).color(fg).single_line())
        .on_press(on_press)
}

fn menu_item(
    v: &View<'_>,
    label: &str,
    fg: Color,
    ink: Color,
    on_press: impl Fn(&mut unidtk_ui::Host, &mut Tx) + 'static,
) -> El {
    row()
        .w_full()
        .h(28.0)
        .px(9.0)
        .keeps_text_selection()
        .radius(7.0)
        .items_center()
        .hover_fill(ink.alpha(0.09))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(text(label.to_string()).font(TextStyle::new(12.2, 400.0).family(family(v.theme))).color(fg).single_line())
        .on_press(on_press)
}
