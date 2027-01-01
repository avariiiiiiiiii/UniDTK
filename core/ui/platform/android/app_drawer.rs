//! Android Launcher App Drawer (`r[shell.one-morph]`, `r[motion.clip-morph]`, `r[theme.tokens-only]`).
//!
//! Renders:
//! - A subtle bottom-center dock trigger pill (`hit:app-drawer-pill`) sitting above the Android
//!   gesture navigation bar.
//! - The full App Drawer sheet (`hit:app-drawer`), clip-morphed cleanly from the pill via
//!   `surface::Morph` using canonical motion tokens (reversible mid-flight, LIFO Escape/Back/outside-click).
//! - Live `TextEdit` search input, scrollable A-Z grid of all installed Android apps with
//!   asynchronously decoded icons, tap to launch, and a clip-morphed per-app action menu
//!   (`hit:app-drawer-ctx`) offering App Info, Uninstall, and Pin to Desk Folder.

#![cfg(target_os = "android")]

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use rune::el::{col, el, row, text, El};
use rune::{Color, Pixels, TextEdit, Tx};
use serde_json::{json, Value};

use crate::controls::Look;
use crate::desk::Placement;
use crate::motion::{Motion, Token, STANDARD};
use crate::surface::{self, Morph};
use crate::theme::Theme;

#[derive(Clone, Debug)]
pub struct AppEntry {
    pub name: String,
    pub package: String,
    pub component: String,
    pub search_key: String,
}

#[derive(Clone, Debug)]
pub struct AppContextMenu {
    pub app: AppEntry,
    pub morph: Morph,
}

pub struct AppDrawer {
    pub morph: Option<Morph>,
    pub context_menu: Option<AppContextMenu>,
    pub search: TextEdit,
    pub apps: Vec<AppEntry>,
    pub loading: bool,
    pub apps_rev: u64,
    pub icons: HashMap<String, Pixels>,
    icons_inflight: HashSet<String>,
    /// Components whose icon the system refused: retrying them every frame would spawn a thread
    /// per app forever, and no later frame could turn the answer into a bitmap.
    icons_failed: HashSet<String>,
    apps_tx: Sender<(u64, Vec<AppEntry>)>,
    apps_rx: Receiver<(u64, Vec<AppEntry>)>,
    icon_tx: Sender<(String, u32, u32, Vec<u8>)>,
    icon_rx: Receiver<(String, u32, u32, Vec<u8>)>,
}

impl Default for AppDrawer {
    fn default() -> Self {
        let (apps_tx, apps_rx) = mpsc::channel();
        let (icon_tx, icon_rx) = mpsc::channel();
        Self {
            morph: None,
            context_menu: None,
            search: TextEdit::new("")
                .with_input_budget(rune::InputBudget::chars(64).user_input_only()),
            apps: Vec::new(),
            loading: false,
            apps_rev: 0,
            icons: HashMap::new(),
            icons_inflight: HashSet::new(),
            icons_failed: HashSet::new(),
            apps_tx,
            apps_rx,
            icon_tx,
            icon_rx,
        }
    }
}

impl AppDrawer {
    pub fn is_open(&self) -> bool {
        self.morph.as_ref().is_some_and(Morph::is_open)
    }

    pub fn is_visible(&self) -> bool {
        self.morph.is_some()
    }

    pub fn has_active_animation(&self, now: Instant) -> bool {
        self.morph.as_ref().is_some_and(|m| !m.pose(now).done)
            || self
                .context_menu
                .as_ref()
                .is_some_and(|c| !c.morph.pose(now).done)
    }

    pub fn pill_rect(canvas: (f32, f32), safe_bottom: f32) -> Placement {
        let w = 156.0_f32.min((canvas.0 - 32.0).max(110.0));
        let h = 38.0;
        let x = ((canvas.0 - w) * 0.5).max(16.0);
        let y = (canvas.1 - safe_bottom - h - 14.0).max(16.0);
        Placement { x, y, w, h }
    }

