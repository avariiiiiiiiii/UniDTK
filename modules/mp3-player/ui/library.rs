//! MP3 player Library overlay (`320x330`), Add-URL subview + sync tasks, and unclipped
//! right-click playlist context menu (`overlay_popup`).

use std::time::{SystemTime, UNIX_EPOCH};

use rune::el::{col, el, row, text, Align, El};
use rune::{Color, Key, KeyEvent, SurfaceFit, TextEdit, TextStyle};
use serde_json::{json, Value};
use unidtk_ui::controls::{glyph, readable_on, text_field};
use unidtk_ui::motion::{Token, STANDARD};
use unidtk_ui::surface::{Clip, Pose as MorphPose};
use unidtk_ui::widget::{Act, Placement, Theme, View};

use crate::logic::playlist_name;
use crate::sync_queue::{self, EmptyPlaylist, Queue};
use crate::Player;

pub const POPUP_SIZE: (f32, f32) = (320.0, 330.0);
const HEADER_H: f32 = 48.0;
const BODY_PAD_X: f32 = 10.0;
const BODY_PAD_TOP: f32 = 8.0;
const BODY_PAD_BOTTOM: f32 = 10.0;
const GRID_PAD: f32 = 8.0;
const GRID_GAP: f32 = 10.0;
const TILE_H: f32 = 70.0;
const ADD_FORM_H: f32 = 68.0;

/// Music eighth-note SVG fallback matching `widget.js` line 1744.
const NOTE_SVG: &str = r#"<svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/></svg>"#;

#[derive(Clone, Debug, PartialEq)]
pub struct ContextMenu {
    pub playlist_id: String,
    pub display_name: String,
    pub track_count: u64,
    pub at: (f32, f32),
    pub confirm_delete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineRename {
    pub playlist_id: String,
    pub original_name: String,
}

pub struct LibraryState {
    pub generation: u64,
    pub loading: bool,
    pub error: Option<String>,
    pub playlists: Vec<Value>,
    pub loading_playlist_id: Option<String>,
    pub scroll_y: f32,
    pub add_view: bool,
    pub url_edit: TextEdit,
    pub(crate) queue: Queue,
    queue_needs_library_refresh: bool,
    pub(crate) play_generation: u64,
    pub context_menu: Option<ContextMenu>,
    /// Snapshot drawn while the context menu folds back into its tile/point.
    pub context_menu_closing: Option<ContextMenu>,
    pub rename: Option<InlineRename>,
    pub rename_edit: TextEdit,
}

impl Default for LibraryState {
    fn default() -> Self {
        Self {
            generation: 0,
            loading: false,
            error: None,
            playlists: Vec::new(),
            loading_playlist_id: None,
            scroll_y: 0.0,
            add_view: false,
            url_edit: TextEdit::new(""),
            queue: Queue::default(),
            queue_needs_library_refresh: false,
            play_generation: 0,
            context_menu: None,
            context_menu_closing: None,
            rename: None,
            rename_edit: TextEdit::new(""),
        }
    }
}

impl LibraryState {
    /// Starts folding the playlist context menu into its origin while keeping its snapshot
    /// until the morph finishes.
    pub fn dismiss_context_menu(&mut self, act: &mut Act<'_>) {
        if let Some(menu) = self.context_menu.take() {
            self.context_menu_closing = Some(menu);
            act.close_popup("mp3-context-menu");
        } else {
            self.context_menu_closing = None;
        }
    }

    pub fn open(&mut self, act: &mut Act<'_>) {
        self.add_view = false;
        self.context_menu = None;
        self.context_menu_closing = None;
        self.rename = None;
        self.loading_playlist_id = None;
        self.scroll_y = 0.0;
        self.play_generation = self.play_generation.wrapping_add(1);
        self.queue_needs_library_refresh = false;
        self.refresh_playlists(act);
    }

    pub fn refresh_playlists(&mut self, act: &mut Act<'_>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        if self.playlists.is_empty() {
            self.loading = true;
        }
        self.error = None;
        act.call("list_playlists", json!({}), move |player: &mut Player, result, act| {
            if player.library.generation != generation {
                return;
            }
            player.library.loading = false;
            match result {
                Ok(Value::Array(items)) => {
                    player.library.error = None;
                    for item in &items {
                        player.covers.ensure_playlist(item, act);
                    }
                    player.library.playlists = items;
                    player.library.clamp_scroll(POPUP_SIZE.1);
                }
                Ok(_) => {
                    player.library.playlists.clear();
                    player.library.scroll_y = 0.0;
                }
                Err(err) => {
                    player.library.error = Some(err);
                }
            }
            act.redraw();
        });
    }

