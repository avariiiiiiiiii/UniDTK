//! Native Rune UI rendering for the Explorer full-canvas overlay.
//!
//! Uses `virtual_rows` for both List and Grid layouts (#136), cached disk thumbnails (#137),
//! explicit error states with retry (#134), and schema v5 theme tokens (`r[theme.tokens-only]`).

use std::rc::Rc;

use rune::el::{col, el, row, text, Align, El};
use rune::{Color, Family, Key, ScrollSpec, SurfaceFit, TextStyle};
use unidtk_ui::surface::{Clip, Pose as MorphPose};
use unidtk_ui::theme::{contrast_ratio, Theme};
use unidtk_ui::widget::{Placement, View};

use crate::icons;
use crate::model::{
    breadcrumbs, format_bytes, plural_items, CtxAction, DriveInfo, FileItem, Model, PickerMode,
    SearchHit, SortColumn, Tab, ThumbState, ViewMode, MY_PC,
};
use crate::tabs;
use crate::{Explorer, PrevPane};

pub const SIDEBAR_W: f32 = 204.0;
pub const PREVIEW_W: f32 = 252.0;
pub const LIST_ROW_H: f32 = 34.0;
pub const GRID_ROW_H: f32 = 118.0;
pub const GRID_CELL_W: f32 = 104.0;
pub const GRID_GAP: f32 = 6.0;
pub const SEARCH_ROW_H: f32 = 46.0;
pub const TAB_BAR_H: f32 = 38.0;
pub const TOOLBAR_H: f32 = 44.0;
pub const STATUS_H: f32 = 28.0;
pub const PICKER_BAR_H: f32 = 52.0;

fn body_family(theme: &Theme) -> Family {
    Theme::family(theme.font_body)
}

fn display_family(theme: &Theme) -> Family {
    Theme::family(theme.font_display)
}

fn mono_family(theme: &Theme) -> Family {
    Theme::family(theme.font_mono)
}

fn body_style(theme: &Theme, size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).family(body_family(theme)).lh_normal()
}

fn display_style(theme: &Theme, size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).family(display_family(theme)).lh_normal()
}

fn mono_style(theme: &Theme, size: f32) -> TextStyle {
    TextStyle::new(size, 400.0).family(mono_family(theme)).lh(size * 1.35)
}

pub fn grid_columns(viewport_w: f32) -> usize {
    let usable = (viewport_w - 20.0).max(GRID_CELL_W);
    ((usable + GRID_GAP) / (GRID_CELL_W + GRID_GAP)).floor().max(2.0) as usize
}

/// Cell width that fills the whole content area (the old WebView grid used
/// `repeat(auto-fill, minmax(104px, 1fr))`): no empty column is left on the right.
pub fn grid_cell_width(viewport_w: f32, cols: usize) -> f32 {
    let cols = cols.max(1) as f32;
    let usable = (viewport_w - 20.0).max(GRID_CELL_W * cols + GRID_GAP * (cols - 1.0));
    ((usable - GRID_GAP * (cols - 1.0)) / cols).max(80.0)
}

pub fn render_overlay(widget: &Explorer, v: &View<'_>) -> El {
    let theme = v.theme;
    widget.last_canvas.set(v.canvas);
    widget.last_radius.set(theme.radius_card.min(16.0));
    let (w, h) = (v.frame.w, v.frame.h);
    let m = widget.model.borrow();
    let show_preview = m.show_preview && w >= 720.0;
    let pane = tabs::pane_rect(w, h, show_preview, m.picker.is_some());
    let (main_w, body_h) = (pane.w, pane.h);
    widget.last_pane.set(Some(pane));
    widget.last_viewport.set((main_w, body_h));

    let radius = theme.radius_surface;
    // The host wraps this overlay in `surface::clip_el_surface`, which already paints the live
    // refracting glass backdrop for shader themes (`r[shell.one-morph]`): the shell itself then
    // paints no opaque slab, only the crisp hairline and the rounded clip. Other themes fill
    // with the theme's `surface_opacity` token (`r[theme.tokens-only]`).
    let glass = theme.uses_glass_shader();
    let border = theme.bg_elevated.alpha(theme.border_opacity.max(0.14));
    let sep = theme.bg_elevated.alpha(0.1);

    let tab_bar = render_tab_bar(v, &m, w, sep);
    let toolbar = render_toolbar(widget, v, &m, w, sep);
    let sidebar = render_sidebar(widget, v, &m, body_h, sep);
    let (pane_frame, pane_state) = pane_morph(v, pane);
    let pane_running = matches!(v.morph(tabs::PANE_KEY), Some((_, pose)) if !(pose.done && pose.open));
    // `clip_el_unfold` preserves `surface.a` and `underlay_scrim` scales by it, so the theme's
    // surface opacity yields a translucent unfold sheet and a gentle dissolve scrim that never
    // flashes opaque (`r[motion.clip-morph]`, `r[theme.tokens-only]`).
    let pane_surface = v.panel_surface_color_alpha();
    let center = render_center(widget, v, &m, main_w, body_h, sep, PaneSrc::Live);

    // The pane is the one part a press unfolds (`r[shell.one-morph]`): it keeps its slot in
    // the body row and is drawn clipped by the morph's clip from the trigger that opened it.
    // While the unfold runs, the previous folder view stays drawn underneath an inert dissolve
    // scrim so old tiles soften smoothly instead of colliding with the moving clip edge; once
    // settled, the snapshot is dropped.
    let mut mid = row().w(w).h(body_h).child(sidebar);
    if pane_running {
        mid = mid.child(
            el().w(main_w).h(body_h).inert()
                .child(render_center(widget, v, &m, main_w, body_h, sep, PaneSrc::Underlay))
                .child(unidtk_ui::surface::underlay_scrim(
                    Placement { x: 0.0, y: 0.0, w: main_w, h: body_h },
                    pane_state,
                    pane_surface,
                )),
        );
    } else {
        widget.prev_pane.borrow_mut().take();
        mid = mid.child(el().w(main_w).h(body_h));
    }
    if show_preview {
        mid = mid.child(render_preview(widget, v, &m, body_h, sep));
    }
    let bottom = if let Some(ref picker) = m.picker {
        render_picker_bar(v, &m, picker, w, sep)
    } else {
        render_status_bar(v, &m, w, sep)
    };

    let mut shell = col()
        .key("explorer-shell")
        .size(w, h)
        .radius(radius)
        .border(1.0, border)
        .border_layout()
        .clip_rounded(radius)
        .on_drawn_layout_tx(track_root(v));

    if !glass {
        shell = shell.fill(v.panel_surface_color_alpha());
        if theme.glass_grain > 0.0 {
            shell = v.tile_grain(shell, (w, h), theme.glass_grain * 0.35);
        }
    }

    shell
        .child(tab_bar)
        .child(toolbar)
        .child(mid)
        .child(bottom)
        .child(unidtk_ui::surface::clip_el_unfold(
            "explorer-pane-clip",
            pane_frame,
            pane_state,
            pane_surface,
            v.ink,
            center,
        ))
}

/// A whole-pane box: what the clip is before the first transition, and once it settles.
fn full_pose(radius: f32) -> MorphPose {
    MorphPose { clip: Clip { insets: [0.0; 4], radius }, progress: 1.0, opacity: 1.0, wash: 0.0, done: true, open: true }
}

/// The pane's morph frame and pose: the settled pane box, or the clip of the unfold that is
/// running or folding (`r[motion.clip-morph]`, `r[motion.reversal]`). A settled morph is drawn
/// at the pane's current box, which may have moved since it opened.
fn pane_morph(v: &View<'_>, target: Placement) -> (Placement, MorphPose) {
    match v.morph(tabs::PANE_KEY) {
        Some((frame, pose)) if !(pose.done && pose.open) => (frame, pose),
        _ => (target, full_pose(0.0)),
    }
}