    pub fn drawer_frame(canvas: (f32, f32), safe_top: f32, safe_bottom: f32) -> Placement {
        let margin_x = 48.0;
        let w = (canvas.0 - margin_x * 2.0).clamp(360.0, 820.0);
        let avail_h = (canvas.1 - safe_top - safe_bottom - 48.0).max(320.0);
        let h = avail_h.min(600.0);
        let x = ((canvas.0 - w) * 0.5).max(16.0);
        let y = (safe_top + (avail_h - h) * 0.5 + 16.0).max(safe_top + 12.0);
        Placement { x, y, w, h }
    }

    pub fn open(
        &mut self,
        canvas: (f32, f32),
        safe_top: f32,
        safe_bottom: f32,
        theme: &Theme,
        motion: &Motion,
        tx: &mut Tx,
    ) {
        let now = Instant::now();
        let frame = Self::drawer_frame(canvas, safe_top, safe_bottom);
        let origin = Self::pill_rect(canvas, safe_bottom);
        let origin_r = origin.h * 0.5;
        let target_r = theme.radius_card.max(16.0);
        if let Some(m) = self.morph.as_mut() {
            m.retarget(motion, frame, origin, origin_r, target_r, now);
            m.reopen(now);
        } else {
            self.morph = Some(Morph::open_popup(
                "app-drawer",
                motion,
                frame,
                origin,
                origin_r,
                target_r,
                now,
            ));
        }
        self.context_menu = None;
        self.request_apps_refresh(false);
        surface::keep_frames(tx);
    }

    pub fn close(&mut self, motion: &Motion, tx: &mut Tx) -> bool {
        let now = Instant::now();
        if let Some(ctx) = self.context_menu.as_mut() {
            if ctx.morph.is_open() {
                ctx.morph.close(now);
                surface::keep_frames(tx);
                return true;
            }
        }
        if let Some(m) = self.morph.as_mut() {
            if m.is_open() {
                let _ = motion;
                m.close(now);
                surface::keep_frames(tx);
                return true;
            }
        }
        false
    }

    pub fn close_all(&mut self, tx: &mut Tx) -> bool {
        let now = Instant::now();
        let mut closed = false;
        if let Some(ctx) = self.context_menu.as_mut() {
            if ctx.morph.is_open() {
                ctx.morph.close(now);
                closed = true;
            }
        }
        if let Some(m) = self.morph.as_mut() {
            if m.is_open() {
                m.close(now);
                closed = true;
            }
        }
        if closed {
            surface::keep_frames(tx);
        }
        closed
    }

    pub fn open_context_menu(
        &mut self,
        app: AppEntry,
        origin: Placement,
        canvas: (f32, f32),
        motion: &Motion,
        tx: &mut Tx,
    ) {
        let now = Instant::now();
        let w = 212.0;
        let h = 114.0;
        let x = (origin.x + origin.w * 0.5 - w * 0.5)
            .clamp(12.0, (canvas.0 - w - 12.0).max(12.0));
        let y = if origin.y + origin.h + h + 12.0 <= canvas.1 {
            origin.y + origin.h + 6.0
        } else {
            (origin.y - h - 6.0).max(12.0)
        };
        let frame = Placement { x, y, w, h };
        let morph = Morph::open_popup("app-drawer-ctx", motion, frame, origin, 10.0, 14.0, now);
        self.context_menu = Some(AppContextMenu { app, morph });
        surface::keep_frames(tx);
    }