    pub fn reset_on_closed(&mut self, act: &mut Act<'_>) {
        self.generation = self.generation.wrapping_add(1);
        self.context_menu = None;
        self.context_menu_closing = None;
        self.rename = None;
        self.add_view = false;
        self.loading_playlist_id = None;
        self.play_generation = self.play_generation.wrapping_add(1);
        self.queue.invalidate_view();
        // Closing the whole popup with the X button bypasses `close_add_view`; a track that
        // committed while the add view was open still has to reach the grid.
        if self.queue_needs_library_refresh {
            self.queue_needs_library_refresh = false;
            self.refresh_playlists(act);
        }
    }

    pub fn open_add_view(&mut self, widget_id: &str, act: &mut Act<'_>) {
        self.dismiss_context_menu(act);
        self.context_menu_closing = None;
        self.rename = None;
        self.add_view = true;
        self.loading_playlist_id = None;
        self.play_generation = self.play_generation.wrapping_add(1);
        self.queue.invalidate_view();
        self.url_edit = TextEdit::new("");
        self.queue.form_error = None;
        self.queue.empty_playlist = None;
        self.queue.scroll = 0.0;
        self.fetch_sync_tasks(act);
        act.tx.focus(format!("hit:mp3-url-input:{widget_id}"), false);
    }

    pub fn open_empty_playlist(
        &mut self,
        playlist_id: &str,
        title: String,
        source: Option<String>,
        act: &mut Act<'_>,
    ) {
        let widget_id = act.id().to_string();
        self.open_add_view(&widget_id, act);
        if let Some(task_id) = self.queue.latest_for_playlist(playlist_id) {
            self.queue.scroll_to(task_id);
        } else {
            self.queue.empty_playlist = Some(EmptyPlaylist {
                playlist_id: playlist_id.to_string(),
                title,
                source,
            });
        }
        act.redraw();
    }

    pub fn close_add_view(&mut self, act: &mut Act<'_>) {
        self.add_view = false;
        self.queue.invalidate_view();
        if self.queue_needs_library_refresh {
            self.queue_needs_library_refresh = false;
            self.refresh_playlists(act);
        }
        act.redraw();
    }

    pub fn receive_sync_tasks(&mut self, tasks: &[Value], library_visible: bool, act: &mut Act<'_>) {
        let (changed, committed) = self.queue.apply(tasks);
        // The empty-card notice is a placeholder until the task row arrives; a late snapshot
        // that carries the task must not leave both on screen.
        self.queue.resolve_empty_playlist();
        if committed && library_visible {
            if self.add_view {
                self.queue_needs_library_refresh = true;
            } else {
                self.refresh_playlists(act);
            }
        }
        if changed && library_visible && self.add_view {
            act.redraw();
        }
    }

    pub fn fetch_sync_tasks(&mut self, act: &mut Act<'_>) {
        let epoch = self.queue.epoch;
        act.call("sync_tasks", json!({}), move |player: &mut Player, result, act| {
            if player.library.queue.epoch != epoch {
                return;
            }
            if let Ok(Value::Array(tasks)) = result {
                let visible = player.popup == Some(crate::ActivePopup::Library);
                player.library.receive_sync_tasks(&tasks, visible, act);
            }
        });
    }

    pub fn submit_sync_url(&mut self, act: &mut Act<'_>) {
        let url = self.url_edit.text.trim().to_string();
        self.submit_source(url, act);
    }

    pub fn submit_source(&mut self, url: String, act: &mut Act<'_>) {
        if self.queue.pending_source.is_some() || url.is_empty() {
            return;
        }
        self.queue.pending_source = Some(url.clone());
        self.queue.form_error = None;
        self.queue.scroll = 0.0;
        let generation = self.queue.view_generation;
        let epoch = self.queue.epoch;
        act.call("sync_url", json!({ "url": url, "name": Value::Null }), move |player: &mut Player, result, act| {
            if player.library.queue.view_generation != generation || player.library.queue.epoch != epoch {
                return;
            }
            player.library.queue.pending_source = None;
            match result {
                Ok(value) => {
                    if player.library.url_edit.text.trim() == url {
                        player.library.url_edit = TextEdit::new("");
                    }
                    player.library.queue.empty_playlist = None;
                    if let Some(id) = value.as_str() {
                        player.library.queue.scroll_to(id.to_string());
                    }
                    player.library.fetch_sync_tasks(act);
                }
                Err(err) => {
                    player.library.queue.set_form_error(&err);
                }
            }
            act.redraw();
        });
        act.redraw();
    }

    pub fn start_rename(&mut self, widget_id: &str, playlist_id: String, display_name: String, act: &mut Act<'_>) {
        self.dismiss_context_menu(act);
        let len = display_name.len();
        let mut edit = TextEdit::new(display_name.clone());
        edit.set_selection(0, len);
        self.rename_edit = edit;
        self.rename = Some(InlineRename { playlist_id: playlist_id.clone(), original_name: display_name });
        act.tx.focus(format!("hit:mp3-rename:{widget_id}:{playlist_id}"), false);
    }