/// Remembers where the overlay root was drawn, so a trigger's window rectangle can be read in
/// the frame's own coordinates when a press arrives (`r[shell.one-morph]`).
fn track_root(v: &View<'_>) -> impl Fn(&mut unidtk_ui::Host, [f32; 4], &mut rune::Tx) + 'static {
    v.on_drawn_layout::<Explorer>(|e, rect, act| {
        e.tracks.root(rect);
        act.tx.live_only();
    })
}

/// Remembers where one trigger of the pane transition was drawn (a tab pill, the `+` button).
fn track_trigger(v: &View<'_>, key: String) -> impl Fn(&mut unidtk_ui::Host, [f32; 4], &mut rune::Tx) + 'static {
    v.on_drawn_layout::<Explorer>(move |e, rect, act| {
        e.tracks.track(&key, rect);
        act.tx.live_only();
    })
}

fn render_tab_bar(v: &View<'_>, m: &Model, w: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let mut tabs_row = row().grow(1.0).min_w(0.0).h_full().gap(4.0).items_center();
    let tab_count = m.tabs.len();

    for (idx, tab) in m.tabs.iter().enumerate() {
        let active = idx == m.active_tab;
        let fill = if active { theme.bg_elevated.alpha(0.11) } else { Color::TRANSPARENT };
        let bdr = if active { theme.bg_elevated.alpha(0.16) } else { Color::TRANSPARENT };
        let title_col = if active { ink } else { ink.alpha(0.72) };

        let mut pill = row()
            .key(format!("hit:exp-tab:{}", tab.id))
            .h(28.0)
            .max_w(196.0)
            .min_w(86.0)
            .pl(10.0)
            .pr(4.0)
            .gap(6.0)
            .radius(9.0)
            .items_center()
            .fill(fill)
            .border(1.0, bdr)
            .border_layout()
            .hover(theme.bg_elevated.alpha(if active { 0.14 } else { 0.07 }))
            .on_drawn_layout_tx(track_trigger(v, tabs::tab_key(tab.id)))
            .on_press(v.on::<Explorer>(move |e, act| e.switch_tab(idx, act)))
            .child(v.svg(
                if tab.path == MY_PC {
                    icons::PC
                } else {
                    icons::folder_icon_for(&tab.title, &tab.path)
                },
                14.0,
                if active { theme.panel_accent_ink() } else { ink.alpha(0.65) },
            ))
            .child(
                text(tab.title.clone())
                    .font(body_style(theme, 11.5, if active { 600.0 } else { 400.0 }))
                    .color(title_col)
                    .single_line()
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            );

        if tab_count > 1 || tab.path != MY_PC {
            let close_tab = col()
                .key(format!("hit:exp-tab-close:{}", tab.id))
                .label("Закрыть вкладку")
                .size(20.0, 20.0)
                .radius(6.0)
                .items_center()
                .justify_center()
                .hover(theme.bg_elevated.alpha(0.14))
                .child(v.svg(icons::CLOSE, 11.0, ink.alpha(0.65)))
                .on_press(v.on::<Explorer>(move |e, act| e.close_tab(idx, act)));
            pill = pill.child(close_tab);
        }
        tabs_row = tabs_row.child(pill);
    }

    let add_tab = col()
        .key("hit:exp-tab-add")
        .label("Новая вкладка")
        .size(28.0, 28.0)
        .radius(8.0)
        .items_center()
        .justify_center()
        .hover(theme.bg_elevated.alpha(0.1))
        .on_drawn_layout_tx(track_trigger(v, tabs::TAB_ADD_KEY.to_string()))
        .child(v.svg(icons::PLUS, 14.0, ink.alpha(0.78)))
        .on_press(v.on::<Explorer>(|e, act| e.add_tab(MY_PC.to_string(), act)));

    let close_overlay = col()
        .key("hit:exp-close")
        .label("Закрыть проводник")
        .size(28.0, 28.0)
        .radius(14.0)
        .items_center()
        .justify_center()
        .hover(theme.status_error.alpha(0.2))
        .focusable(true)
        .focus_ring(2.0, 2.0, theme.panel_accent_ink())
        .child(v.svg(icons::CLOSE, 14.0, ink.alpha(0.8)))
        .on_press(v.on::<Explorer>(|e, act| e.close_overlay(act)));

    row()
        .w(w)
        .h(TAB_BAR_H)
        .px(12.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], sep)
        .child(tabs_row)
        .child(add_tab)
        .child(close_overlay)
}

fn tool_btn(
    v: &View<'_>,
    key: &'static str,
    label: &'static str,
    svg: &'static str,
    enabled: bool,
    active: bool,
    on_press: impl Fn(&mut Explorer, &mut unidtk_ui::widget::Act<'_>) + 'static,
) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let accent = theme.panel_accent_ink();
    let mut btn = col()
        .key(key)
        .label(label)
        .size(30.0, 30.0)
        .radius(8.0)
        .items_center()
        .justify_center()
        .fill(if active { accent.alpha(0.18) } else { Color::TRANSPARENT })
        .border(1.0, if active { accent.alpha(0.45) } else { Color::TRANSPARENT })
        .border_layout()
        .opacity(if enabled { 1.0 } else { 0.38 })
        .child(v.svg(svg, 15.0, if active { accent } else { ink.alpha(0.85) }));
    if enabled {
        btn = btn
            .hover(theme.bg_elevated.alpha(0.1))
            .focusable(true)
            .focus_ring(2.0, 2.0, accent)
            .on_press(v.on::<Explorer>(on_press));
    }
    btn
}

fn render_toolbar(widget: &Explorer, v: &View<'_>, m: &Model, w: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let tab = m.tab();

    let nav = row()
        .gap(3.0)
        .items_center()
        .child(tool_btn(v, "hit:exp-back", "Назад", icons::ARROW_LEFT, tab.can_back(), false, |e, act| e.go_back(act)))
        .child(tool_btn(v, "hit:exp-fwd", "Вперёд", icons::ARROW_RIGHT, tab.can_forward(), false, |e, act| e.go_forward(act)))
        .child(tool_btn(v, "hit:exp-up", "Вверх", icons::ARROW_UP, tab.can_up(), false, |e, act| e.go_up(act)))
        .child(tool_btn(v, "hit:exp-refresh", "Обновить", icons::REFRESH, true, false, |e, act| e.refresh(act)));

    // Address bar: editable TextEdit when editing_address, otherwise clickable breadcrumbs.
    let address = if m.editing_address {
        let input = rune::text_input(&widget.address_edit, body_style(theme, 12.0, 400.0))
            .key("hit:exp-address-input")
            .on_edit(v.edit(|e: &mut Explorer| &mut e.address_edit))
            .single_line()
            .color(ink)
            .caret(ink, ink.alpha(0.24))
            .placeholder("Введите путь (например C:\\Users)", ink.alpha(0.48))
            .on_input_key(v.on_input_key::<Explorer>(|e, ev, act| match ev.key {
                Key::Enter => {
                    e.commit_address(act);
                    true
                }
                Key::Escape => {
                    e.cancel_address(act);
                    true
                }
                _ => false,
            }))
            .on_focus_lost(v.on_focus_lost::<Explorer>(|e, act| e.cancel_address(act)))
            .grow(1.0)
            .min_w(0.0);
        row()
            .grow(1.0)
            .min_w(120.0)
            .h(30.0)
            .px(10.0)
            .radius(9.0)
            .items_center()
            .fill(theme.bg_elevated.alpha(0.08))
            .border(1.0, theme.panel_accent_ink().alpha(0.75))
            .border_layout()
            .child(input)
    } else {
        let crumbs = breadcrumbs(&tab.path);
        let mut crumb_row = row()
            .key("hit:exp-breadcrumbs")
            .grow(1.0)
            .min_w(120.0)
            .h(30.0)
            .px(8.0)
            .gap(2.0)
            .radius(9.0)
            .items_center()
            .fill(theme.bg_elevated.alpha(0.06))
            .border(1.0, theme.bg_elevated.alpha(0.12))
            .border_layout()
            .hover(theme.bg_elevated.alpha(0.09))
            .on_press(v.on::<Explorer>(|e, act| e.begin_address_edit(act)));

        let last_idx = crumbs.len().saturating_sub(1);
        let start = crumbs.len().saturating_sub(5);
        if start > 0 {
            crumb_row = crumb_row.child(
                text("…").font(body_style(theme, 11.5, 400.0)).color(ink.alpha(0.55)).px(4.0),
            );
        }
        for (offset, (label, target)) in crumbs[start..].iter().enumerate() {
            let i = start + offset;
            if offset > 0 {
                crumb_row = crumb_row.child(
                    text("›").font(body_style(theme, 12.0, 400.0)).color(ink.alpha(0.45)).px(2.0),
                );
            }
            let nav_target = target.clone();
            let is_last = i == last_idx;
            crumb_row = crumb_row.child(
                el().key(format!("hit:exp-crumb:{i}"))
                    .px(6.0)
                    .py(3.0)
                    .radius(6.0)
                    .hover(theme.bg_elevated.alpha(0.12))
                    .child(
                        text(label.clone())
                            .font(body_style(theme, 11.5, if is_last { 600.0 } else { 400.0 }))
                            .color(if is_last { ink } else { ink.alpha(0.76) })
                            .single_line()
                            .truncate(),
                    )
                    .on_press(v.on::<Explorer>(move |e, act| e.navigate(nav_target.clone(), act))),
            );
        }
        crumb_row
    };

    // Search box (Ctrl+F).
    let search_input = rune::text_input(&widget.search_edit, body_style(theme, 11.5, 400.0))
        .key("hit:exp-search")
        .on_edit(v.edit(|e: &mut Explorer| &mut e.search_edit))
        .single_line()
        .color(ink)
        .caret(ink, ink.alpha(0.24))
        .placeholder("Поиск (Ctrl+F)", ink.alpha(0.52))
        .on_input_change(v.on::<Explorer>(|e, act| e.on_search_changed(act)))
        .on_input_key(v.on_input_key::<Explorer>(|e, ev, act| {
            if ev.key == Key::Escape {
                e.clear_search(act);
                return true;
            }
            false
        }))
        .grow(1.0)
        .min_w(0.0);

    let mut search_box = row()
        .w(196.0)
        .h(30.0)
        .px(8.0)
        .gap(6.0)
        .radius(9.0)
        .items_center()
        .fill(theme.bg_elevated.alpha(0.06))
        .border(1.0, theme.bg_elevated.alpha(if m.search_active { 0.28 } else { 0.12 }))
        .border_layout()
        .child(v.svg(icons::SEARCH, 13.0, ink.alpha(0.65)))
        .child(search_input);

    if !m.search_query.is_empty() {
        search_box = search_box.child(
            col().key("hit:exp-search-clear")
                .label("Очистить поиск")
                .size(20.0, 20.0)
                .radius(6.0)
                .items_center()
                .justify_center()
                .hover(theme.bg_elevated.alpha(0.14))
                .child(v.svg(icons::CLOSE, 11.0, ink.alpha(0.7)))
                .on_press(v.on::<Explorer>(|e, act| e.clear_search(act))),
        );
    }

    let in_folder = tab.path != MY_PC;
    let actions = row()
        .gap(3.0)
        .items_center()
        .child(tool_btn(v, "hit:exp-new-folder", "Новая папка", icons::NEW_FOLDER, in_folder, false, |e, act| e.create_new_folder(act)))
        .child(tool_btn(v, "hit:exp-terminal", "Открыть терминал", icons::TERMINAL, true, false, |e, act| e.open_terminal_here(act)))
        .child(tool_btn(v, "hit:exp-view-list", "Список", icons::LIST_VIEW, true, m.view_mode == ViewMode::List, |e, act| e.set_view_mode(ViewMode::List, act)))
        .child(tool_btn(v, "hit:exp-view-grid", "Сетка", icons::GRID_VIEW, true, m.view_mode == ViewMode::Grid, |e, act| e.set_view_mode(ViewMode::Grid, act)))
        .child(tool_btn(v, "hit:exp-preview-toggle", "Предпросмотр", icons::PREVIEW, true, m.show_preview, |e, act| e.toggle_preview(act)));

    row()
        .w(w)
        .h(TOOLBAR_H)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], sep)
        .child(nav)
        .child(address)
        .child(search_box)
        .child(actions)
}