    pub fn request_apps_refresh(&mut self, force: bool) {
        let Some(bridge) = unidtk_api::android_bridge::platform() else {
            return;
        };
        let current_rev = bridge.apps_revision();
        if !force && !self.apps.is_empty() && current_rev == self.apps_rev {
            return;
        }
        if self.loading {
            return;
        }
        self.loading = true;
        let tx = self.apps_tx.clone();
        std::thread::Builder::new()
            .name("unidtk-apps-list".into())
            .spawn(move || {
                let rev = bridge.apps_revision();
                let raw = bridge.list_apps_json();
                let mut list = Vec::new();
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) {
                    for item in items {
                        let Some(name) = item.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(component) = item.get("component").and_then(Value::as_str) else {
                            continue;
                        };
                        let package = item
                            .get("packageName")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        list.push(AppEntry {
                            search_key: format!("{} {}", name.to_lowercase(), package.to_lowercase()),
                            name: name.to_string(),
                            package,
                            component: component.to_string(),
                        });
                    }
                }
                let _ = tx.send((rev, list));
            })
            .ok();
    }

    fn request_icon(&mut self, component: &str) {
        if self.icons.contains_key(component)
            || self.icons_inflight.contains(component)
            || self.icons_failed.contains(component)
        {
            return;
        }
        if self.icons_inflight.len() >= 12 {
            return;
        }
        let Some(bridge) = unidtk_api::android_bridge::platform() else {
            return;
        };
        self.icons_inflight.insert(component.to_string());
        let comp = component.to_string();
        let tx = self.icon_tx.clone();
        std::thread::spawn(move || {
            if let Some(bytes) = bridge.app_icon_rgba(&comp, 96) {
                if bytes.len() >= 8 {
                    let w = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    let h = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                    if w > 0 && h > 0 && bytes.len() == 8 + expected {
                        let _ = tx.send((comp, w, h, bytes[8..].to_vec()));
                        return;
                    }
                }
            }
            let _ = tx.send((comp, 0, 0, Vec::new()));
        });
    }

    /// Drains async app-list/icon replies and retires finished closing morphs.
    pub fn poll(&mut self, now: Instant, tx: &mut Tx) -> bool {
        let mut changed = false;
        while let Ok((rev, list)) = self.apps_rx.try_recv() {
            self.apps = list;
            self.apps_rev = rev;
            self.loading = false;
            changed = true;
        }
        while let Ok((comp, w, h, rgba)) = self.icon_rx.try_recv() {
            self.icons_inflight.remove(&comp);
            if w > 0 && h > 0 && !rgba.is_empty() {
                let px = Pixels::new();
                px.set(w, h, rgba);
                self.icons.insert(comp, px);
                changed = true;
            } else {
                self.icons_failed.insert(comp);
            }
        }
        if let Some(m) = self.morph.as_ref() {
            let pose = m.pose(now);
            if !pose.done {
                surface::keep_frames(tx);
                changed = true;
            } else if !pose.open {
                self.morph = None;
                self.context_menu = None;
                changed = true;
            }
        }
        if let Some(c) = self.context_menu.as_ref() {
            let pose = c.morph.pose(now);
            if !pose.done {
                surface::keep_frames(tx);
                changed = true;
            } else if !pose.open {
                self.context_menu = None;
                changed = true;
            }
        }
        // Lazily prefetch icons for every filtered app while the drawer is open. The whole list,
        // not a fixed prefix: with more than 48 installed apps the rest scrolled into view as
        // letter placeholders that never resolved. Concurrency stays bounded on its own —
        // `request_icon` starts at most 12 at a time and refuses repeats, so the next frames fill
        // the rest as earlier replies arrive.
        if self.is_open() {
            let query = self.search.text.trim().to_lowercase();
            let to_load: Vec<String> = self
                .apps
                .iter()
                .filter(|a| query.is_empty() || a.search_key.contains(&query))
                .map(|a| a.component.clone())
                .collect();
            for comp in to_load {
                self.request_icon(&comp);
            }
        }
        changed
    }

    pub fn sync_geometry(&mut self, canvas: (f32, f32), safe_top: f32, safe_bottom: f32) {
        if let Some(m) = self.morph.as_mut() {
            m.sync_frame(
                Self::drawer_frame(canvas, safe_top, safe_bottom),
                Self::pill_rect(canvas, safe_bottom),
            );
        }
    }

    /// Renders the bottom dock trigger pill when the desk is not in arrange mode.
    pub fn view_dock_pill(
        &self,
        theme: &Theme,
        canvas: (f32, f32),
        safe_bottom: f32,
    ) -> El {
        let look = Look::panel(theme);
        let pill = Self::pill_rect(canvas, safe_bottom);
        let hover = look
            .motion
            .tween(look.motion.duration(Token::Hover), STANDARD);
        let radius = pill.h * 0.5;
        let border = if theme.is_light_surface() {
            Color::WHITE.alpha(0.75)
        } else {
            theme.bg_elevated.alpha(0.18)
        };
        let dot_color = look.fg.alpha(0.82);

        // 3x3 Nothing dot-grid icon using pure layout dots.
        let mut dot_grid = col().gap(2.5);
        for _ in 0..3 {
            let mut r = row().gap(2.5);
            for _ in 0..3 {
                r = r.child(el().size(3.0, 3.0).radius(1.5).fill(dot_color));
            }
            dot_grid = dot_grid.child(r);
        }

        // The pill's hover wash is the theme's `surfaceOpacity` token; a shader theme paints
        // no resting fill at all — the single GPU lens sibling under the body refracts the
        // live scene instead (`r[theme.tokens-only]`, `r[shell.one-morph]`).
        let spec = crate::surface_chrome::SurfaceSpec::popup(theme.panel_surface_color(), radius);
        let glass = crate::surface_chrome::glass_effect_layer(theme, &spec);
        let mut body = el().key("hit:app-drawer-pill")
            .label("Приложения")
            .absolute(0.0, 0.0)
            .size(pill.w, pill.h)
            .radius(radius)
            .hover_fill(theme.panel_surface_color().alpha(theme.surface_opacity))
            .hover_motion(hover, hover)
            .border(1.0, border)
            .shadow(6.0, 20.0, look.scrim.alpha(0.28))
            .child(
                row()
                    .w_full()
                    .h_full()
                    .items_center()
                    .justify_center()
                    .gap(9.0)
                    .child(dot_grid)
                    .child(
                        text("Приложения")
                            .font(look.display_font(12.5, 600.0).tracking(0.3))
                            .color(look.fg.alpha(0.92)),
                    ),
            )
            .on_press(|host: &mut crate::shell::Host, tx: &mut Tx| {
                let theme = host.theme();
                let motion = host.motion;
                let canvas = host.canvas;
                let safe_top = host.safe_insets[0];
                let safe_bottom = host.safe_insets[2];
                if host.app_drawer.is_open() {
                    host.app_drawer.close(&motion, tx);
                } else {
                    host.app_drawer
                        .open(canvas, safe_top, safe_bottom, &theme, &motion, tx);
                }
            });
        if glass.is_none() {
            body = body.fill(theme.panel_surface_color().alpha(0.86));
        }
        // The lens sits unclipped under the keyed body, so `El::effect` is never isolated in
        // an offscreen layer; the hit key keeps its exact screen rect for `SetWindowRgn`.
        let mut pill_el = el().absolute(pill.x, pill.y).size(pill.w, pill.h);
        if let Some(layer) = glass {
            pill_el = pill_el.child(layer);
        }
        pill_el.child(body)
    }

    /// Renders the clip-morphed App Drawer sheet and its optional per-app context menu.
    pub fn view_overlay(
        &self,
        theme: &Theme,
        canvas: (f32, f32),
        backdrop: Option<&Pixels>,
    ) -> Option<El> {
        let morph = self.morph.as_ref()?;
        let now = Instant::now();
        let pose = morph.pose(now);
        let frame = morph.frame;
        let look = Look::panel(theme);
        let hover = look
            .motion
            .tween(look.motion.duration(Token::Hover), STANDARD);

        let border = if theme.is_light_surface() {
            Color::WHITE.alpha(0.85)
        } else {
            theme.bg_elevated.alpha(0.16)
        };
        let well_bg = if theme.is_light_surface() {
            Color::WHITE.alpha(0.65)
        } else {
            look.well.alpha(0.55)
        };

        let query = self.search.text.trim().to_lowercase();
        let filtered: Vec<&AppEntry> = self
            .apps
            .iter()
            .filter(|a| query.is_empty() || a.search_key.contains(&query))
            .collect();

        // Header: title, search box, close button.
        let search_field = el()
            .key("hit:app-drawer-search")
            .h(36.0)
            .grow(1.0)
            .radius(10.0)
            .fill(well_bg)
            .border(1.0, border)
            .pl(12.0)
            .pr(12.0)
            .items_center()
            .child(
                crate::controls::text_field(
                    &self.search,
                    look.font(13.5, 400.0),
                    look.fg,
                )
                .single_line()
                .key("hit:app-drawer-search-input")
                .placeholder("Поиск приложений...", look.fg.alpha(0.45))
                .on_edit(|host: &mut crate::shell::Host| &mut host.app_drawer.search),
            );

        let close_btn = el()
            .key("hit:app-drawer-close")
            .label("Закрыть")
            .size(34.0, 34.0)
            .radius(10.0)
            .fill(well_bg)
            .hover_fill(look.accent.alpha(0.22))
            .hover_motion(hover, hover)
            .items_center()
            .justify_center()
            .child(text("×").font(look.font(18.0, 500.0)).color(look.fg))
            .on_press(|host: &mut crate::shell::Host, tx: &mut Tx| {
                host.app_drawer.close_all(tx);
            });

        let header = row()
            .w_full()
            .items_center()
            .gap(10.0)
            .pb(12.0)
            .child(
                text(format!("ПРИЛОЖЕНИЯ · {}", filtered.len()))
                    .font(look.display_font(12.0, 600.0).tracking(0.6))
                    .color(look.fg.alpha(0.75)),
            )
            .child(search_field)
            .child(close_btn);

        // App grid (6 columns on landscape tablet).
        let cols: usize = if frame.w >= 700.0 { 6 } else if frame.w >= 520.0 { 5 } else { 4 };
        let inner_w = (frame.w - 36.0).max(200.0);
        let tile_gap = 8.0;
        let tile_w = ((inner_w - tile_gap * (cols.saturating_sub(1) as f32)) / cols as f32).floor();
        let tile_h = 92.0;

        let mut grid = col().w_full().gap(tile_gap);
        if self.loading && self.apps.is_empty() {
            grid = grid.child(
                el().w_full().pt(48.0).items_center().child(
                    text("Загрузка приложений...")
                        .font(look.font(14.0, 400.0))
                        .color(look.fg.alpha(0.55)),
                ),
            );
        } else if filtered.is_empty() {
            grid = grid.child(
                el().w_full().pt(48.0).items_center().child(
                    text("Ничего не найдено")
                        .font(look.font(14.0, 400.0))
                        .color(look.fg.alpha(0.55)),
                ),
            );
        } else {
            for chunk in filtered.chunks(cols) {
                let mut r = row().w_full().gap(tile_gap);
                for app in chunk.iter() {
                    let app_clone = (*app).clone();
                    let app_ctx = (*app).clone();

                    let icon_el = if let Some(px) = self.icons.get(&app.component) {
                        el().size(46.0, 46.0).radius(12.0).clip_rounded(12.0).pixels(px)
                    } else {
                        let initial = app
                            .name
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_else(|| "?".into());
                        el().size(46.0, 46.0)
                            .radius(12.0)
                            .fill(look.accent.alpha(0.22))
                            .items_center()
                            .justify_center()
                            .child(
                                text(initial)
                                    .font(look.display_font(18.0, 700.0))
                                    .color(look.accent_ink),
                            )
                    };

                    let short_name: String = if app.name.chars().count() > 13 {
                        let mut s: String = app.name.chars().take(12).collect();
                        s.push('…');
                        s
                    } else {
                        app.name.clone()
                    };

                    let tile = el()
                        .key(format!("hit:app-tile:{}", app.component))
                        .label(app.name.clone())
                        .size(tile_w, tile_h)
                        .radius(14.0)
                        .fill(Color::TRANSPARENT)
                        .hover_fill(if theme.is_light_surface() {
                            Color::WHITE.alpha(0.5)
                        } else {
                            look.elev.alpha(0.10)
                        })
                        .hover_motion(hover, hover)
                        .pt(8.0)
                        .pb(6.0)
                        .pl(4.0)
                        .pr(4.0)
                        .child(
                            col()
                                .w_full()
                                .h_full()
                                .items_center()
                                .gap(6.0)
                                .child(icon_el)
                                .child(
                                    text(short_name)
                                        .font(look.font(11.5, 500.0))
                                        .color(look.fg.alpha(0.90)),
                                ),
                        )
                        .on_press(move |host: &mut crate::shell::Host, tx: &mut Tx| {
                            if let Some(bridge) = unidtk_api::android_bridge::platform() {
                                let _ = bridge.launch_app(&app_clone.component);
                            }
                            host.app_drawer.close_all(tx);
                        })
                        .on_secondary_press(move |host: &mut crate::shell::Host, press: rune::PointerPress, tx: &mut Tx| {
                            // Anchor the menu on the finger (window points), not on a row index:
                            // the grid scrolls, so a tile's window rect is only known at press
                            // time. A long press on touch arrives here too
                            // (`runtime/input/touch.rs`), which is how a tablet opens it.
                            let origin = Placement {
                                x: press.x - tile_w * 0.5,
                                y: press.y - tile_h * 0.5,
                                w: tile_w,
                                h: tile_h,
                            };
                            let canvas = host.canvas;
                            let motion = host.motion;
                            host.app_drawer.open_context_menu(
                                app_ctx.clone(),
                                origin,
                                canvas,
                                &motion,
                                tx,
                            );
                        });

                    r = r.child(tile);
                }
                grid = grid.child(r);
            }
        }

        // The viewport is a **column** that grows into the sheet's remaining height, never a row
        // with a fixed height (`r[shell.widget-contract]`, `r[motion.widget-integrity]`): a row
        // (`el()`) inherits `align-items: stretch` (`rune-layout/src/flex/mod.rs`), so Rune
        // stretches the single grid child to the viewport's own height. `Runtime::scroll_overflow`
        // then measures content height == viewport height, `ScrollState::max` stays `0.0`, and
        // `Runtime::drag_scroll_at_axis` refuses the viewport (it requires `max > 0.0`, or
        // `always_bounce`, which this sheet does not set) — a finger swipe panned nothing and the
        // grid stayed put. A column keeps the grid at its content height, so the viewport really
        // scrolls on touch, `Escape`/outside-click order is untouched, and no position or scroll
        // offset is reset by a relayout.
        let scroll_body = col()
            .key("app-drawer-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(rune::ScrollSpec { stick_bottom: false })
            .child(grid);

        // The sheet's wash is the theme's `surfaceOpacity` token; a shader theme paints no
        // fill — the GPU lens sibling mounted on the drawer layer refracts the live scene
        // (`r[theme.tokens-only]`, `r[shell.one-morph]`).
        let mut panel_content = el()
            .size(frame.w, frame.h)
            .pt(16.0)
            .pb(16.0)
            .pl(18.0)
            .pr(18.0)
            .child(
                col()
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .child(header)
                    .child(scroll_body),
            );
        if !theme.uses_glass_shader() {
            panel_content = panel_content.fill(theme.panel_surface_color().alpha(theme.surface_opacity));
        }

        // A shader theme skips the static blurred wallpaper: the GPU lens copies and refracts
        // the live backdrop itself.
        if let Some(bg_px) = backdrop.filter(|_| !theme.uses_glass_shader()) {
            if theme.blur > 0.0 {
                let blurred = el()
                    .absolute(-frame.x, -frame.y)
                    .size(canvas.0, canvas.1)
                    .pixels(bg_px)
                    .inert();
                panel_content = el()
                    .size(frame.w, frame.h)
                    .child(blurred)
                    .child(panel_content);
            }
        }

        // Clip-morphed shell matching `menu_look::morph_popup_shell`.
        let window = pose.clip.window(frame);
        let clipped = el()
            .absolute(0.0, 0.0)
            .size(window.w, window.h)
            .clip_rounded(pose.clip.radius)
            .child(
                el().absolute(-window.x, -window.y)
                    .size(frame.w, frame.h)
                    .child(panel_content),
            );

        let mut shell = el()
            .absolute(window.x, window.y)
            .size(window.w, window.h)
            .radius(pose.clip.radius)
            .opacity(pose.opacity)
            .shadow(16.0, 42.0, look.scrim.alpha(0.38))
            .child(clipped)
            .child(
                el().absolute(0.0, 0.0)
                    .size(window.w, window.h)
                    .radius(pose.clip.radius)
                    .border(1.0, border)
                    .inert(),
            );
        if pose.open {
            shell = shell.on_press(|_: &mut crate::shell::Host| {});
        }

        let mut drawer_layer = el()
            .key("hit:app-drawer")
            .label("Приложения")
            .absolute(frame.x, frame.y)
            .size(frame.w, frame.h);
        // The GPU lens is an unclipped sibling directly under the clipped sheet, mounted on
        // this keyed layer (no ancestor opacity group, so `effect_backdrop` stays live across
        // the whole morph) at the exact morph window and radius
        // (`r[shell.one-morph]`, `r[motion.clip-morph]`).
        if theme.uses_glass_shader() {
            let spec = crate::surface_chrome::SurfaceSpec::panel(theme.panel_surface_color(), pose.clip.radius);
            if let Some(layer) = crate::surface_chrome::glass_effect_layer(theme, &spec) {
                drawer_layer = drawer_layer.child(layer.absolute(window.x, window.y).size(window.w, window.h).opacity(pose.opacity));
            }
        }
        drawer_layer = drawer_layer.child(shell);
        if !pose.open {
            drawer_layer = drawer_layer.inert();
        }

        let mut root = el()
            .key("hit:app-drawer-backdrop")
            .absolute(0.0, 0.0)
            .size(canvas.0, canvas.1)
            .fill(look.scrim.alpha(0.28 * pose.progress))
            .on_press(|host: &mut crate::shell::Host, tx: &mut Tx| {
                let motion = host.motion;
                host.app_drawer.close(&motion, tx);
            })
            .child(drawer_layer);

        if let Some(ctx) = self.context_menu.as_ref() {
            root = root.child(Self::view_context_menu(ctx, theme, &look));
        }

        Some(root)
    }

    fn view_context_menu(ctx: &AppContextMenu, theme: &Theme, look: &Look) -> El {
        let now = Instant::now();
        let pose = ctx.morph.pose(now);
        let frame = ctx.morph.frame;
        let border = if theme.is_light_surface() {
            Color::WHITE.alpha(0.85)
        } else {
            theme.bg_elevated.alpha(0.18)
        };
        let hover = look
            .motion
            .tween(look.motion.duration(Token::Hover), STANDARD);
        let hover_bg = if theme.is_light_surface() {
            Color::WHITE.alpha(0.55)
        } else {
            look.elev.alpha(0.12)
        };

        let app_pin = ctx.app.clone();
        let pkg_info = ctx.app.package.clone();
        let pkg_del = ctx.app.package.clone();

        let item = |key: &'static str, label: &'static str, color: Color| {
            el().key(key)
                .w_full()
                .h(32.0)
                .radius(8.0)
                .pl(12.0)
                .pr(12.0)
                .items_center()
                .hover_fill(hover_bg)
                .hover_motion(hover, hover)
                .child(text(label).font(look.font(13.0, 500.0)).color(color))
        };

        // The menu's wash is the theme's `surfaceOpacity` token; a shader theme paints no fill
        // — the GPU lens sibling under the clipped menu refracts the live scene instead
        // (`r[theme.tokens-only]`, `r[shell.one-morph]`).
        let mut menu_inner = el()
            .size(frame.w, frame.h)
            .pt(6.0)
            .pb(6.0)
            .pl(6.0)
            .pr(6.0)
            .child(
                col()
                    .w_full()
                    .gap(2.0)
                    .child(
                        item("hit:app-ctx-pin", "Добавить в папку", look.fg).on_press(
                            move |host: &mut crate::shell::Host, tx: &mut Tx| {
                                let new_item = json!({
                                    "id": format!("item_{:08x}", crate::theme_record::new_color_seed()),
                                    "name": app_pin.name,
                                    "target": app_pin.component,
                                    "args": "",
                                    "kind": "app",
                                });
                                let mut record = host
                                    .menu
                                    .folders
                                    .ready()
                                    .and_then(|list| list.first())
                                    .cloned()
                                    .unwrap_or_else(|| {
                                        json!({
                                            "id": format!("folder_{:08x}", crate::theme_record::new_color_seed()),
                                            "name": "Приложения",
                                            "icon_svg": crate::menu_desk::folder_icon("folder"),
                                            "items": [],
                                        })
                                    });
                                if let Some(items) = record.get_mut("items").and_then(Value::as_array_mut) {
                                    if !items.iter().any(|it| it["target"] == app_pin.component) {
                                        items.push(new_item);
                                    }
                                }
                                let app_name = app_pin.name.clone();
                                crate::menu::run_once(
                                    host,
                                    "app-drawer-pin",
                                    "save_folder",
                                    json!({ "folder": record }),
                                    move |state: &mut crate::shell::Host, _, _tx: &mut Tx| {
                                        crate::menu_desk::load_folders(state);
                                        state.toasts.show(
                                            format!("Добавлено в папку: {app_name}"),
                                            false,
                                            None,
                                        );
                                    },
                                );
                                host.app_drawer.close_all(tx);
                            },
                        ),
                    )
                    .child(
                        item("hit:app-ctx-info", "О приложении", look.fg).on_press(
                            move |host: &mut crate::shell::Host, tx: &mut Tx| {
                                if let Some(bridge) = unidtk_api::android_bridge::platform() {
                                    let _ = bridge.open_app_info(&pkg_info);
                                }
                                host.app_drawer.close_all(tx);
                            },
                        ),
                    )
                    .child(
                        item("hit:app-ctx-uninstall", "Удалить", look.status_error).on_press(
                            move |host: &mut crate::shell::Host, tx: &mut Tx| {
                                if let Some(bridge) = unidtk_api::android_bridge::platform() {
                                    let _ = bridge.uninstall_app(&pkg_del);
                                }
                                host.app_drawer.close_all(tx);
                            },
                        ),
                    ),
            );
        if !theme.uses_glass_shader() {
            menu_inner = menu_inner.fill(theme.panel_surface_color().alpha(theme.surface_opacity));
        }

        let window = pose.clip.window(frame);
        let clipped = el()
            .absolute(0.0, 0.0)
            .size(window.w, window.h)
            .clip_rounded(pose.clip.radius)
            .child(
                el().absolute(-window.x, -window.y)
                    .size(frame.w, frame.h)
                    .child(menu_inner),
            );

        // The GPU lens is an unclipped sibling directly under the clipped menu, mounted on
        // this keyed layer (no ancestor opacity group, so `effect_backdrop` stays live across
        // the morph) at the exact morph window and radius (`r[shell.one-morph]`).
        let mut out = el().key("hit:app-drawer-ctx")
            .absolute(frame.x, frame.y)
            .size(frame.w, frame.h);
        if theme.uses_glass_shader() {
            let spec = crate::surface_chrome::SurfaceSpec::popup(theme.panel_surface_color(), pose.clip.radius);
            if let Some(layer) = crate::surface_chrome::glass_effect_layer(theme, &spec) {
                out = out.child(layer.absolute(window.x, window.y).size(window.w, window.h).opacity(pose.opacity));
            }
        }
        out.child(
                el().absolute(window.x, window.y)
                    .size(window.w, window.h)
                    .radius(pose.clip.radius)
                    .opacity(pose.opacity)
                    .shadow(10.0, 28.0, look.scrim.alpha(0.35))
                    .child(clipped)
                    .child(
                        el().absolute(0.0, 0.0)
                            .size(window.w, window.h)
                            .radius(pose.clip.radius)
                            .border(1.0, border)
                            .inert(),
                    ),
            )
    }
}