    pub fn finish_rename(&mut self, commit: bool, act: &mut Act<'_>) -> bool {
        let Some(rename) = self.rename.take() else {
            return false;
        };
        let value = self.rename_edit.text.trim().to_string();
        if !commit || value.is_empty() || value == rename.original_name {
            return true;
        }
        let target_name = value.clone();
        act.call("rename_playlist", json!({ "playlistId": rename.playlist_id, "name": value }), move |player: &mut Player, result, act| {
            match result {
                Ok(_) => {
                    act.toast(format!("Плейлист переименован: {target_name}"));
                    player.library.refresh_playlists(act);
                }
                Err(err) => {
                    act.error(format!("Переименовать не удалось: {err}"));
                }
            }
            act.redraw();
        });
        true
    }

    pub fn confirm_delete(&mut self, act: &mut Act<'_>) {
        let Some(menu) = self.context_menu.take() else {
            return;
        };
        self.context_menu_closing = Some(menu.clone());
        act.close_popup("mp3-context-menu");
        let display = menu.display_name.clone();
        act.call("delete_playlist", json!({ "playlistId": menu.playlist_id }), move |player: &mut Player, result, act| {
            match result {
                Ok(_) => {
                    act.toast(format!("Плейлист «{display}» удалён"));
                    player.covers.invalidate_playlists();
                    player.library.refresh_playlists(act);
                }
                Err(err) => {
                    act.error(format!("Удалить не удалось: {err}"));
                }
            }
            act.redraw();
        });
    }

    pub fn max_scroll(&self, popup_h: f32) -> f32 {
        let total_items = self.playlists.len() + 1;
        let rows = (total_items + 2) / 3;
        let content_h = GRID_PAD * 2.0 + rows as f32 * TILE_H + rows.saturating_sub(1) as f32 * GRID_GAP;
        let viewport_h = (popup_h - HEADER_H - BODY_PAD_TOP - BODY_PAD_BOTTOM).max(1.0);
        (content_h - viewport_h).max(0.0)
    }

    pub fn clamp_scroll(&mut self, popup_h: f32) {
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll(popup_h));
    }

    pub fn scroll_by(&mut self, delta: f32, y: f32, popup_h: f32) -> bool {
        if self.add_view {
            if y < HEADER_H + BODY_PAD_TOP + ADD_FORM_H {
                return false;
            }
            return self.queue.scroll_by(-delta * 0.4, queue_viewport(popup_h));
        }
        let max = self.max_scroll(popup_h);
        if max <= 0.0 {
            return false;
        }
        // +120 wheel units = wheel away from user (scroll up => decrease scroll_y).
        let next = (self.scroll_y - delta * 0.4).clamp(0.0, max);
        if (next - self.scroll_y).abs() < 0.25 {
            return false;
        }
        self.scroll_y = next;
        true
    }
}

fn queue_viewport(popup_h: f32) -> f32 {
    (popup_h - HEADER_H - BODY_PAD_TOP - BODY_PAD_BOTTOM - ADD_FORM_H).max(1.0)
}

/// Deterministic Fisher-Yates shuffle seeded from current time (or an explicit seed in tests).
pub fn shuffle_ids(mut ids: Vec<String>, seed: u64) -> Vec<String> {
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    if state == 0 {
        state = 0x517c_c1b7_2722_0a95;
    }
    for i in (1..ids.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = (state as usize) % (i + 1);
        ids.swap(i, j);
    }
    ids
}

/// Picks one random seed index and moves it to the front so AI DJ (and its fallback) starts there.
pub fn pick_ai_dj_seed(mut ids: Vec<String>, seed: u64) -> Vec<String> {
    if ids.len() > 1 {
        let idx = (seed as usize) % ids.len();
        let chosen = ids.remove(idx);
        ids.insert(0, chosen);
    }
    ids
}

pub fn time_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