fn render_sidebar(widget: &Explorer, v: &View<'_>, m: &Model, body_h: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let active_path = &m.tab().path;
    let offset = widget.sidebar_offset.clone();

    let mut content = col().w_full().padding(10.0).gap(4.0);

    // This PC entry.
    let pc_active = active_path == MY_PC;
    content = content.child(sidebar_row(
        v,
        "hit:exp-side:pc".to_string(),
        "Этот компьютер".to_string(),
        icons::PC,
        pc_active,
        MY_PC.to_string(),
    ));

    // Quick access places.
    if !m.places.is_empty() {
        content = content.child(
            text("БЫСТРЫЙ ДОСТУП")
                .font(display_style(theme, 11.0, 600.0).tracking(0.6))
                .color(ink.alpha(0.58))
                .px(8.0)
                .pt(8.0)
                .pb(2.0),
        );
        for (i, place) in m.places.iter().enumerate() {
            let active = active_path.eq_ignore_ascii_case(&place.path);
            let icon = icons::folder_icon_for(&place.name, &place.path);
            content = content.child(sidebar_row(
                v,
                format!("hit:exp-place:{i}"),
                place.name.clone(),
                icon,
                active,
                place.path.clone(),
            ));
        }
    }

    // Drives.
    content = content.child(
        text("ДИСКИ")
            .font(display_style(theme, 11.0, 600.0).tracking(0.6))
            .color(ink.alpha(0.58))
            .px(8.0)
            .pt(10.0)
            .pb(2.0),
    );
    if m.drives.is_empty() && !m.drives_loaded {
        content = content.child(
            text("Загрузка дисков…")
                .font(body_style(theme, 11.0, 400.0))
                .color(ink.alpha(0.58))
                .px(8.0)
                .py(4.0),
        );
    } else {
        for (i, drive) in m.drives.iter().enumerate() {
            let active = active_path.eq_ignore_ascii_case(&drive.path);
            let target = drive.path.clone();
            let track = format!("hit:exp-drive:{i}");
            let press_track = track.clone();
            let frac = drive.used_fraction();
            let accent = theme.panel_accent_ink();
            let mut item = col()
                .key(track)
                .w_full()
                .px(8.0)
                .py(6.0)
                .gap(4.0)
                .radius(8.0)
                .fill(if active { accent.alpha(0.16) } else { Color::TRANSPARENT })
                .hover(theme.bg_elevated.alpha(0.09))
                .on_drawn_layout_tx(track_trigger(v, press_track.clone()))
                .on_press(v.on::<Explorer>(move |e, act| e.navigate_from(&press_track, target.clone(), act)))
                .child(
                    row()
                        .w_full()
                        .gap(7.0)
                        .items_center()
                        .child(v.svg(icons::DRIVE, 15.0, if active { accent } else { ink.alpha(0.72) }))
                        .child(
                            text(drive.display.clone())
                                .font(body_style(theme, 11.5, if active { 600.0 } else { 400.0 }))
                                .color(if active { ink } else { ink.alpha(0.86) })
                                .single_line()
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                        ),
                );
            if let Some(used) = frac {
                let bar_col = if used > 0.9 { theme.status_error } else { accent };
                item = item.child(
                    el().w_full()
                        .h(3.0)
                        .radius(1.5)
                        .clip_rounded(1.5)
                        .fill(theme.bg_elevated.alpha(0.14))
                        .child(
                            row().w_full().h(3.0)
                                .child(el().grow(used.max(0.01)).h(3.0).fill(bar_col))
                                .child(el().grow((1.0 - used).max(0.001))),
                        ),
                );
            }
            content = content.child(item);
        }
    }

    col()
        .key("explorer-sidebar-scroll")
        .w(SIDEBAR_W)
        .h(body_h)
        .min_h(0.0)
        .border_sides([0.0, 1.0, 0.0, 0.0], sep)
        .scroll(ScrollSpec { stick_bottom: false })
        .on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])))
        .child(content)
}

fn sidebar_row(
    v: &View<'_>,
    key: String,
    label: String,
    icon: &'static str,
    active: bool,
    target: String,
) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let accent = theme.panel_accent_ink();
    let track = key.clone();
    let press_track = key.clone();
    row()
        .key(key)
        .w_full()
        .min_h(30.0)
        .px(8.0)
        .py(5.0)
        .gap(8.0)
        .radius(8.0)
        .items_center()
        .fill(if active { accent.alpha(0.16) } else { Color::TRANSPARENT })
        .hover(theme.bg_elevated.alpha(0.09))
        .on_drawn_layout_tx(track_trigger(v, track))
        .on_press(v.on::<Explorer>(move |e, act| e.navigate_from(&press_track, target.clone(), act)))
        .child(v.svg(icon, 15.0, if active { accent } else { ink.alpha(0.72) }))
        .child(
            text(label)
                .font(body_style(theme, 11.8, if active { 600.0 } else { 400.0 }))
                .color(if active { ink } else { ink.alpha(0.88) })
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
}

/// Which folder view a center render draws: the live tab, or the previous view kept
/// underneath a running pane unfold (`r[motion.clip-morph]`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PaneSrc {
    Live,
    Underlay,
}

fn render_center(widget: &Explorer, v: &View<'_>, m: &Model, main_w: f32, body_h: f32, sep: Color, src: PaneSrc) -> El {
    let theme = v.theme;
    let ink = v.ink;

    if m.search_active && src == PaneSrc::Live {
        return render_search_results(widget, v, m, main_w, body_h, sep);
    }

    // The tab this render draws: the live one, or the previous view snapshotted under a
    // running pane unfold.
    let prev_guard = widget.prev_pane.borrow();
    let tab: &Tab = match (src, &*prev_guard) {
        (PaneSrc::Live, _) => m.tab(),
        (PaneSrc::Underlay, Some(PrevPane::Tab(idx))) => m.tabs.get(*idx).unwrap_or_else(|| m.tab()),
        (PaneSrc::Underlay, Some(PrevPane::Snapshot(prev))) => prev,
        (PaneSrc::Underlay, None) => m.tab(),
    };

    let key_ns = if src == PaneSrc::Live { "" } else { "prev-" };

    if tab.path == MY_PC {
        return render_this_pc(widget, v, m, main_w, body_h, src);
    }

    if let Some(ref err) = tab.error {
        let mut out = col()
            .w(main_w)
            .h(body_h)
            .items_center()
            .justify_center()
            .padding(24.0)
            .gap(12.0)
            .child(
                text("Не удалось открыть папку")
                    .font(display_style(theme, 14.0, 600.0))
                    .color(theme.status_error),
            )
            .child(
                text(err.clone())
                    .font(body_style(theme, 12.0, 400.0))
                    .color(ink.alpha(0.78))
                    .max_w(440.0)
                    .align(Align::Center)
                    .wrap_anywhere(),
            );
        if src == PaneSrc::Live {
            out = out.child(
                row()
                    .gap(8.0)
                    .child(pill_btn(v, "exp-err-retry", "Повторить", true, |e, act| e.refresh(act)))
                    .child(pill_btn(v, "exp-err-back", "Назад", false, |e, act| e.go_back(act)))
                    .child(pill_btn(v, "exp-err-pc", "Этот компьютер", false, |e, act| e.navigate(MY_PC.to_string(), act))),
            );
        }
        return out;
    }

    if tab.loading && tab.items.is_empty() {
        return col()
            .w(main_w)
            .h(body_h)
            .items_center()
            .justify_center()
            .child(text("Загрузка…").font(body_style(theme, 12.5, 400.0)).color(ink.alpha(0.68)));
    }

    if tab.items.is_empty() {
        let mut empty = col()
            .key(format!("{key_ns}exp-empty-area"))
            .w(main_w)
            .h(body_h)
            .items_center()
            .justify_center()
            .gap(10.0)
            .child(text("Папка пуста").font(body_style(theme, 13.0, 500.0)).color(ink.alpha(0.66)));
        if src == PaneSrc::Live {
            empty = empty
                .on_secondary_press_local(v.on_secondary::<Explorer>(|e, pt, act| e.open_context_menu(None, pt, act)))
                .child(
                    row()
                        .gap(8.0)
                        .child(pill_btn(v, "exp-empty-folder", "Новая папка", false, |e, act| e.create_new_folder(act)))
                        .child(pill_btn(v, "exp-empty-file", "Новый файл", false, |e, act| e.create_new_file(act))),
                );
        }
        return empty;
    }

    let header_h = if m.view_mode == ViewMode::List { 30.0 } else { 0.0 };
    let list_h = (body_h - header_h).max(80.0);
    let offset = widget.list_offset.clone();

    let mut container = col().w(main_w).h(body_h);
    if m.view_mode == ViewMode::List {
        container = container.child(render_list_header(v, m, main_w, sep, src));
    }

    let model_rc = Rc::clone(&widget.model);
    let model_key_rc = Rc::clone(&widget.model);
    let count = tab.items.len();
    let mode = m.view_mode;
    let cols = grid_columns(main_w);
    let cell_w = grid_cell_width(main_w, cols);
    let row_count = match mode {
        ViewMode::List => count,
        ViewMode::Grid => count.div_ceil(cols),
    };
    let row_h = match mode {
        ViewMode::List => LIST_ROW_H,
        ViewMode::Grid => GRID_ROW_H,
    };
    let version = (
        m.revision,
        v.theme_rev,
        mode,
        cols,
        cell_w.to_bits(),
        m.active_tab,
        m.renaming_path.clone(),
        src,
    );

    let rows = col()
        .key(format!("{key_ns}explorer-file-rows"))
        .w_full()
        .growth(rune::GrowthSpec::default())
        .virtual_rows(
            row_count,
            row_h,
            move |host: &unidtk_ui::Host, i| {
                let m = model_key_rc.borrow();
                let guard = pane_row_prev(host, src);
                let tab = pane_row_tab(&m, guard.as_ref().and_then(|g| g.as_ref()));
                match mode {
                    ViewMode::List => tab.items.get(i).map_or_else(
                        || format!("{key_ns}row:{i}"),
                        |it| format!("{key_ns}{}", it.path),
                    ).into(),
                    ViewMode::Grid => format!("{key_ns}grid-row:{}:{i}", tab.id).into(),
                }
            },
            move |host: &unidtk_ui::Host, i| {
                let Some(view) = host.widget_view("explorer") else { return el() };
                let rename_edit = host.widget::<Explorer>("explorer").map(|e| &e.rename_edit);
                let m = model_rc.borrow();
                let guard = pane_row_prev(host, src);
                let tab = pane_row_tab(&m, guard.as_ref().and_then(|g| g.as_ref()));
                match mode {
                    ViewMode::List => {
                        let Some(item) = tab.items.get(i) else { return el() };
                        render_list_row(&view, &m, item, i, main_w, rename_edit, src)
                    }
                    ViewMode::Grid => render_grid_row(&view, &m, tab, i, cols, main_w, cell_w, src),
                }
            },
        )
        .virtual_rows_version(version);

    let mut viewport = col()
        .key(format!("{key_ns}explorer-list-scroll"))
        .w(main_w)
        .h(list_h)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false });
    if src == PaneSrc::Live {
        viewport = viewport
            .on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])))
            .on_secondary_press_local(v.on_secondary::<Explorer>(|e, pt, act| e.open_context_menu(None, pt, act)));
    }
    viewport = viewport.child(rows);

    container.child(viewport)
}

/// The previous view a virtualized underlay row draws, borrowed where the row is built
/// (after the view returned). `None` for a live render or when no snapshot is kept; the
/// returned guard keeps the borrow alive for the row build.
fn pane_row_prev<'a>(host: &'a unidtk_ui::Host, src: PaneSrc) -> Option<std::cell::Ref<'a, Option<PrevPane>>> {
    if src != PaneSrc::Underlay {
        return None;
    }
    host.widget::<Explorer>("explorer").map(|e| e.prev_pane.borrow())
}

/// The tab a virtualized pane row draws: the live tab, the previous tab still in the model,
/// or the moved-out snapshot.
fn pane_row_tab<'a>(m: &'a Model, prev: Option<&'a PrevPane>) -> &'a Tab {
    match prev {
        Some(PrevPane::Tab(idx)) => m.tabs.get(*idx).unwrap_or_else(|| m.tab()),
        Some(PrevPane::Snapshot(prev)) => prev,
        None => m.tab(),
    }
}

fn render_list_header(v: &View<'_>, m: &Model, main_w: f32, sep: Color, src: PaneSrc) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let key_ns = if src == PaneSrc::Live { "" } else { "prev-" };
    let arrow = |col: SortColumn| {
        if m.sort_col == col {
            if m.sort_asc { " ▲" } else { " ▼" }
        } else {
            ""
        }
    };
    let col_btn = |key: &'static str,
                   label: String,
                   col_id: SortColumn,
                   width: Option<f32>,
                   align_end: bool| {
        let mut cell = row()
            .key(format!("{key_ns}{key}"))
            .h(30.0)
            .items_center()
            .child(
                text(label)
                    .font(body_style(theme, 11.2, if m.sort_col == col_id { 600.0 } else { 500.0 }))
                    .color(if m.sort_col == col_id { ink } else { ink.alpha(0.66) })
                    .single_line(),
            );
        if src == PaneSrc::Live {
            cell = cell
                .hover(theme.bg_elevated.alpha(0.08))
                .on_press(v.on::<Explorer>(move |e, act| e.toggle_sort(col_id, act)));
        }
        if let Some(w) = width {
            cell = cell.w(w);
            if align_end {
                cell = cell.justify_end();
            }
        } else {
            cell = cell.grow(1.0).min_w(120.0);
        }
        cell
    };

    row()
        .w(main_w)
        .h(30.0)
        .px(18.0)
        .gap(12.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], sep)
        .child(el().size(22.0, 22.0))
        .child(col_btn("exp-sort-name", format!("Имя{}", arrow(SortColumn::Name)), SortColumn::Name, None, false))
        .child(col_btn("exp-sort-size", format!("Размер{}", arrow(SortColumn::Size)), SortColumn::Size, Some(96.0), true))
        .child(col_btn("exp-sort-type", format!("Тип{}", arrow(SortColumn::Type)), SortColumn::Type, Some(110.0), false))
        .child(col_btn("exp-sort-mod", format!("Изменён{}", arrow(SortColumn::Modified)), SortColumn::Modified, Some(148.0), false))
}