/// Shared overlay popup container (chrome, header with close button, and body slot) used by
/// both Library and Settings/Graph popups.
pub fn popup_shell(v: &View<'_>, title: &str, desc: &str, body: El, body_pad: [f32; 4]) -> El {
    let theme = v.theme;
    let jelly = theme.is_light_surface();
    let (w, h) = (v.frame.w, v.frame.h);
    let radius = theme.radius_surface;
    let border_col = theme.bg_elevated.alpha(if jelly { 0.16 } else { 0.12 });
    let sep_col = if jelly { v.ink.alpha(0.14) } else { theme.bg_elevated.alpha(0.1) };

    let title_style = TextStyle::new(12.0, 500.0)
        .family(Theme::family(theme.font_display))
        .tracking(0.8)
        .lh(12.0 * 1.2);
    let desc_style = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();

    let cross = [([18.0, 6.0], [6.0, 18.0]), ([6.0, 6.0], [18.0, 18.0])];
    let hover_anim = v.motion.tween(v.motion.duration(Token::Transient), STANDARD);
    let close_btn = col()
        .key(format!("hit:mp3-close:{}", v.id))
        .label("Закрыть")
        .size(28.0, 28.0)
        .radius(14.0)
        .items_center()
        .justify_center()
        .hover(theme.bg_elevated.alpha(0.12))
        .hover_motion(hover_anim, hover_anim)
        .child(el().size(14.0, 14.0).shape(glyph(&cross, v.ink.alpha(0.65), 2.2)))
        .on_press(v.on::<Player>(|p, act| p.close_overlay(act)));

    let header = row()
        .key(format!("hit:mp3-popup-head:{}", v.id))
        .w_full()
        .h(HEADER_H - 1.0)
        .px(16.0)
        .pt(10.0)
        .pb(8.0)
        .items_center()
        .justify_between()
        .child(
            col().child(text(title.to_string()).font(title_style).color(v.ink).single_line()).child(
                text(desc.to_string())
                    .font(desc_style)
                    .color(v.ink.alpha(0.5))
                    .single_line()
                    .mt(2.0),
            ),
        )
        .child(close_btn)
        .on_press(v.on::<Player>(|p, act| p.close_overlay(act)));
    let divider = el().w_full().h(1.0).fill(sep_col);

    let body_wrap = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .pt(body_pad[0])
        .pr(body_pad[1])
        .pb(body_pad[2])
        .pl(body_pad[3])
        .child(body);

    // The shell mounts this overlay through `surface::clip_el_surface`, which already provides
    // the single unclipped refracting glass layer in shader themes (`r[shell.one-morph]`), so
    // the local chrome here only covers the cheap tinted-card path (`r[theme.tokens-only]`).
    let mut shell = el().size(w, h).radius(radius);
    if theme.uses_glass_shader() {
        shell = shell.border(1.0, theme.bg_elevated.alpha(theme.border_opacity.max(0.14)));
    } else {
        shell = shell
            .border(1.0, border_col)
            .fill(theme.surface_wash(v.tint).alpha(theme.surface_opacity));
        if !jelly && theme.blur > 0.0 {
            shell = shell.backdrop_blur(theme.blur.min(12.0));
        }
        if theme.glass_sheen > 0.0 {
            shell = shell.radial_gradient(
                [0.15, 0.0],
                [1.2 * w, 0.7 * h],
                [(0.0, Color::WHITE.alpha(theme.glass_sheen * 0.55)), (0.6, Color::WHITE.alpha(0.0))],
            );
        }
        if theme.glass_rim > 0.0 {
            shell = shell.child(el().absolute(0.0, 0.0).w(w).h(1.5).fill(Color::WHITE.alpha(theme.glass_rim * 0.9)));
        }
        if theme.glass_grain > 0.0 {
            shell = v.tile_grain(shell, (w, h), 1.0);
        }
    }

    // Clicking empty space inside the popup dismisses the playlist context menu if open.
    shell = shell.on_press(v.on::<Player>(|p, act| {
        if p.library.context_menu.is_some() {
            p.library.dismiss_context_menu(act);
            act.redraw();
        }
    }));

    shell.child(col().absolute(0.0, 0.0).size(w, h).child(header).child(divider).child(body_wrap))
}

/// Draws the Library overlay content (grid or Add-URL subview).
pub fn view(player: &Player, v: &View<'_>) -> El {
    let body = if player.library.add_view {
        add_view(player, v)
    } else {
        grid_view(player, v)
    };
    popup_shell(
        v,
        "БИБЛИОТЕКА",
        "Ваши плейлисты",
        body,
        [BODY_PAD_TOP, BODY_PAD_X, BODY_PAD_BOTTOM, BODY_PAD_X],
    )
}