fn render_list_row(
    v: &View<'_>,
    m: &Model,
    item: &FileItem,
    index: usize,
    main_w: f32,
    rename_edit: Option<&rune::TextEdit>,
    src: PaneSrc,
) -> El {
    let live = src == PaneSrc::Live;
    let key_ns = if live { "" } else { "prev-" };
    let theme = v.theme;
    let ink = v.ink;
    let selected = m.selected.contains(&item.path);
    let focused = m.focus_path.as_deref() == Some(item.path.as_str());
    let is_cut = m.clipboard.cut && m.clipboard.paths.iter().any(|p| p == &item.path);
    let is_renaming = live && m.renaming_path.as_deref() == Some(item.path.as_str());

    let icon_el = render_item_thumb_or_icon(v, m, item, 22.0, 5.0);

    let name_el = if let Some(edit) = rename_edit.filter(|_| is_renaming) {
        rune::text_input(edit, body_style(theme, 12.0, 400.0))
            .key(format!("exp-rename-row:{index}"))
            .on_edit(v.edit(|e: &mut Explorer| &mut e.rename_edit))
            .single_line()
            .color(ink)
            .caret(ink, ink.alpha(0.24))
            .on_input_key(v.on_input_key::<Explorer>(|e, ev, act| match ev.key {
                Key::Enter => {
                    e.commit_rename(act);
                    true
                }
                Key::Escape => {
                    e.cancel_rename(act);
                    true
                }
                _ => false,
            }))
            .on_focus_lost(v.on_focus_lost::<Explorer>(|e, act| e.commit_rename(act)))
            .grow(1.0)
            .min_w(0.0)
    } else {
        text(item.name.clone())
            .font(body_style(theme, 12.0, if selected { 600.0 } else { 400.0 }))
            .color(if item.is_hidden { ink.alpha(0.62) } else { ink })
            .single_line()
            .truncate()
            .grow(1.0)
            .min_w(0.0)
    };

    let size_str = item
        .file_size
        .map(format_bytes)
        .unwrap_or_else(|| if item.is_dir { "—".to_string() } else { String::new() });
    let type_str = if item.is_dir {
        "Папка".to_string()
    } else if item.ext.is_empty() {
        "Файл".to_string()
    } else {
        item.ext.to_uppercase()
    };
    let mod_str = item.modified_time.clone().unwrap_or_else(|| "—".to_string());

    let path_press = item.path.clone();
    let path_ctx = item.path.clone();

    let accent = theme.panel_accent_ink();
    // Path-based key guarantees a fresh node (and drawn-layout report) on subfolder navigation,
    // and omits `hit:` because `card:overlay:explorer` already owns the overlay's `SetWindowRgn`.
    let mut r = row()
        .key(format!("{key_ns}exp-row:{}", item.path))
        .w(main_w)
        .h(LIST_ROW_H - 2.0)
        .my(1.0)
        .px(18.0)
        .gap(12.0)
        .radius(8.0)
        .items_center()
        .fill(if selected { accent.alpha(0.18) } else { Color::TRANSPARENT })
        .border(
            1.0,
            if focused {
                accent.alpha(0.55)
            } else if selected {
                accent.alpha(0.28)
            } else {
                Color::TRANSPARENT
            },
        )
        .border_layout()
        .opacity(if is_cut {
            0.48
        } else if m.picker.as_ref().is_some_and(|p| p.folder) && !item.is_dir {
            0.55
        } else {
            1.0
        })
        .hover(theme.bg_elevated.alpha(if selected { 0.14 } else { 0.08 }))
        .child(icon_el)
        .child(name_el)
        .child(
            text(size_str)
                .font(body_style(theme, 11.2, 400.0))
                .color(ink.alpha(0.72))
                .w(96.0)
                .align(Align::End)
                .single_line(),
        )
        .child(
            text(type_str)
                .font(body_style(theme, 11.0, 400.0))
                .color(ink.alpha(0.62))
                .w(110.0)
                .single_line()
                .truncate(),
        )
        .child(
            text(mod_str)
                .font(body_style(theme, 11.2, 400.0))
                .color(ink.alpha(0.66))
                .w(148.0)
                .single_line()
                .truncate(),
        );

    if live {
        // The row's own drawn rect anchors the pane unfold when the folder is opened.
        r = r.on_drawn_layout_tx(track_trigger(v, format!("file:{}", item.path)));
        if !is_renaming {
            r = r
                .on_press(v.on::<Explorer>(move |e, act| e.click_item_pointer(&path_press, act)))
                .on_secondary_press_local(v.on_secondary::<Explorer>(move |e, pt, act| {
                    e.open_context_menu(Some(path_ctx.clone()), pt, act);
                }));
        }
    }
    r
}

fn render_grid_row(v: &View<'_>, m: &Model, tab: &Tab, row_idx: usize, cols: usize, main_w: f32, cell_w: f32, src: PaneSrc) -> El {
    let start = row_idx * cols;
    let end = (start + cols).min(tab.items.len());
    let mut line = row()
        .w(main_w)
        .h(GRID_ROW_H)
        .px(10.0)
        .py(3.0)
        .gap(GRID_GAP)
        .items_start();

    for idx in start..end {
        let item = &tab.items[idx];
        line = line.child(render_grid_tile(v, m, item, cell_w, src));
    }
    line
}

fn render_grid_tile(v: &View<'_>, m: &Model, item: &FileItem, cell_w: f32, src: PaneSrc) -> El {
    let live = src == PaneSrc::Live;
    let key_ns = if live { "" } else { "prev-" };
    let theme = v.theme;
    let ink = v.ink;
    let selected = m.selected.contains(&item.path);
    let focused = m.focus_path.as_deref() == Some(item.path.as_str());
    let is_cut = m.clipboard.cut && m.clipboard.paths.iter().any(|p| p == &item.path);

    let thumb = render_item_thumb_or_icon(v, m, item, 58.0, 9.0);
    let path_press = item.path.clone();
    let path_ctx = item.path.clone();

    let accent = theme.panel_accent_ink();
    // Path-based key ensures slot 0 in a subfolder registers its own drawn rect, and omits `hit:`
    // so tiles inside `card:overlay:explorer` never churn `SetWindowRgn` during scroll/unfold.
    let mut tile = col()
        .key(format!("{key_ns}exp-tile:{}", item.path))
        .size(cell_w, GRID_ROW_H - 6.0)
        .padding(8.0)
        .gap(6.0)
        .radius(11.0)
        .items_center()
        .justify_start()
        .fill(if selected { accent.alpha(0.18) } else { theme.bg_elevated.alpha(0.03) })
        .border(
            1.0,
            if focused {
                accent.alpha(0.6)
            } else if selected {
                accent.alpha(0.32)
            } else {
                theme.bg_elevated.alpha(0.07)
            },
        )
        .border_layout()
        .opacity(if is_cut {
            0.48
        } else if m.picker.as_ref().is_some_and(|p| p.folder) && !item.is_dir {
            0.55
        } else {
            1.0
        })
        .hover(theme.bg_elevated.alpha(0.1))
        .child(thumb)
        .child(
            text(item.name.clone())
                .font(body_style(theme, 11.2, if selected { 600.0 } else { 400.0 }).lh(11.2 * 1.25))
                .color(if item.is_hidden { ink.alpha(0.62) } else { ink })
                .w((cell_w - 18.0).max(48.0))
                .align(Align::Center)
                .max_lines(2),
        );
    if live {
        // The tile's own drawn rect anchors the pane unfold when the folder is opened.
        tile = tile
            .on_drawn_layout_tx(track_trigger(v, format!("file:{}", item.path)))
            .on_press(v.on::<Explorer>(move |e, act| e.click_item_pointer(&path_press, act)))
            .on_secondary_press_local(v.on_secondary::<Explorer>(move |e, pt, act| {
                e.open_context_menu(Some(path_ctx.clone()), pt, act);
            }));
    }
    tile
}

fn render_item_thumb_or_icon(v: &View<'_>, m: &Model, item: &FileItem, side: f32, radius: f32) -> El {
    let theme = v.theme;
    let ink = v.ink;
    if item.is_image() {
        if let Some(ThumbState::Ready(thumb_path)) = m.thumbs.get(&item.path) {
            if let Some(img) = v.image_file_fit(thumb_path, [side, side], SurfaceFit::Fill) {
                if img.error().is_none() {
                    return el()
                        .size(side, side)
                        .radius(radius)
                        .clip_rounded(radius)
                        .fill(theme.bg_elevated.alpha(0.06))
                        .pixels_fit(img.pixels(), SurfaceFit::Fill);
                }
            }
        }
    }
    let icon_svg = icons::icon_for_item(item.is_dir, &item.name, &item.path);
    let icon_col = if item.is_dir {
        theme.panel_accent_ink()
    } else if item.is_image() {
        theme.status_info
    } else if item.is_zip() {
        theme.status_warn
    } else {
        ink.alpha(0.75)
    };
    let icon_sz = (side * 0.72).clamp(16.0, 42.0);
    col()
        .size(side, side)
        .radius(radius)
        .items_center()
        .justify_center()
        .fill(theme.bg_elevated.alpha(0.05))
        .child(v.svg(icon_svg, icon_sz, icon_col))
}