fn grid_view(player: &Player, v: &View<'_>) -> El {
    let theme = v.theme;
    let canvas = v.canvas;
    let jelly = theme.is_light_surface();
    let body_font = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();

    if player.library.loading && player.library.playlists.is_empty() {
        return col()
            .w_full()
            .grow(1.0)
            .items_center()
            .justify_center()
            .child(text("Загрузка плейлистов…").font(body_font).color(v.ink.alpha(0.58)));
    }
    if let Some(ref err) = player.library.error {
        return col()
            .w_full()
            .grow(1.0)
            .px(12.0)
            .items_center()
            .justify_center()
            .child(
                text(format!("Ошибка загрузки плейлистов: {err}"))
                    .font(TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal())
                    .color(v.ink.alpha(0.75))
                    .align(Align::Center)
                    .wrap(),
            );
    }

    let viewport_h = (v.frame.h - HEADER_H - BODY_PAD_TOP - BODY_PAD_BOTTOM).max(1.0);
    let inner_w = (v.frame.w - BODY_PAD_X * 2.0 - GRID_PAD * 2.0).max(1.0);
    let col_w = ((inner_w - GRID_GAP * 2.0) / 3.0).max(48.0);
    let hover_anim = v.motion.tween(v.motion.duration(Token::Transient), STANDARD);
    let tile_fill = if jelly { Color::WHITE.alpha(0.45) } else { theme.bg_elevated.alpha(0.05) };
    let tile_border = if jelly { v.ink.alpha(0.14) } else { theme.bg_elevated.alpha(0.1) };

    let mut tiles: Vec<El> = Vec::with_capacity(player.library.playlists.len() + 1);

    // Tile 0: "Добавить" dashed card.
    let plus = [([12.0, 5.0], [12.0, 19.0]), ([5.0, 12.0], [19.0, 12.0])];
    let add_name_style = TextStyle::new(11.0, 400.0)
        .family(Theme::family(theme.font_body))
        .tracking(0.2)
        .lh_normal();
    let add_tile = col()
        .key(format!("hit:mp3-add-pl:{}", v.id))
        .label("Добавить плейлист")
        .w(col_w)
        .h(TILE_H)
        .items_center()
        .hover_lift(0.0, -2.0)
        .press_scale(0.95)
        .hover_motion(hover_anim, hover_anim)
        .child(
            col()
                .size(48.0, 48.0)
                .radius(10.0)
                .items_center()
                .justify_center()
                .fill(if jelly { Color::WHITE.alpha(0.35) } else { theme.bg_elevated.alpha(0.04) })
                .border(1.0, if jelly { v.ink.alpha(0.28) } else { theme.bg_elevated.alpha(0.28) })
                .border_dash(4.0, 3.0)
                .child(el().size(20.0, 20.0).shape(glyph(&plus, v.ink.alpha(0.85), 2.2))),
        )
        .child(
            text("Добавить")
                .font(add_name_style)
                .color(v.ink.alpha(0.75))
                .single_line()
                .mt(5.0),
        )
        .on_press(v.on::<Player>(|p, act| {
            let id = act.id().to_string();
            p.library.open_add_view(&id, act);
        }));
    tiles.push(add_tile);

    let name_style = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();
    for (idx, playlist) in player.library.playlists.iter().enumerate() {
        let pid = playlist["id"].as_str().unwrap_or_default().to_string();
        let display_name = playlist_name(playlist, idx);
        let track_count = playlist["track_count"].as_u64().unwrap_or(0);
        let loading = player.library.loading_playlist_id.as_deref() == Some(pid.as_str());

        let mut icon_box = col()
            .size(48.0, 48.0)
            .radius(10.0)
            .clip_rounded(10.0)
            .items_center()
            .justify_center()
            .fill(tile_fill)
            .border(1.0, if loading { theme.accent } else { tile_border })
            .child(v.svg(NOTE_SVG, 22.0, v.ink.alpha(0.7)));

        if let Some(path) = player.covers.playlist_path(&pid) {
            if let Some(img) = v.image_file_fit(path, [48.0, 48.0], SurfaceFit::Fill) {
                if img.error().is_none() {
                    icon_box = icon_box.child(
                        el().absolute(0.0, 0.0)
                            .size(48.0, 48.0)
                            .radius(9.0)
                            .pixels_fit(img.pixels(), SurfaceFit::Fill),
                    );
                }
            }
        }

        let is_renaming = player
            .library
            .rename
            .as_ref()
            .is_some_and(|r| r.playlist_id == pid);
        let label_el = if is_renaming {
            let rename_style = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();
            el().w(col_w)
                .mt(4.0)
                .px(4.0)
                .py(2.0)
                .radius(6.0)
                .fill(if jelly { Color::WHITE.alpha(0.85) } else { theme.bg_elevated.alpha(0.08) })
                .border(1.0, if jelly { theme.accent } else { theme.bg_elevated.alpha(0.3) })
                .child(
                    text_field(&player.library.rename_edit, rename_style, v.ink)
                        .single_line()
                        .key(format!("hit:mp3-rename:{}:{pid}", v.id))
                        .on_edit(v.edit::<Player>(|p| &mut p.library.rename_edit))
                        .on_submit(v.on::<Player>(|p, act| {
                            if p.library.finish_rename(true, act) {
                                act.redraw();
                            }
                        }))
                        .on_input_key(v.on_input_key::<Player>(|p, ev: &KeyEvent, act| {
                            if ev.key == Key::Escape {
                                p.library.finish_rename(false, act);
                                act.redraw();
                                return true;
                            }
                            false
                        }))
                        .on_focus_lost(v.on_focus_lost::<Player>(|p, act| {
                            if p.library.finish_rename(true, act) {
                                act.redraw();
                            }
                        })),
                )
        } else {
            col().w(col_w).mt(5.0).items_center().child(
                text(display_name.clone())
                    .font(name_style)
                    .color(v.ink)
                    .w(col_w)
                    .align(Align::Center)
                    .single_line()
                    .truncate(),
            )
        };

        let click_pid = pid.clone();
        let ctx_pid = pid.clone();
        let ctx_name = display_name.clone();
        let mut tile = col()
            .key(format!("hit:mp3-pl:{}:{pid}", v.id))
            .label(format!("{display_name} · {track_count} треков"))
            .w(col_w)
            .h(TILE_H)
            .items_center()
            .radius(8.0)
            .child(icon_box)
            .child(label_el);
        if !is_renaming {
            tile = tile
                .hover(v.ink.alpha(0.07))
                .focusable(true)
                .focus_ring(1.0, 1.0, theme.accent)
                .hover_motion(hover_anim, hover_anim)
                .on_press(v.on::<Player>(move |p, act| {
                    p.library.context_menu = None;
                    p.play_playlist(&click_pid, act);
                }))
                .on_secondary_press_local(v.on_secondary::<Player>(move |p, pt, act| {
                    p.library.finish_rename(false, act);
                    let menu_w = 220.0_f32;
                    let menu_h = 128.0_f32;
                    let x = pt.window_x.clamp(6.0, (canvas.0 - menu_w - 6.0).max(6.0));
                    let y = pt.window_y.clamp(6.0, (canvas.1 - menu_h - 6.0).max(6.0));
                    let target = Placement { x, y, w: menu_w, h: menu_h };
                    let origin = Placement { x: pt.window_x - 10.0, y: pt.window_y - 10.0, w: 20.0, h: 20.0 };
                    let origin = unidtk_ui::surface::project_origin(origin, target);
                    p.library.context_menu_closing = None;
                    p.library.context_menu = Some(ContextMenu {
                        playlist_id: ctx_pid.clone(),
                        display_name: ctx_name.clone(),
                        track_count,
                        at: (pt.window_x, pt.window_y),
                        confirm_delete: false,
                    });
                    act.open_popup("mp3-context-menu", target, origin, 10.0, 14.0);
                    act.redraw();
                }));
        }
        tiles.push(tile);
    }

    let mut grid = col().w_full().padding(GRID_PAD).gap(GRID_GAP);
    let mut iter = tiles.into_iter();
    while iter.len() > 0 {
        let mut line = row().w_full().gap(GRID_GAP);
        for item in iter.by_ref().take(3) {
            line = line.child(item);
        }
        grid = grid.child(line);
    }

    el().w_full()
        .h(viewport_h)
        .clip_rounded(0.0)
        .child(el().w_full().offset(0.0, -player.library.scroll_y).child(grid))
}