fn render_this_pc(widget: &Explorer, v: &View<'_>, m: &Model, main_w: f32, body_h: f32, src: PaneSrc) -> El {
    let live = src == PaneSrc::Live;
    let key_ns = if live { "" } else { "prev-" };
    let theme = v.theme;
    let ink = v.ink;
    let offset = widget.list_offset.clone();

    let mut body = col().w_full().padding(18.0).gap(16.0);

    // Quick access places grid.
    if !m.places.is_empty() {
        body = body.child(
            text("ПАПКИ ПОЛЬЗОВАТЕЛЯ")
                .font(display_style(theme, 11.5, 600.0).tracking(0.6))
                .color(ink.alpha(0.64)),
        );
        let mut grid = col().w_full().gap(8.0);
        for chunk in m.places.chunks(3) {
            let mut line = row().w_full().gap(8.0);
            for place in chunk {
                let target = place.path.clone();
                let track = format!("exp-pc-place:{}", place.path);
                let press_track = track.clone();
                let icon = icons::folder_icon_for(&place.name, &place.path);
                let mut card = row()
                    .key(format!("{key_ns}{track}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .h(52.0)
                    .px(12.0)
                    .gap(10.0)
                    .radius(12.0)
                    .items_center()
                    .fill(theme.bg_elevated.alpha(0.06))
                    .border(1.0, theme.bg_elevated.alpha(0.12))
                    .border_layout()
                    .hover(theme.bg_elevated.alpha(0.11))
                    .child(v.svg(icon, 20.0, theme.panel_accent_ink()))
                    .child(
                        text(place.name.clone())
                            .font(body_style(theme, 12.5, 500.0))
                            .color(ink)
                            .single_line()
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    );
                if live {
                    card = card
                        .on_drawn_layout_tx(track_trigger(v, track))
                        .on_press(v.on::<Explorer>(move |e, act| e.navigate_from(&press_track, target.clone(), act)));
                }
                line = line.child(card);
            }
            grid = grid.child(line);
        }
        body = body.child(grid);
    }

    // Mounted drives cards.
    body = body.child(
        text("УСТРОЙСТВА И ДИСКИ")
            .font(display_style(theme, 11.5, 600.0).tracking(0.6))
            .color(ink.alpha(0.64)),
    );
    if m.drives.is_empty() && !m.drives_loaded {
        body = body.child(text("Сканирование дисков…").font(body_style(theme, 12.0, 400.0)).color(ink.alpha(0.62)));
    } else {
        let mut grid = col().w_full().gap(10.0);
        for chunk in m.drives.chunks(2) {
            let mut line = row().w_full().gap(10.0);
            for drive in chunk {
                line = line.child(render_drive_card(v, drive, src));
            }
            grid = grid.child(line);
        }
        body = body.child(grid);
    }

    let mut scroll = col()
        .key(format!("{key_ns}explorer-list-scroll"))
        .w(main_w)
        .h(body_h)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false });
    if live {
        scroll = scroll.on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])));
    }
    scroll.child(body)
}

fn render_drive_card(v: &View<'_>, drive: &DriveInfo, src: PaneSrc) -> El {
    let live = src == PaneSrc::Live;
    let key_ns = if live { "" } else { "prev-" };
    let theme = v.theme;
    let ink = v.ink;
    let target = drive.path.clone();
    let track = format!("exp-pc-drive:{}", drive.path);
    let press_track = track.clone();
    let accent = theme.panel_accent_ink();
    let frac = drive.used_fraction().unwrap_or(0.0);
    let bar_col = if frac > 0.9 { theme.status_error } else { accent };
    let cap_text = match (drive.free_space, drive.total_space) {
        (Some(free), Some(total)) => format!("{} свободно из {}", format_bytes(free), format_bytes(total)),
        _ => drive.path.clone(),
    };

    let mut card = col()
        .key(format!("{key_ns}{track}"))
        .grow(1.0)
        .min_w(0.0)
        .padding(14.0)
        .gap(8.0)
        .radius(14.0)
        .fill(theme.bg_elevated.alpha(0.06))
        .border(1.0, theme.bg_elevated.alpha(0.13))
        .border_layout()
        .hover(theme.bg_elevated.alpha(0.11));
    if live {
        card = card
            .on_drawn_layout_tx(track_trigger(v, track))
            .on_press(v.on::<Explorer>(move |e, act| e.navigate_from(&press_track, target.clone(), act)));
    }
    card
        .child(
            row()
                .w_full()
                .gap(10.0)
                .items_center()
                .child(v.svg(icons::DRIVE, 22.0, accent))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(2.0)
                        .child(
                            text(drive.display.clone())
                                .font(body_style(theme, 13.0, 600.0))
                                .color(ink)
                                .single_line()
                                .truncate(),
                        )
                        .child(
                            text(cap_text)
                                .font(body_style(theme, 11.2, 400.0))
                                .color(ink.alpha(0.68))
                                .single_line()
                                .truncate(),
                        ),
                ),
        )
        .child(
            el().w_full()
                .h(5.0)
                .radius(2.5)
                .clip_rounded(2.5)
                .fill(theme.bg_elevated.alpha(0.14))
                .child(
                    row()
                        .w_full()
                        .h(5.0)
                        .child(el().grow(frac.max(0.01)).h(5.0).fill(bar_col))
                        .child(el().grow((1.0 - frac).max(0.001))),
                ),
        )
}

fn render_search_results(widget: &Explorer, v: &View<'_>, m: &Model, main_w: f32, body_h: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let offset = widget.list_offset.clone();

    let header = row()
        .w(main_w)
        .h(34.0)
        .px(12.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], sep)
        .child(
            text(if m.search_loading {
                format!("Поиск «{}»…", m.search_query)
            } else {
                format!("Результаты поиска «{}»: {}", m.search_query, m.search_results.len())
            })
            .font(body_style(theme, 12.0, 500.0))
            .color(ink.alpha(0.82)),
        )
        .child(pill_btn(v, "hit:exp-search-exit", "Закрыть поиск", false, |e, act| e.clear_search(act)));

    let list_h = (body_h - 34.0).max(80.0);
    if m.search_results.is_empty() && !m.search_loading {
        return col()
            .w(main_w)
            .h(body_h)
            .child(header)
            .child(
                col().w(main_w).h(list_h).items_center().justify_center()
                    .child(text("Ничего не найдено").font(body_style(theme, 12.5, 400.0)).color(ink.alpha(0.66))),
            );
    }

    let model_rc = Rc::clone(&widget.model);
    let model_key_rc = Rc::clone(&widget.model);
    let count = m.search_results.len();
    let version = (m.revision, v.theme_rev, m.search_seq);

    let rows = col()
        .key("explorer-search-rows")
        .w_full()
        .growth(rune::GrowthSpec::default())
        .virtual_rows(
            count,
            SEARCH_ROW_H,
            move |_host: &unidtk_ui::Host, i| {
                model_key_rc
                    .borrow()
                    .search_results
                    .get(i)
                    .map_or_else(|| format!("hit:{i}"), |h| h.path.clone())
                    .into()
            },
            move |host: &unidtk_ui::Host, i| {
                let Some(view) = host.widget_view("explorer") else { return el() };
                let m = model_rc.borrow();
                let Some(hit) = m.search_results.get(i) else { return el() };
                render_search_row(&view, hit, i, main_w)
            },
        )
        .virtual_rows_version(version);

    col()
        .w(main_w)
        .h(body_h)
        .child(header)
        .child(
            col().key("explorer-list-scroll")
                .w(main_w)
                .h(list_h)
                .min_h(0.0)
                .scroll(ScrollSpec { stick_bottom: false })
                .on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])))
                .child(rows),
        )
}

fn render_search_row(v: &View<'_>, hit: &SearchHit, index: usize, main_w: f32) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let open_path = hit.path.clone();
    let is_dir = hit.is_dir;
    row()
        .key(format!("hit:exp-sres:{index}"))
        .w(main_w - 16.0)
        .h(SEARCH_ROW_H - 4.0)
        .mx(8.0)
        .my(2.0)
        .px(10.0)
        .gap(10.0)
        .radius(8.0)
        .items_center()
        .hover(theme.bg_elevated.alpha(0.09))
        .on_press(v.on::<Explorer>(move |e, act| e.open_search_hit(&open_path, is_dir, act)))
        .child(v.svg(icons::icon_for_item(hit.is_dir, &hit.name, &hit.path), 18.0, if hit.is_dir { theme.panel_accent_ink() } else { ink.alpha(0.76) }))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(hit.name.clone()).font(body_style(theme, 12.0, 500.0)).color(ink).single_line().truncate())
                .child(text(hit.path.clone()).font(body_style(theme, 11.0, 400.0)).color(ink.alpha(0.62)).single_line().truncate()),
        )
}