fn add_view(player: &Player, v: &View<'_>) -> El {
    let theme = v.theme;
    let jelly = theme.is_light_surface();
    let hover_anim = v.motion.tween(v.motion.duration(Token::Transient), STANDARD);
    let surface_fill = if jelly { Color::WHITE.alpha(0.55) } else { theme.bg_elevated.alpha(0.06) };
    let border_col = if jelly { v.ink.alpha(0.16) } else { theme.bg_elevated.alpha(0.14) };

    let back_arrow = [([19.0, 12.0], [5.0, 12.0]), ([12.0, 19.0], [5.0, 12.0]), ([5.0, 12.0], [12.0, 5.0])];
    let accent_font = TextStyle::new(10.0, 500.0).family(Theme::family(theme.font_display)).lh_normal();
    let title_font = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).tracking(0.3).lh_normal();
    let input_font = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();

    let back_btn = row()
        .key(format!("hit:mp3-add-back:{}", v.id))
        .items_center()
        .gap(5.0)
        .px(9.0)
        .py(5.0)
        .radius(8.0)
        .fill(surface_fill)
        .border(1.0, border_col)
        .hover(if jelly { Color::WHITE.alpha(0.75) } else { theme.bg_elevated.alpha(0.12) })
        .hover_motion(hover_anim, hover_anim)
        .child(el().size(12.0, 12.0).shape(glyph(&back_arrow, v.ink.alpha(0.85), 2.5)))
        .child(text("Назад").font(accent_font).color(v.ink.alpha(0.85)).single_line())
        .on_press(v.on::<Player>(|p, act| p.library.close_add_view(act)));

    let top_row = row()
        .w_full()
        .items_center()
        .justify_between()
        .mb(2.0)
        .child(back_btn)
        .child(text("Загрузки").font(title_font).color(v.ink).single_line());

    let url_input = col()
        .grow(1.0)
        .min_w(0.0)
        .h(32.0)
        .px(10.0)
        .radius(8.0)
        .justify_center()
        .fill(surface_fill)
        .border(1.0, border_col)
        .child(
            text_field(&player.library.url_edit, input_font, v.ink)
                .single_line()
                .placeholder("Ссылка YouTube или YouTube Music", v.ink.alpha(0.6))
                .key(format!("hit:mp3-url-input:{}", v.id))
                .on_edit(v.edit::<Player>(|p| &mut p.library.url_edit))
                .on_submit(v.on::<Player>(|p, act| p.library.submit_sync_url(act)))
                .on_input_key(v.on_input_key::<Player>(|p, ev: &KeyEvent, act| {
                    if ev.key == Key::Escape {
                        p.library.close_add_view(act);
                        act.redraw();
                        return true;
                    }
                    false
                })),
        );

    let submit_fill = if jelly { v.ink } else { theme.bg_elevated.alpha(0.12) };
    let submit_ink = if jelly { readable_on(submit_fill, Color::WHITE) } else { v.ink };
    let mut submit_btn = row()
        .key(format!("hit:mp3-sync-submit:{}", v.id))
        .h(32.0)
        .px(11.0)
        .radius(8.0)
        .items_center()
        .justify_center()
        .fill(submit_fill)
        .border(1.0, if jelly { submit_fill } else { theme.bg_elevated.alpha(0.2) })
        .child(
            text(if player.library.queue.pending_source.is_some() { "…" } else { "Добавить" })
                .font(accent_font)
                .color(submit_ink)
                .single_line(),
        );
    if player.library.queue.pending_source.is_none() {
        submit_btn = submit_btn
            .hover(if jelly { submit_fill.alpha(0.88) } else { theme.bg_elevated.alpha(0.2) })
            .press_scale(0.97)
            .hover_motion(hover_anim, hover_anim)
            .on_press(v.on::<Player>(|p, act| p.library.submit_sync_url(act)));
    }

    let form = col()
        .w_full()
        .h(ADD_FORM_H)
        .px(4.0)
        .gap(5.0)
        .child(top_row)
        .child(row().w_full().gap(6.0).items_center().child(url_input).child(submit_btn));

    col()
        .w_full()
        .child(form)
        .child(sync_queue::view(&player.library.queue, queue_viewport(v.frame.h), v))
}