fn render_preview(widget: &Explorer, v: &View<'_>, m: &Model, body_h: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let offset = widget.preview_offset.clone();
    let selected = m.selected_items();

    let mut content = col().w_full().padding(14.0).gap(12.0);
    if selected.is_empty() {
        content = content.child(
            text("Выберите файл для предпросмотра")
                .font(body_style(theme, 12.0, 400.0))
                .color(ink.alpha(0.64))
                .wrap(),
        );
    } else if selected.len() > 1 {
        let total = m.selected_total_bytes();
        content = content
            .child(text(format!("Выбрано: {}", plural_items(selected.len()))).font(display_style(theme, 13.0, 600.0)).color(ink))
            .child(text(format!("Общий размер: {}", format_bytes(total))).font(body_style(theme, 12.0, 400.0)).color(ink.alpha(0.76)));
    } else {
        let item = selected[0];
        let preview_visual = if item.is_image() {
            if let Some(ThumbState::Ready(p)) = m.thumbs.get(&item.path) {
                if let Some(img) = v.image_file(p, 220.0) {
                    if img.error().is_none() {
                        el().w_full().h(168.0).radius(10.0).clip_rounded(10.0)
                            .fill(theme.bg_elevated.alpha(0.06))
                            .pixels_fit(img.pixels(), SurfaceFit::Fit)
                    } else {
                        preview_icon_box(v, item)
                    }
                } else {
                    preview_icon_box(v, item)
                }
            } else {
                preview_icon_box(v, item)
            }
        } else {
            preview_icon_box(v, item)
        };

        content = content
            .child(preview_visual)
            .child(
                text(item.name.clone())
                    .font(body_style(theme, 13.0, 600.0))
                    .color(ink)
                    .wrap_anywhere(),
            );

        // Metadata table.
        let mut meta = col().w_full().gap(5.0).padding(10.0).radius(10.0).fill(theme.bg_elevated.alpha(0.05));
        let row_meta = |k: &str, val: String| {
            row().w_full().justify_between().gap(8.0)
                .child(text(k.to_string()).font(body_style(theme, 11.0, 400.0)).color(ink.alpha(0.62)))
                .child(text(val).font(body_style(theme, 11.2, 500.0)).color(ink.alpha(0.9)).single_line().truncate())
        };
        meta = meta.child(row_meta("Тип", if item.is_dir { "Папка".into() } else if item.ext.is_empty() { "Файл".into() } else { item.ext.to_uppercase() }));
        if let Some(sz) = item.file_size {
            meta = meta.child(row_meta("Размер", format_bytes(sz)));
        }
        if let Some(ref mt) = item.modified_time {
            meta = meta.child(row_meta("Изменён", mt.clone()));
        }
        if let Some(ref ct) = item.created_time {
            meta = meta.child(row_meta("Создан", ct.clone()));
        }
        if item.is_hidden {
            meta = meta.child(row_meta("Атрибут", "Скрытый".into()));
        }
        content = content.child(meta);

        // Text preview snippet.
        if let Some(ref pd) = m.preview {
            if pd.path == item.path {
                if let Some(ref txt) = pd.text {
                    let snippet: String = txt.chars().take(1200).collect();
                    content = content.child(
                        col().w_full().padding(10.0).radius(10.0)
                            .fill(theme.bg_elevated.alpha(0.05))
                            .border(1.0, theme.bg_elevated.alpha(0.1))
                            .border_layout()
                            .child(text(snippet).font(mono_style(theme, 11.0)).color(ink.alpha(0.86)).wrap_anywhere()),
                    );
                } else if pd.text_loading {
                    content = content.child(text("Чтение текста…").font(body_style(theme, 11.2, 400.0)).color(ink.alpha(0.6)));
                }
            }
        }

        // On-demand hashes for files.
        if !item.is_dir {
            let pd = m.preview.as_ref().filter(|p| p.path == item.path);
            let md5_val = pd.and_then(|p| p.md5.clone());
            let sha_val = pd.and_then(|p| p.sha256.clone());
            let md5_busy = pd.is_some_and(|p| p.md5_loading);
            let sha_busy = pd.is_some_and(|p| p.sha256_loading);
            let p_md5 = item.path.clone();
            let p_sha = item.path.clone();

            content = content.child(
                row().w_full().gap(6.0)
                    .child(pill_btn(v, "hit:exp-hash-md5", if md5_busy { "MD5…" } else { "MD5" }, false, move |e, act| e.compute_hash(&p_md5, false, act)))
                    .child(pill_btn(v, "hit:exp-hash-sha", if sha_busy { "SHA-256…" } else { "SHA-256" }, false, move |e, act| e.compute_hash(&p_sha, true, act))),
            );
            if let Some(hash) = md5_val {
                let copy = hash.clone();
                content = content.child(hash_box(v, "MD5", hash, move |e, act| e.copy_text(&copy, act)));
            }
            if let Some(hash) = sha_val {
                let copy = hash.clone();
                content = content.child(hash_box(v, "SHA-256", hash, move |e, act| e.copy_text(&copy, act)));
            }
        }
    }

    col()
        .key("explorer-preview-scroll")
        .w(PREVIEW_W)
        .h(body_h)
        .min_h(0.0)
        .border_sides([0.0, 0.0, 0.0, 1.0], sep)
        .scroll(ScrollSpec { stick_bottom: false })
        .on_scroll_offset(move |at| offset.set((at.offset[1], at.max[1])))
        .child(content)
}

fn preview_icon_box(v: &View<'_>, item: &FileItem) -> El {
    col()
        .w_full()
        .h(112.0)
        .radius(12.0)
        .items_center()
        .justify_center()
        .fill(v.theme.bg_elevated.alpha(0.05))
        .child(v.svg(icons::icon_for_item(item.is_dir, &item.name, &item.path), 42.0, if item.is_dir { v.theme.panel_accent_ink() } else { v.ink.alpha(0.75) }))
}

fn hash_box(
    v: &View<'_>,
    label: &str,
    value: String,
    on_copy: impl Fn(&mut Explorer, &mut unidtk_ui::widget::Act<'_>) + 'static,
) -> El {
    let theme = v.theme;
    let ink = v.ink;
    col()
        .key(format!("hit:exp-hash-val:{label}"))
        .w_full()
        .padding(8.0)
        .gap(3.0)
        .radius(8.0)
        .fill(theme.bg_elevated.alpha(0.06))
        .hover(theme.bg_elevated.alpha(0.11))
        .on_press(v.on::<Explorer>(on_copy))
        .child(text(format!("{label} (нажмите, чтобы скопировать)")).font(body_style(theme, 11.0, 500.0)).color(ink.alpha(0.65)))
        .child(text(value).font(mono_style(theme, 11.0)).color(ink).wrap_anywhere())
}

fn render_picker_bar(v: &View<'_>, m: &Model, picker: &PickerMode, w: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let accent = theme.panel_accent_ink();
    let candidate = m.picker_candidate();
    let subtitle = match &candidate {
        Some(path) => std::path::Path::new(path)
            .file_name()
            .filter(|n| !n.is_empty())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone()),
        None => if picker.folder {
            "Откройте или выберите папку".to_string()
        } else {
            "Выберите файл или дважды кликните по нему".to_string()
        },
    };
    let confirm_label = if picker.folder { "Выбрать папку" } else { "Выбрать" };
    let primary_border = if contrast_ratio(theme.panel_surface_color(), theme.accent) < 1.35 {
        theme.bg_elevated.alpha(0.22)
    } else {
        theme.accent
    };
    let mut confirm = el()
        .key("hit:exp-pick-confirm")
        .px(14.0)
        .py(7.0)
        .radius(9.0)
        .fill(theme.accent)
        .border(1.0, primary_border)
        .border_layout()
        .opacity(if candidate.is_some() { 1.0 } else { 0.42 })
        .child(
            text(confirm_label)
                .font(body_style(theme, 12.0, 600.0))
                .color(theme.on_accent)
                .single_line(),
        );
    if candidate.is_some() {
        confirm = confirm
            .hover(theme.accent.alpha(0.88))
            .focusable(true)
            .focus_ring(2.0, 2.0, accent)
            .on_press(v.on::<Explorer>(|e, act| e.confirm_current_pick(act)));
    }
    let cancel = pill_btn(v, "hit:exp-pick-cancel", "Отмена", false, |e, act| {
        e.cancel_current_pick(act);
    });

    row()
        .key("explorer-picker-bar")
        .w(w)
        .h(PICKER_BAR_H)
        .px(14.0)
        .gap(12.0)
        .items_center()
        .justify_between()
        .fill(theme.bg_elevated.alpha(0.04))
        .border_sides([1.0, 0.0, 0.0, 0.0], sep)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(picker.title.clone())
                        .font(body_style(theme, 12.0, 600.0))
                        .color(ink)
                        .single_line()
                        .truncate(),
                )
                .child(
                    text(subtitle)
                        .font(body_style(theme, 11.2, 400.0))
                        .color(if candidate.is_some() { accent } else { ink.alpha(0.62) })
                        .single_line()
                        .truncate(),
                ),
        )
        .child(row().gap(8.0).items_center().child(cancel).child(confirm))
}

fn render_status_bar(v: &View<'_>, m: &Model, w: f32, sep: Color) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let tab = m.tab();
    let left_text = if m.search_active {
        format!("Найдено: {}", m.search_results.len())
    } else if tab.path == MY_PC {
        format!("Дисков: {}", m.drives.len())
    } else {
        let base = plural_items(tab.items.len());
        let sel_count = m.selected.len();
        if sel_count > 0 {
            let bytes = m.selected_total_bytes();
            if bytes > 0 {
                format!("{base} · выбрано: {sel_count} ({})", format_bytes(bytes))
            } else {
                format!("{base} · выбрано: {sel_count}")
            }
        } else {
            base
        }
    };

    let right_text = m
        .busy_label
        .clone()
        .unwrap_or_else(|| if tab.path == MY_PC { "Этот компьютер".into() } else { tab.path.clone() });

    row()
        .w(w)
        .h(STATUS_H)
        .px(12.0)
        .gap(12.0)
        .items_center()
        .justify_between()
        .border_sides([1.0, 0.0, 0.0, 0.0], sep)
        .child(text(left_text).font(body_style(theme, 11.2, 400.0)).color(ink.alpha(0.76)).single_line())
        .child(
            text(right_text)
                .font(body_style(theme, 11.0, 400.0))
                .color(ink.alpha(0.6))
                .single_line()
                .truncate()
                .max_w(w * 0.55),
        )
}

fn pill_btn(
    v: &View<'_>,
    key: &'static str,
    label: &str,
    primary: bool,
    on_press: impl Fn(&mut Explorer, &mut unidtk_ui::widget::Act<'_>) + 'static,
) -> El {
    let theme = v.theme;
    let ink = v.ink;
    let accent = theme.panel_accent_ink();
    let primary_border = if contrast_ratio(theme.panel_surface_color(), theme.accent) < 1.35 {
        theme.bg_elevated.alpha(0.22)
    } else {
        theme.accent
    };
    el().key(key)
        .px(12.0)
        .py(6.0)
        .radius(8.0)
        .fill(if primary { theme.accent } else { theme.bg_elevated.alpha(0.08) })
        .border(1.0, if primary { primary_border } else { theme.bg_elevated.alpha(0.14) })
        .border_layout()
        .hover(if primary { theme.accent.alpha(0.88) } else { theme.bg_elevated.alpha(0.14) })
        .focusable(true)
        .focus_ring(2.0, 2.0, accent)
        .on_press(v.on::<Explorer>(on_press))
        .child(
            text(label.to_string())
                .font(body_style(theme, 11.5, 500.0))
                .color(if primary { theme.on_accent } else { ink })
                .single_line(),
        )
}

pub fn render_context_menu(widget: &Explorer, v: &View<'_>) -> Option<El> {
    fn ctx_icon(action: &CtxAction) -> &'static str {
        match action {
            CtxAction::Open => include_str!("icons/menu/cm-open.svg"),
            CtxAction::OpenTerminal => include_str!("icons/menu/cm-terminal.svg"),
            CtxAction::NewFolder => include_str!("icons/menu/cm-new-folder.svg"),
            CtxAction::NewFile => include_str!("icons/menu/cm-new-file.svg"),
            CtxAction::Rename => include_str!("icons/menu/cm-rename.svg"),
            CtxAction::Copy => include_str!("icons/menu/cm-copy.svg"),
            CtxAction::Cut => include_str!("icons/menu/cm-cut.svg"),
            CtxAction::Paste => include_str!("icons/menu/cm-paste.svg"),
            CtxAction::CopyPath => include_str!("icons/menu/cm-copy-path.svg"),
            CtxAction::CompressZip => include_str!("icons/menu/cm-compress.svg"),
            CtxAction::ExtractZip => include_str!("icons/menu/cm-compress.zip.svg"),
            CtxAction::Delete => include_str!("icons/menu/cm-delete.svg"),
            CtxAction::Refresh => include_str!("icons/menu/cm-refresh.svg"),
        }
    }
    let m = widget.model.borrow();
    if m.context_menu.is_none() && !v.morph_alive("explorer-context-menu") {
        return None;
    }
    let menu = m.context_menu.as_ref().or(m.context_menu_closing.as_ref())?;
    let theme = v.theme;
    let ink = v.ink;
    let in_folder = m.tab().path != MY_PC;
    let has_target = menu.target_path.is_some();
    let target_is_zip = menu
        .target_path
        .as_deref()
        .and_then(|p| m.tab().items.iter().find(|i| i.path == p))
        .is_some_and(FileItem::is_zip);

    let mut actions: Vec<(CtxAction, &'static str, bool)> = Vec::new();
    if has_target {
        actions.push((CtxAction::Open, "Открыть", false));
        actions.push((CtxAction::OpenTerminal, "Открыть терминал", false));
        actions.push((CtxAction::Rename, "Переименовать (F2)", false));
        actions.push((CtxAction::Copy, "Копировать (Ctrl+C)", false));
        actions.push((CtxAction::Cut, "Вырезать (Ctrl+X)", false));
        actions.push((CtxAction::CopyPath, "Копировать путь", false));
        if target_is_zip {
            actions.push((CtxAction::ExtractZip, "Распаковать сюда", false));
        } else {
            actions.push((CtxAction::CompressZip, "Сжать в ZIP", false));
        }
        actions.push((CtxAction::Delete, "Удалить в корзину (Del)", true));
    } else {
        if in_folder {
            actions.push((CtxAction::NewFolder, "Новая папка", false));
            actions.push((CtxAction::NewFile, "Новый файл", false));
            actions.push((CtxAction::Paste, "Вставить (Ctrl+V)", false));
            // The folder itself is a path worth copying too, not only the items inside it.
            actions.push((CtxAction::CopyPath, "Копировать путь папки", false));
        }
        actions.push((CtxAction::OpenTerminal, "Открыть терминал здесь", false));
        actions.push((CtxAction::Refresh, "Обновить (F5)", false));
    }

    let menu_w = 232.0;
    let menu_h = 10.0 + actions.len() as f32 * 32.0;
    let x = menu.x.clamp(8.0, (v.canvas.0 - menu_w - 8.0).max(8.0));
    let y = menu.y.clamp(8.0, (v.canvas.1 - menu_h - 8.0).max(8.0));
    let target = Placement { x, y, w: menu_w, h: menu_h };
    let radius = theme.radius_card.min(16.0);
    let (frame, pose) = v.morph("explorer-context-menu").unwrap_or((
        target,
        MorphPose { clip: Clip { insets: [0.0; 4], radius }, progress: 1.0, opacity: 1.0, wash: 0.0, done: true, open: true },
    ));

    let mut list = col()
        .key("explorer-ctx-content")
        .w(frame.w)
        .h(frame.h)
        .padding(5.0)
        .radius(radius)
        .border(1.0, theme.bg_elevated.alpha(0.18))
        .border_layout()
        .on_press(|_: &mut unidtk_ui::Host| {});

    // The popup's body comes from `clip_el_surface`'s glass layer (`r[shell.one-morph]`): a
    // shader theme paints no slab inside the content, other themes take the theme's
    // `surface_opacity` fill (`r[theme.tokens-only]`).
    if !theme.uses_glass_shader() {
        list = list.fill(v.panel_surface_color_alpha());
    }

    for (idx, (act_kind, label, danger)) in actions.into_iter().enumerate() {
        let icon = ctx_icon(&act_kind);
        list = list.child(
            row()
                .key(format!("hit:exp-ctx-item:{idx}"))
                .w_full()
                .min_h(32.0)
                .px(10.0)
                .py(5.0)
                .gap(8.0)
                .radius(8.0)
                .items_center()
                .hover(theme.bg_elevated.alpha(0.11))
                .on_press(v.on::<Explorer>(move |e, act| e.run_context_action(act_kind.clone(), act)))
                .child(v.svg(icon, 15.0, if danger { theme.status_error } else { ink.alpha(0.8) }))
                .child(
                    text(label.to_string())
                        .font(body_style(theme, 12.0, 400.0))
                        .color(if danger { theme.status_error } else { ink })
                        .single_line(),
                ),
        );
    }
    Some(
        unidtk_ui::surface::clip_el_surface(
            "hit:explorer-ctx",
            frame,
            pose,
            theme,
            &unidtk_ui::widget::SurfaceSpec::popup(theme.panel_surface_color(), radius),
            list,
        )
        .label("Контекстное меню"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_cells_fill_the_whole_row() {
        for width in [240.0f32, 420.0, 664.0, 916.0, 1100.0] {
            let cols = grid_columns(width);
            let cell = grid_cell_width(width, cols);
            let used = 20.0 + cols as f32 * cell + (cols as f32 - 1.0) * GRID_GAP;
            assert!((used - width).abs() < 0.01, "width {width}: cols={cols} cell={cell} used={used}");
        }
    }

    /// (b) While a pane unfold runs, the virtualized rows resolve the previous view — the
    /// snapshotted folder or the previous tab still in the model — not the live tab, so the
    /// old folder stays drawn underneath the clip.
    #[test]
    fn underlay_rows_resolve_the_previous_view_not_the_live_tab() {
        let mut m = Model::default();
        m.tabs.clear();
        let mut old = crate::model::Tab::new(1, "C:\\old".into());
        old.items = vec![FileItem {
            name: "a.txt".into(),
            path: "C:\\old\\a.txt".into(),
            ext: "txt".into(),
            is_dir: false,
            is_hidden: false,
            file_size: None,
            modified_time: None,
            created_time: None,
            modified_raw: 0,
            created_raw: 0,
        }];
        old.scroll_y = 42.0;
        m.tabs.push(old);
        m.tabs.push(crate::model::Tab::new(2, "C:\\new".into()));
        m.active_tab = 1;

        let snapshot = PrevPane::Snapshot(Box::new(m.tabs[0].clone()));
        let tab = pane_row_tab(&m, Some(&snapshot));
        assert_eq!(tab.path, "C:\\old");
        assert_eq!(tab.items.len(), 1);
        assert_eq!(tab.scroll_y, 42.0, "the previous viewport state is preserved");

        let by_index = pane_row_tab(&m, Some(&PrevPane::Tab(0)));
        assert_eq!(by_index.path, "C:\\old");
        assert_eq!(by_index.items.len(), 1);

        let live = pane_row_tab(&m, None);
        assert_eq!(live.path, "C:\\new", "a live render draws the active tab");

        // A stale index (the tab was closed meanwhile) falls back to the live tab.
        let stale = pane_row_tab(&m, Some(&PrevPane::Tab(9)));
        assert_eq!(stale.path, "C:\\new");
    }
}