/// Unclipped floating playlist right-click context menu (`Widget::overlay_popup`) drawn in
/// canvas coordinates above the active overlay. Carries a `hit:` key for `SetWindowRgn`.
pub fn context_menu_popup(player: &Player, v: &View<'_>) -> Option<El> {
    if player.library.context_menu.is_none() && !v.morph_alive("mp3-context-menu") {
        return None;
    }
    let menu = player
        .library
        .context_menu
        .as_ref()
        .or(player.library.context_menu_closing.as_ref())?;
    let theme = v.theme;
    let jelly = theme.is_light_surface();
    let menu_w = 220.0_f32;
    let menu_h = 128.0_f32;
    let x = menu.at.0.clamp(6.0, (v.canvas.0 - menu_w - 6.0).max(6.0));
    let y = menu.at.1.clamp(6.0, (v.canvas.1 - menu_h - 6.0).max(6.0));
    let target = Placement { x, y, w: menu_w, h: menu_h };
    let (frame, pose) = v.morph("mp3-context-menu").unwrap_or((
        target,
        MorphPose {
            clip: Clip { insets: [0.0; 4], radius: 14.0 },
            progress: 1.0,
            opacity: 1.0,
            wash: 0.0,
            done: true,
            open: true,
        },
    ));

    let label_font = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();
    let dim_font = TextStyle::new(11.0, 400.0).family(Theme::family(theme.font_body)).lh_normal();
    let hover_bg = if jelly { Color::WHITE.alpha(0.55) } else { theme.bg_elevated.alpha(0.09) };
    let sep_col = if jelly { v.ink.alpha(0.12) } else { theme.bg_elevated.alpha(0.08) };
    let hover_anim = v.motion.tween(v.motion.duration(Token::Transient), STANDARD);

    let border = if jelly { Color::WHITE.alpha(0.85) } else { theme.bg_elevated.alpha(0.14) };
    let radius = 14.0_f32;

    let mut box_el = col()
        .key(format!("mp3-ctx-menu-content:{}", v.id))
        .w(frame.w)
        .h(frame.h)
        .padding(6.0)
        .radius(radius);
    // Opaque fill only on the cheap tinted-card path: in shader themes `clip_el_surface`
    // mounts the single unclipped glass layer under this menu (`r[shell.one-morph]`).
    if theme.uses_glass_shader() {
        box_el = box_el.border(1.0, theme.bg_elevated.alpha(theme.border_opacity.max(0.14)));
    } else {
        box_el = box_el.fill(v.panel_surface_color_alpha()).border(1.0, border);
    }
    box_el = box_el.on_press(|_: &mut unidtk_ui::Host| {});

    if menu.confirm_delete {
        box_el = box_el
            .child(
                col()
                    .px(10.0)
                    .py(7.0)
                    .gap(2.0)
                    .child(
                        text(format!("Удалить «{}»?", menu.display_name))
                            .font(label_font)
                            .color(v.ink.alpha(0.9))
                            .single_line()
                            .truncate(),
                    )
                    .child(
                        text("Треки и файлы останутся в библиотеке")
                            .font(dim_font)
                            .color(v.ink.alpha(0.5))
                            .wrap(),
                    ),
            )
            .child(el().w_full().h(1.0).my(4.0).fill(sep_col))
            .child(
                el().key(format!("hit:mp3-cm-delete-ok:{}", v.id))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .radius(10.0)
                    .hover(hover_bg)
                    .hover_motion(hover_anim, hover_anim)
                    .child(text("Удалить").font(label_font).color(theme.status_error).single_line())
                    .on_press(v.on::<Player>(|p, act| p.library.confirm_delete(act))),
            )
            .child(
                el().key(format!("hit:mp3-cm-cancel:{}", v.id))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .radius(10.0)
                    .hover(hover_bg)
                    .hover_motion(hover_anim, hover_anim)
                    .child(text("Отмена").font(label_font).color(v.ink.alpha(0.85)).single_line())
                    .on_press(v.on::<Player>(|p, act| {
                        p.library.dismiss_context_menu(act);
                        act.redraw();
                    })),
            );
    } else {
        let rename_id = menu.playlist_id.clone();
        let rename_name = menu.display_name.clone();
        box_el = box_el
            .child(
                col()
                    .px(10.0)
                    .py(7.0)
                    .gap(2.0)
                    .child(text(menu.display_name.clone()).font(label_font).color(v.ink.alpha(0.9)).single_line().truncate())
                    .child(text(format!("{} треков", menu.track_count)).font(dim_font).color(v.ink.alpha(0.45)).single_line()),
            )
            .child(el().w_full().h(1.0).my(4.0).fill(sep_col))
            .child(
                el().key(format!("hit:mp3-cm-rename:{}", v.id))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .radius(10.0)
                    .hover(hover_bg)
                    .hover_motion(hover_anim, hover_anim)
                    .child(text("Переименовать").font(label_font).color(v.ink.alpha(0.85)).single_line())
                    .on_press(v.on::<Player>(move |p, act| {
                        let id = act.id().to_string();
                        p.library.start_rename(&id, rename_id.clone(), rename_name.clone(), act);
                    })),
            )
            .child(
                el().key(format!("hit:mp3-cm-delete:{}", v.id))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .radius(10.0)
                    .hover(hover_bg)
                    .hover_motion(hover_anim, hover_anim)
                    .child(text("Удалить плейлист").font(label_font).color(theme.status_error).single_line())
                    .on_press(v.on::<Player>(|p, act| {
                        if let Some(m) = p.library.context_menu.as_mut() {
                            m.confirm_delete = true;
                        }
                        act.redraw();
                    })),
            );
    }

    Some(unidtk_ui::surface::clip_el_surface(
        format!("hit:mp3-ctx-menu:{}", v.id),
        frame,
        pose,
        theme,
        &unidtk_ui::widget::SurfaceSpec::popup(theme.panel_surface_color(), radius).with_layer_depth(2),
        box_el,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffle_and_seed_helpers_preserve_all_track_ids() {
        let ids: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
        let shuffled = shuffle_ids(ids.clone(), 42);
        assert_eq!(shuffled.len(), ids.len());
        assert_ne!(shuffled, ids);
        let mut sorted = shuffled.clone();
        sorted.sort();
        let mut orig = ids.clone();
        orig.sort();
        assert_eq!(sorted, orig);

        let seeded = pick_ai_dj_seed(ids.clone(), 5);
        assert_eq!(seeded[0], "t5");
        assert_eq!(seeded.len(), ids.len());
    }

    #[test]
    fn library_scroll_clamps_to_grid_overflow() {
        let mut lib = LibraryState::default();
        lib.playlists = (0..14).map(|i| json!({ "id": format!("p{i}"), "name": format!("P{i}") })).collect();
        let max = lib.max_scroll(POPUP_SIZE.1);
        assert!(max > 0.0);
        assert!(lib.scroll_by(-240.0, POPUP_SIZE.1, POPUP_SIZE.1));
        assert!(lib.scroll_y > 0.0 && lib.scroll_y <= max);
        assert!(lib.scroll_by(-10_000.0, POPUP_SIZE.1, POPUP_SIZE.1));
        assert_eq!(lib.scroll_y, max);
        assert!(lib.scroll_by(10_000.0, POPUP_SIZE.1, POPUP_SIZE.1));
        assert_eq!(lib.scroll_y, 0.0);
    }
}
