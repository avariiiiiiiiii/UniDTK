//! The settings menu (`r[kernel.menu-in-core]`), as `core/ui/menu.js` and `menu.css` build
//! it: the side panel on the right of the desk with "Настройки", the "Стол" and "Вид" tabs,
//! the module settings views and the footer's "Выйти из UniDTK"; the
//! three-line button at the top right that opens it; the sheets that open over it for one
//! widget or one folder. The module's own native crate draws its settings.
//!
//! The menu talks to the kernel through [`MenuHost`]: writes to the desk go as `desk_apply`
//! operations (`r[desk.position-merge]`). The kernel sends command replies back to the UI thread.

use std::collections::HashSet;

use rune::el::{col, el, row, text, El};
use rune::{Color, Shadow, TextEdit, Tx};
use serde_json::Value;

use crate::controls::{self, ButtonKind, Look};
use crate::desk::{Layout, Placement};
use crate::motion::Token;
use crate::settings;
use crate::theme::{scaled, Theme};
use crate::toast::{Action, Toasts};

/// What the menu needs from the host it lives in.
pub trait MenuHost: Sized + 'static {
    fn menu(&mut self) -> &mut Menu;
    fn menu_ref(&self) -> &Menu;
    fn layout(&self) -> Option<&Layout>;
    fn toasts(&mut self) -> &mut Toasts<Self>;
    /// The theme record the desk shows now: the draft while one is being edited.
    fn theme_record(&self) -> Value;
    /// Shows `record` without storing it (a slider being dragged, `setLiveToken`).
    fn preview_theme(&mut self, record: Value);
    /// `desk_apply` with these operations; a failure is reported in a toast.
    fn apply(&mut self, ops: Vec<Value>, tx: &mut Tx);
    /// Any kernel command; `then` runs on the UI thread with the answer.
    fn call(&mut self, cmd: &str, args: Value, then: Box<dyn FnOnce(&mut Self, Result<Value, String>, &mut Tx) + Send>);
    /// [`MenuHost::call`] for a command that runs for seconds, with its own wait.
    fn call_long(&mut self, cmd: &str, args: Value, timeout: std::time::Duration, then: Box<dyn FnOnce(&mut Self, Result<Value, String>, &mut Tx) + Send>) {
        let _ = timeout;
        self.call(cmd, args, then);
    }
    /// Enters arrange mode; the menu reopens when it ends.
    fn enter_arrange(&mut self, tx: &mut Tx);
    /// SVG markup as an image `size` points square, tinted where it says `currentColor`.
    fn svg(&self, markup: &str, size: f32, colour: Color) -> Option<rune::Pixels>;
    /// The desk draws module `id` (its native half is registered): the menu offers only what
    /// changes something on screen.
    fn draws(&self, id: &str) -> bool;
    fn settings_factory(&self, id: &str) -> Option<settings::Factory>;
    /// The jelly grain the desk's cards wear, and the size it covers in points.
    fn grain(&self) -> (&rune::Pixels, (f32, f32));
    /// The Windows icon of a shortcut target, once the kernel has sent it; asking for one
    /// the host does not have queues the request.
    fn shortcut_icon(&self, target: &str, icon: &str) -> Option<rune::Pixels>;
    /// The system colour dialog, on a worker; `then` runs on the UI thread with the choice.
    fn pick_color(&mut self, initial: [u8; 3], then: Box<dyn FnOnce(&mut Self, [u8; 3], &mut Tx) + Send>);
    /// Picks a local file or folder through the shell's in-app picker widget (falling back to
    /// the kernel OS dialog if no picker widget is mounted).
    fn pick_file(
        &mut self,
        _title: &str,
        folder: bool,
        then: Box<dyn FnOnce(&mut Self, Result<Option<String>, String>, &mut Tx) + Send>,
        _tx: &mut Tx,
    ) {
        self.call_long(
            "pick_shortcut_target",
            serde_json::json!({ "folder": folder }),
            std::time::Duration::from_secs(300),
            Box::new(move |state: &mut Self, result, tx: &mut Tx| {
                let mapped = result.map(|val| {
                    val.get("target")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
                then(state, mapped, tx);
            }),
        );
    }
    fn canvas(&self) -> (f32, f32);
    /// Live display safe-area insets `[top, right, bottom, left]` in points (`[0; 4]` on desktop).
    fn safe_insets(&self) -> [f32; 4] {
        [0.0; 4]
    }
    /// The widgets' canvas (`#widgets`), which records are relative to.
    fn desk_size(&self) -> (f32, f32);
    fn arranging(&self) -> bool;
}

pub(crate) enum View {
    Desk,
    Look,
}

/// A value the menu asked the kernel for.
#[derive(Clone, Debug, PartialEq)]
pub enum Loaded<T> {
    Loading,
    Ready(T),
    Failed(String),
    /// A reload failed after a load had worked: the last value, and why the reload did not.
    /// The desk keeps drawing it (a busy kernel used to empty the desk of its folders), and
    /// nothing writes from it: an edit needs [`Loaded::Ready`].
    Stale(T, String),
}

impl<T> Loaded<T> {
    /// The value an edit may start from: only a current one.
    pub fn ready(&self) -> Option<&T> {
        if let Loaded::Ready(value) = self { Some(value) } else { None }
    }

    /// The value the desk draws: the current one, or the last one while a reload fails.
    pub fn shown(&self) -> Option<&T> {
        match self {
            Loaded::Ready(value) | Loaded::Stale(value, _) => Some(value),
            Loaded::Loading | Loaded::Failed(_) => None,
        }
    }

    /// What a failed load or reload leaves: the last value kept as stale, if there was one.
    pub fn failed(self, error: String) -> Self {
        match self {
            Loaded::Ready(value) | Loaded::Stale(value, _) => Loaded::Stale(value, error),
            Loaded::Loading | Loaded::Failed(_) => Loaded::Failed(error),
        }
    }

    /// A load failed, or only a stale value is left: it is worth asking again.
    pub fn needs_reload(&self) -> bool {
        matches!(self, Loaded::Failed(_) | Loaded::Stale(..))
    }
}

/// Right-click context menu anchored to a theme card in the "Вид" strip (`r[shell.one-morph]`).
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeMenu {
    pub id: String,
    pub is_builtin: bool,
    pub morph: crate::surface::Morph,
}

/// Floating dropdown menu open for one widget's variant selector in the "Вид" tab (`r[shell.one-morph]`).
#[derive(Clone, Debug, PartialEq)]
pub struct VariantMenu {
    pub module_id: String,
    pub theme_id: String,
    pub morph: crate::surface::Morph,
}

/// Metadata of an available signed OTA release pushed over the `"ota-state"` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtaUpdateInfo {
    pub version: String,
    pub tag: String,
    pub published_at: String,
    pub notes: String,
    pub size: u64,
}

/// Mirror of kernel `ota_status` / `"ota-state"` rendered in the central Settings menu (`r[kernel.menu-in-core]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtaUiState {
    pub current_version: String,
    pub status: String,
    pub update: Option<OtaUpdateInfo>,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub staged: bool,
    pub message: Option<String>,
    pub auto_check: bool,
    pub last_checked_at: i64,
}

impl Default for OtaUiState {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            status: "idle".into(),
            update: None,
            bytes_done: 0,
            bytes_total: 0,
            staged: false,
            message: None,
            auto_check: true,
            last_checked_at: 0,
        }
    }
}

impl OtaUiState {
    pub fn from_value(v: &Value) -> Self {
        let current_version = v["currentVersion"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_string();
        let status = v["status"].as_str().unwrap_or("idle").to_string();
        let update = v.get("update").and_then(|u| u.as_object()).map(|u| OtaUpdateInfo {
            version: u.get("version").and_then(Value::as_str).unwrap_or_default().to_string(),
            tag: u.get("tag").and_then(Value::as_str).unwrap_or_default().to_string(),
            published_at: u.get("publishedAt").and_then(Value::as_str).unwrap_or_default().to_string(),
            notes: u.get("notes").and_then(Value::as_str).unwrap_or_default().to_string(),
            size: u.get("size").and_then(Value::as_u64).unwrap_or(0),
        });
        Self {
            current_version,
            status,
            update,
            bytes_done: v["bytesDone"].as_u64().unwrap_or(0),
            bytes_total: v["bytesTotal"].as_u64().unwrap_or(0),
            staged: v["staged"].as_bool().unwrap_or(false),
            message: v["message"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
            auto_check: v["autoCheck"].as_bool().unwrap_or(true),
            last_checked_at: v["lastCheckedAt"].as_i64().unwrap_or(0),
        }
    }

    pub fn has_update(&self) -> bool {
        matches!(self.status.as_str(), "available" | "ready")
    }
}

/// The sheet over the menu: one widget's settings, one folder's settings, or kernel OTA updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sheet {
    Widget(String),
    Folder(String),
    Updates,
}

pub struct Menu {
    /// The panel is in the tree: open, or folding back into `hit:menu-button`.
    pub shown: bool,
    pub open: bool,
    /// Surface morph driving the side panel open/close from `hit:menu-button` (`r[motion.clip-morph]`).
    pub panel_morph: Option<crate::surface::Morph>,
    pub(crate) view: View,
    settings_generation: u64,
    /// The sheet open, or `None` while it folds back into its row.
    pub sheet: Option<Sheet>,
    /// The sheet drawn: the open one, or the one folding, with its morph out of the row that
    /// opened it (`openSurface({ origin })`, `r[shell.one-morph]`).
    pub sheet_shown: Option<(Sheet, crate::surface::Morph)>,
    /// Settings session shown inside the open widget sheet (stays drawn while the sheet folds
    /// out, dropped with `sheet_shown`; `active_settings` rejects writes once `sheet` is `None`).
    pub(crate) sheet_settings: Option<settings::Session>,
    /// Where each "Настроить…" row and the panel lie in the window, for the sheet's origin.
    pub rects: std::collections::HashMap<String, [f32; 4]>,
    pub fine_open: bool,
    /// Inline rename active on a custom theme card: `(preset_id, text_edit)`.
    pub theme_rename: Option<(String, TextEdit)>,
    /// Fallback edit buffer for a dismissed theme rename field (prevents panic on late edit events).
    pub(crate) rename_scratch: TextEdit,
    /// Right-click context menu open for a theme card in the top strip.
    pub theme_menu: Option<ThemeMenu>,
    /// Floating dropdown open for one widget's variant selector.
    pub variant_menu: Option<VariantMenu>,
    /// Live horizontal scroll `(offset_x, max_x)` of `menu-theme-strip` for wheel & arrow buttons.
    pub strip_scroll: std::rc::Rc<std::cell::Cell<(f32, f32)>>,
    /// Newly created custom theme id waiting for `desk-layout-changed` so the strip scrolls to "+".
    pub pending_scroll_to_add: Option<String>,
    /// `previousColors`: what "Перемешать цвета" replaced, for its undo.
    pub previous_colors: Option<Value>,
    /// Commands in flight, by control key (`runOnce`): their controls are disabled.
    pub busy: HashSet<String>,
    pub disabled_modules: Loaded<HashSet<String>>,
    /// The modules that declare settings (`settings_specs`): their sheet offers "Настроить…".
    pub setting_modules: Loaded<HashSet<String>>,
    pub folders: Loaded<Vec<Value>>,
    pub missing: HashSet<String>,
    pub creating_folder: bool,
    pub new_folder_name: TextEdit,
    pub new_folder_icon: &'static str,
    /// The folder whose "Из Пуска" list is open, the list, and its search.
    pub start_for: Option<String>,
    pub start_list: Loaded<Vec<Value>>,
    pub start_search: TextEdit,
    pub folder_names: std::collections::HashMap<String, TextEdit>,
    pub item_names: std::collections::HashMap<String, TextEdit>,
    /// The widget row the pointer is over: its card is highlighted on the desk.
    pub highlight: Option<String>,
    /// The body is taller than the panel: it keeps room for the scrollbar
    /// (`scrollbar-width: thin`, 11 px in Chromium), as the page's does. Set from the scroll
    /// view's own report, so it shows from the frame after the content outgrows the panel.
    pub overflow: std::rc::Rc<std::cell::Cell<bool>>,
    /// Latest OTA updater state received from the kernel (`"ota-state"` / `ota_status`).
    pub ota: OtaUiState,
    /// Last update version that triggered a non-blocking notification toast this session.
    pub ota_toasted_version: Option<String>,
}

impl Default for Menu {
    fn default() -> Self {
        Menu {
            shown: false,
            open: false,
            panel_morph: None,
            view: View::Desk,
            settings_generation: 0,
            sheet: None,
            sheet_shown: None,
            sheet_settings: None,
            rects: std::collections::HashMap::new(),
            fine_open: false,
            theme_rename: None,
            rename_scratch: TextEdit::new("").with_input_budget(rune::InputBudget::chars(32).user_input_only()),
            theme_menu: None,
            variant_menu: None,
            strip_scroll: Default::default(),
            pending_scroll_to_add: None,
            previous_colors: None,
            busy: HashSet::new(),
            disabled_modules: Loaded::Loading,
            setting_modules: Loaded::Loading,
            folders: Loaded::Loading,
            missing: HashSet::new(),
            creating_folder: false,
            new_folder_name: TextEdit::new("").with_input_budget(rune::InputBudget::chars(40).user_input_only()),
            new_folder_icon: "folder",
            start_for: None,
            start_list: Loaded::Loading,
            start_search: TextEdit::new(""),
            folder_names: Default::default(),
            item_names: Default::default(),
            highlight: None,
            overflow: Default::default(),
            ota: OtaUiState::default(),
            ota_toasted_version: None,
        }
    }
}

impl Menu {
    pub(crate) fn active_settings(&mut self, generation: u64) -> Option<&mut dyn settings::Settings> {
        if !self.open || self.sheet.is_none() {
            return None;
        }
        match &mut self.sheet_settings {
            Some(session) if session.generation == generation => Some(session.settings.as_mut()),
            _ => None,
        }
    }
}

/// Panel frame and opener button rect (`hit:menu-button`) for the side menu surface morph,
/// shifted clear of display safe-area insets (`[top, right, bottom, left]`) on mobile/tablet
/// while staying at the exact `12 pt` / `18 pt` desktop margins when insets are zero.
pub(crate) fn panel_geometry_with_insets(canvas: (f32, f32), insets: [f32; 4]) -> (Placement, Placement) {
    let top = 12.0_f32.max(insets[0] + 6.0);
    let right = 12.0_f32.max(insets[1] + 6.0);
    let bottom = 12.0_f32.max(insets[2] + 6.0);
    let left = 12.0_f32.max(insets[3] + 6.0);
    let width = (canvas.0 - left - right).min(420.0).max(0.0);
    let height = (canvas.1 - top - bottom).max(0.0);
    let frame = Placement { x: canvas.0 - right - width, y: top, w: width, h: height };
    let opener_top = 18.0_f32.max(insets[0] + 8.0);
    let opener_right = 18.0_f32.max(insets[1] + 10.0);
    let opener = Placement { x: canvas.0 - opener_right - 36.0, y: opener_top, w: 36.0, h: 36.0 };
    (frame, opener)
}

/// Panel frame and opener button rect (`hit:menu-button`) for the side menu surface morph.
#[cfg(test)]
pub(crate) fn panel_geometry(canvas: (f32, f32)) -> (Placement, Placement) {
    panel_geometry_with_insets(canvas, [0.0; 4])
}

/// Opens the menu, or closes it when open (`openMenu` toggles). Reverses smoothly if clicked
/// mid-close (`r[motion.reversal]`). Arrange mode keeps it shut.
pub fn toggle<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    if state.arranging() {
        return;
    }
    if state.menu_ref().open {
        close(state, tx);
        return;
    }
    let (view, tab) = if matches!(state.menu_ref().view, View::Look) {
        (View::Look, "hit:tab:look")
    } else {
        (View::Desk, "hit:tab:desk")
    };
    let theme = Theme::normalize(&state.theme_record());
    let motion = theme.motion();
    let (frame, opener) = panel_geometry_with_insets(state.canvas(), state.safe_insets());
    let now = std::time::Instant::now();
    let menu = state.menu();
    let morph = match menu.panel_morph.take() {
        Some(mut morph) => {
            morph.sync_frame(frame, opener);
            morph.target_radius = theme.radius_surface.min(frame.w.min(frame.h) / 2.0).max(0.0);
            morph.reopen(now);
            morph
        }
        None => crate::surface::Morph::open_popup("menu", &motion, frame, opener, 11.0, theme.radius_surface, now),
    };
    menu.shown = true;
    menu.open = true;
    menu.panel_morph = Some(morph);
    show_view(state, view, tx);
    tx.instant();
    crate::surface::keep_frames(tx);
    // `panel.querySelector(#tab-…).focus()`.
    tx.focus(tab, false);
}

/// Starts the close morph on an open variant dropdown; returns true if one was open.
pub fn close_variant_menu<S: MenuHost>(state: &mut S, tx: &mut Tx) -> bool {
    let menu = state.menu();
    let Some(popup) = menu.variant_menu.as_mut() else {
        return false;
    };
    if !popup.morph.is_open() {
        return false;
    }
    popup.morph.close(std::time::Instant::now());
    tx.instant();
    crate::surface::keep_frames(tx);
    true
}

/// Starts the close morph on an open theme context menu; returns true if one was open.
pub fn close_theme_menu<S: MenuHost>(state: &mut S, tx: &mut Tx) -> bool {
    let menu = state.menu();
    let Some(popup) = menu.theme_menu.as_mut() else {
        return false;
    };
    if !popup.morph.is_open() {
        return false;
    }
    popup.morph.close(std::time::Instant::now());
    tx.instant();
    crate::surface::keep_frames(tx);
    true
}

/// `closeMenu`: folds back into `hit:menu-button` via `surface::Morph`, then leaves the tree.
pub fn close<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    if !state.menu_ref().open {
        return;
    }
    close_theme_menu(state, tx);
    close_variant_menu(state, tx);
    if state.menu_ref().theme_rename.is_some() {
        crate::menu_look::finish_rename(state, true, tx);
    }
    let now = std::time::Instant::now();
    let menu = state.menu();
    menu.open = false;
    // The sheet stays drawn and folds out with the panel (`frame_due` drops it).
    menu.sheet = None;
    menu.highlight = None;
    if let Some(morph) = menu.panel_morph.as_mut() {
        morph.close(now);
    } else {
        menu.shown = false;
    }
    tx.instant();
    crate::surface::keep_frames(tx);
    // `opener.focus()` (`restoreFocus`); in arrange mode the opener is gone and nothing happens.
    tx.focus("hit:menu-button", false);
}

/// `handleMenuEscape`: LIFO dismissal (`r[motion.lifo-stack]`) — dropdown/theme context menu,
/// theme inline rename, sheet, then menu. A second Escape while a popup is already folding
/// finalizes it immediately and closes the next layer.
pub fn escape<S: MenuHost>(state: &mut S, tx: &mut Tx) -> bool {
    if !state.menu_ref().open {
        return false;
    }
    if close_variant_menu(state, tx) {
        return true;
    }
    if state.menu_ref().variant_menu.is_some() {
        state.menu().variant_menu = None;
        tx.instant();
    }
    if close_theme_menu(state, tx) {
        return true;
    }
    if state.menu_ref().theme_menu.is_some() {
        state.menu().theme_menu = None;
        tx.instant();
    }
    if state.menu_ref().theme_rename.is_some() {
        crate::menu_look::finish_rename(state, false, tx);
        return true;
    }
    if state.menu_ref().sheet.is_some() {
        close_sheet(state, tx);
    } else {
        close(state, tx);
        // From the keyboard, so the opener shows its ring (`:focus-visible`).
        tx.focus("hit:menu-button", true);
    }
    true
}

/// Steps every menu surface morph (`panel_morph`, `sheet_shown`, `variant_menu`, `theme_menu`):
/// returns `(running, dropped)` so `shell::poll` keeps drawing while any morph moves and draws
/// one final cleanup frame when a closed surface leaves the tree.
pub fn frame_due<S: MenuHost>(state: &mut S, now: std::time::Instant) -> (bool, bool) {
    let menu = state.menu();
    let mut running = false;
    let mut dropped = false;
    if let Some(morph) = menu.panel_morph.as_ref() {
        let pose = morph.pose(now);
        if pose.done && !morph.is_open() {
            menu.panel_morph = None;
            menu.shown = false;
            menu.open = false;
            menu.sheet_shown = None;
            menu.sheet_settings = None;
            menu.variant_menu = None;
            menu.theme_menu = None;
            dropped = true;
        } else if !pose.done {
            running = true;
        }
    }
    if let Some((_, morph)) = menu.sheet_shown.as_ref() {
        let pose = morph.pose(now);
        if pose.done && !morph.is_open() {
            menu.sheet_shown = None;
            menu.sheet_settings = None;
            dropped = true;
        } else if !pose.done {
            running = true;
        }
    }
    if let Some(popup) = menu.variant_menu.as_ref() {
        let pose = popup.morph.pose(now);
        if pose.done && !popup.morph.is_open() {
            menu.variant_menu = None;
            dropped = true;
        } else if !pose.done {
            running = true;
        }
    }
    if let Some(popup) = menu.theme_menu.as_ref() {
        let pose = popup.morph.pose(now);
        if pose.done && !popup.morph.is_open() {
            menu.theme_menu = None;
            dropped = true;
        } else if !pose.done {
            running = true;
        }
    }
    (running, dropped)
}

/// Opens `sheet` grown out of the element keyed `origin` (its row's "Настроить…"), or out of
/// the middle of the panel when that is not on screen. When `sheet` is a widget that has
/// declared or native settings, loads its settings pane directly inside the sheet.
pub fn open_sheet<S: MenuHost>(state: &mut S, sheet: Sheet, origin: &str, tx: &mut Tx) {
    let theme = Theme::normalize(&state.theme_record());
    let motion = theme.motion();
    let pane: Option<Box<dyn settings::Settings>> = match &sheet {
        Sheet::Widget(id) => {
            let declared = state.menu_ref().setting_modules.shown().is_some_and(|ids| ids.contains(id));
            let live = state.settings_factory(id).map(|make| make());
            match (declared, live) {
                (true, live) => Some(Box::new(crate::settings_pane::Composite {
                    generic: crate::settings_pane::GenericPane::new(id),
                    live,
                })),
                (false, Some(live)) => Some(live),
                (false, None) => None,
            }
        }
        Sheet::Folder(_) | Sheet::Updates => None,
    };
    let menu = state.menu();
    let now = std::time::Instant::now();
    let panel = menu.rects.get("hit:menu").copied().unwrap_or([0.0, 0.0, 420.0, 600.0]);
    let frame = crate::desk::Placement { x: 0.0, y: 0.0, w: panel[2], h: panel[3] };
    let tile = match menu.rects.get(origin) {
        Some(r) => crate::desk::Placement { x: r[0] - panel[0], y: r[1] - panel[1], w: r[2], h: r[3] },
        None => crate::desk::Placement { x: panel[2] * 0.25, y: panel[3] * 0.25, w: panel[2] * 0.5, h: panel[3] * 0.5 },
    };
    let morph = match menu.sheet_shown.take() {
        // The same sheet folding back turns round from where it is.
        Some((shown, mut morph)) if shown == sheet => {
            morph.reopen(now);
            morph
        }
        _ => crate::surface::Morph::open("menu-sheet", &motion, frame, tile, 10.0, theme.radius_surface, now),
    };
    menu.sheet = Some(sheet.clone());
    menu.sheet_shown = Some((sheet, morph));
    let load_generation = if let Some(pane) = pane {
        menu.settings_generation += 1;
        let generation = menu.settings_generation;
        menu.sheet_settings = Some(settings::Session { generation, settings: pane });
        Some(generation)
    } else {
        menu.sheet_settings = None;
        None
    };
    if let Some(generation) = load_generation {
        settings::run(state, generation, tx, |pane, act| pane.load(act));
    }
    tx.instant();
    crate::surface::keep_frames(tx);
    tx.focus("hit:menu-sheet", false);
}

/// Notes where `key` lies, for a sheet that grows out of it; nothing on screen changes.
pub fn remember_rect<S: MenuHost>(state: &mut S, key: &str, rect: [f32; 4], tx: &mut Tx) {
    state.menu().rects.insert(key.to_string(), rect);
    tx.live_only();
}

/// Folds the sheet back into its row (`closeSurface`).
pub fn close_sheet<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    let menu = state.menu();
    menu.sheet = None;
    if let Some((_, morph)) = menu.sheet_shown.as_mut() {
        morph.close(std::time::Instant::now());
    }
    tx.instant();
    crate::surface::keep_frames(tx);
}

/// `showView`: the desk reads its lists again each time it is shown.
pub fn show_view<S: MenuHost>(state: &mut S, view: View, tx: &mut Tx) {
    close_theme_menu(state, tx);
    close_variant_menu(state, tx);
    if state.menu_ref().theme_rename.is_some() {
        crate::menu_look::finish_rename(state, true, tx);
    }
    let desk = matches!(view, View::Desk);
    state.menu().view = view;
    if desk {
        crate::menu_desk::load(state, tx);
    }
}

/// `runOnce`: the control stays disabled while its command is in flight; an error becomes the
/// toast "Не получилось: …".
pub fn run_once<S: MenuHost>(
    state: &mut S,
    key: &str,
    cmd: &str,
    args: Value,
    then: impl FnOnce(&mut S, Value, &mut Tx) + Send + 'static,
) {
    run_once_as(state, key, cmd, args, "Не получилось", then);
}

/// `runOnce` whose error toast starts with `failed` ("Не переименовано", ...).
pub fn run_once_as<S: MenuHost>(
    state: &mut S,
    key: &str,
    cmd: &str,
    args: Value,
    failed: &'static str,
    then: impl FnOnce(&mut S, Value, &mut Tx) + Send + 'static,
) {
    if !state.menu().busy.insert(key.to_string()) {
        return;
    }
    let key = key.to_string();
    state.call(
        cmd,
        args,
        Box::new(move |state: &mut S, result, tx: &mut Tx| {
            state.menu().busy.remove(&key);
            match result {
                Ok(value) => then(state, value, tx),
                Err(error) => error_toast(state, &format!("{failed}: {error}")),
            }
        }),
    );
}

pub fn error_toast<S: MenuHost>(state: &mut S, message: &str) {
    state.toasts().show(message.to_string(), true, None);
}

pub fn undo_toast<S: MenuHost>(state: &mut S, message: String, undo: Action<S>) {
    state.toasts().undo(message, undo);
}

fn panel_border_color(theme: &Theme, look: &Look) -> Color {
    if theme.is_light_surface() && theme.border_opacity <= 0.0 {
        Color::WHITE.alpha(0.75)
    } else {
        look.elev.alpha(theme.border_opacity.max(0.12))
    }
}

/// Interior paint of a panel surface (fill, sheen, grain, inset rim) without outer drop shadows,
/// so the outer drop shadow can live on the unclipped morph window shell.
fn panel_inner_paint<S: MenuHost>(state: &S, panel: El, theme: &Theme, look: &Look, (w, h): (f32, f32)) -> El {
    let hi = Color::WHITE;
    let light = theme.is_light_surface();
    // The wash alpha is the theme's `surfaceOpacity` token. A shader theme paints no opaque
    // fill, sheen or grain here at all — the single GPU lens sibling mounted by `panel`
    // refracts the live scene, so no opaque slab ever covers the glass
    // (`r[theme.tokens-only]`, `r[shell.one-morph]`).
    let glass = theme.uses_glass_shader();
    let fill = theme.panel_surface_color().alpha(theme.surface_opacity);
    let mut panel = if glass { panel } else { panel.fill(fill) };
    if !glass && theme.glass_sheen > 0.0 {
        panel = panel.radial_gradient(
            [0.18, 0.08],
            [1.2 * w, 0.95 * h],
            [(0.0, hi.alpha(theme.glass_sheen * 0.7)), (0.58, hi.alpha(0.0))],
        );
    }
    if !glass && theme.glass_grain > 0.0 {
        let (grain, grain_size) = state.grain();
        let grain_layer = crate::card::tile_grain(
            el().absolute(0.0, 0.0).size(w, h).clip_rounded(theme.radius_surface),
            grain,
            grain_size,
            (0.0, 0.0),
            (w, h),
        );
        panel = panel.child(grain_layer);
    }
    if theme.glass_rim > 0.0 {
        panel = panel.box_shadow(Shadow { y: 1.5, color: hi.alpha(theme.glass_rim * 0.9), inset: true, ..Shadow::default() });
    }
    if !(theme.glass_shadow > 0.0 && light) {
        let rim = if theme.glass_shadow > 0.0 {
            look.elev.alpha(theme.glass_rim * 0.4)
        } else {
            look.elev.alpha(0.08)
        };
        panel = panel.box_shadow(Shadow { y: 1.0, color: rim, inset: true, ..Shadow::default() });
    }
    panel
}

/// Outer drop shadow(s) of a panel surface; when `reserve_only` is true, attaches transparent
/// shadows with the exact same blur/offset geometry so `SetWindowRgn` reserves the full shadow
/// reach once on the fixed-size `hit:menu` wrapper without GPU overdraw or per-frame region churn.
fn panel_outer_shadow(element: El, theme: &Theme, look: &Look, reserve_only: bool) -> El {
    let alpha = |c: Color| if reserve_only { Color::TRANSPARENT } else { c };
    if theme.glass_shadow > 0.0 && theme.is_light_surface() {
        let tint = theme.panel_surface_color();
        let offset = theme.shadow_offset;
        element.box_shadow(Shadow {
            y: offset * 2.0,
            blur: offset * 5.0,
            color: alpha(scaled(tint, 0.4, 1.0, 0.02, theme.glass_shadow * 0.4)),
            ..Shadow::default()
        })
    } else if theme.glass_shadow > 0.0 {
        element
            .box_shadow(Shadow { y: 24.0, blur: 70.0, spread: -6.0, color: alpha(look.scrim.alpha(theme.glass_shadow * 0.65)), ..Shadow::default() })
            .box_shadow(Shadow { y: 12.0, blur: 30.0, spread: -4.0, color: alpha(theme.bg_base.alpha(theme.glass_shadow * 0.35)), ..Shadow::default() })
    } else {
        element.box_shadow(Shadow { y: 28.0, blur: 90.0, color: alpha(look.scrim.alpha(0.8)), ..Shadow::default() })
    }
}

/// The panel's unified paint driven by the elementary v5 tokens (`panel_surface_color`,
/// `glass_sheen`, `glass_grain`, `glass_rim`, `glass_shadow`, `shadow_offset`, `border_opacity`).
fn panel_paint<S: MenuHost>(state: &S, panel: El, theme: &Theme, look: &Look, (w, h): (f32, f32)) -> El {
    let border_col = panel_border_color(theme, look);
    let panel = panel.border(1.0, border_col).border_layout();
    panel_inner_paint(state, panel, theme, look, (w, h))
}

/// `--theme-surface-shadow`: the computed one when the theme has a glass shadow, else the
/// deep drop and the 8 % inner rim.
pub fn surface_shadow(element: El, theme: &Theme, look: &Look) -> El {
    if theme.glass_shadow > 0.0 {
        element
            .box_shadow(Shadow { y: 1.0, color: look.elev.alpha(theme.glass_rim * 0.4), inset: true, ..Shadow::default() })
            .box_shadow(Shadow { y: 24.0, blur: 70.0, spread: -6.0, color: look.scrim.alpha(theme.glass_shadow * 0.65), ..Shadow::default() })
            .box_shadow(Shadow { y: 12.0, blur: 30.0, spread: -4.0, color: theme.bg_base.alpha(theme.glass_shadow * 0.35), ..Shadow::default() })
    } else {
        element
            .box_shadow(Shadow { y: 28.0, blur: 90.0, color: look.scrim.alpha(0.8), ..Shadow::default() })
            .box_shadow(Shadow { y: 1.0, color: look.elev.alpha(0.08), inset: true, ..Shadow::default() })
    }
}

/// Accepts a kernel `"ota-state"` event (or `ota_status` reply), updating the central menu
/// and raising a non-blocking notification toast once per newly discovered release.
pub fn accept_ota_state<S: MenuHost>(state: &mut S, payload: &Value, tx: &mut Tx) -> bool {
    let next = OtaUiState::from_value(payload);
    let changed = state.menu_ref().ota != next;
    let toast_ver = if next.has_update() {
        next.update.as_ref().map(|u| u.version.clone()).filter(|v| !v.is_empty())
    } else {
        None
    };
    state.menu().ota = next;
    if let Some(ver) = toast_ver {
        let already = state.menu_ref().ota_toasted_version.as_deref() == Some(ver.as_str());
        if !already {
            state.menu().ota_toasted_version = Some(ver.clone());
            state.toasts().show(
                format!("Доступно обновление UniDTK v{ver}"),
                false,
                Some((
                    "Открыть".into(),
                    Box::new(|state: &mut S, tx: &mut Tx| open_updates(state, tx)),
                )),
            );
            tx.instant();
            return true;
        }
    }
    if changed {
        tx.instant();
    }
    changed
}

/// Opens the Settings menu directly to the Updates sheet (`r[shell.one-morph]`).
pub fn open_updates<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    if !state.menu_ref().open {
        toggle(state, tx);
    }
    open_sheet(state, Sheet::Updates, "hit:menu-updates", tx);
    state.call(
        "ota_status",
        serde_json::json!({}),
        Box::new(|state: &mut S, result, tx: &mut Tx| {
            if let Ok(val) = result {
                let _ = accept_ota_state(state, &val, tx);
            }
        }),
    );
}

fn format_bytes_mb(bytes: u64) -> String {
    format!("{:.1} МБ", bytes as f64 / (1024.0 * 1024.0))
}

fn format_last_checked(ts: i64) -> String {
    if ts <= 0 {
        return "Ещё не проверялось".into();
    }
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(ts, 0).single() {
        Some(dt) => format!("Проверено {}", dt.format("%d.%m.%Y в %H:%M")),
        None => "Проверено недавно".into(),
    }
}

/// Renders the `"Обновления"` sheet inside the central Settings menu (`r[kernel.menu-in-core]`).
pub fn updates_sheet<S: MenuHost>(
    state: &S,
    look: &Look,
    theme: &Theme,
    width: f32,
    height: f32,
) -> El {
    let ota = &state.menu_ref().ota;
    let (status_title, status_color) = match ota.status.as_str() {
        "checking" => ("Проверка обновлений…".to_string(), look.fg),
        "up_to_date" => ("Установлена актуальная версия".to_string(), look.fg),
        "available" => {
            let ver = ota.update.as_ref().map(|u| u.version.as_str()).unwrap_or("");
            (format!("Доступна версия v{ver}"), look.accent_ink)
        }
        "downloading" => {
            let pct = if ota.bytes_total > 0 {
                ((ota.bytes_done as f64 / ota.bytes_total as f64) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            (
                format!(
                    "Загрузка обновления… {:.0}% ({} / {})",
                    pct,
                    format_bytes_mb(ota.bytes_done),
                    format_bytes_mb(ota.bytes_total)
                ),
                look.accent_ink,
            )
        }
        "ready" => {
            let ver = ota.update.as_ref().map(|u| u.version.as_str()).unwrap_or("");
            (format!("Версия v{ver} готова к установке"), look.accent_ink)
        }
        "installing" => ("Запуск установки и перезапуск…".to_string(), look.accent_ink),
        "error" => ("Не удалось обновить".to_string(), look.status_error),
        _ => ("Обновления не проверялись".to_string(), look.fg.alpha(0.85)),
    };

    let mut card = col()
        .w_full()
        .gap(8.0)
        .padding(14.0)
        .radius(14.0)
        .fill(look.elev.alpha(0.07))
        .border(1.0, look.elev.alpha(0.14))
        .border_layout()
        .child(
            row()
                .w_full()
                .gap(8.0)
                .justify_between()
                .items_center()
                .child(
                    text(format!("UniDTK v{}", ota.current_version))
                        .font(look.display_font(15.0, 600.0))
                        .color(look.fg)
                        .single_line(),
                )
                .child(
                    text(format_last_checked(ota.last_checked_at))
                        .font(look.font(11.0, 400.0))
                        .color(look.fg.alpha(0.65))
                        .single_line(),
                ),
        )
        .child(
            text(status_title)
                .w_full()
                .font(look.font(13.0, 500.0))
                .color(status_color)
                .wrap(),
        );

    if let Some(msg) = ota.message.as_deref() {
        let color = if ota.status == "error" {
            look.status_error
        } else {
            look.fg.alpha(0.75)
        };
        card = card.child(text(msg.to_string()).w_full().font(look.font(12.0, 400.0)).color(color).wrap());
    }

    if ota.status == "downloading" && ota.bytes_total > 0 {
        let frac = (ota.bytes_done as f32 / ota.bytes_total as f32).clamp(0.0, 1.0);
        let track_w = (width - 68.0).max(80.0);
        card = card.child(
            el().w(track_w)
                .h(6.0)
                .radius(3.0)
                .fill(look.elev.alpha(0.16))
                .child(
                    el().absolute(0.0, 0.0)
                        .w((track_w * frac).max(6.0))
                        .h(6.0)
                        .radius(3.0)
                        .fill(theme.accent),
                ),
        );
    }

    if let Some(upd) = ota.update.as_ref() {
        if upd.size > 0 {
            card = card.child(
                text(format!("Размер установщика: {}", format_bytes_mb(upd.size)))
                    .font(look.font(11.5, 400.0))
                    .color(look.fg.alpha(0.72))
                    .single_line(),
            );
        }
        if !upd.notes.trim().is_empty() {
            card = card.child(
                col()
                    .w_full()
                    .mt(4.0)
                    .padding(10.0)
                    .radius(10.0)
                    .fill(look.elev.alpha(0.06))
                    .border(1.0, look.elev.alpha(0.1))
                    .border_layout()
                    .child(
                        text(upd.notes.trim().to_string())
                            .w_full()
                            .font(look.font(12.0, 400.0).lh(12.0 * 1.45))
                            .color(look.fg.alpha(0.85))
                            .wrap(),
                    ),
            );
        }
    }

    let in_flight = matches!(ota.status.as_str(), "checking" | "downloading" | "installing");
    let mut actions = row().w_full().gap(8.0).flex_wrap().pt(4.0);
    match ota.status.as_str() {
        "available" => {
            actions = actions
                .child(controls::button(
                    look,
                    "hit:ota-download".into(),
                    "Скачать обновление",
                    ButtonKind::Primary,
                    |state: &mut S, _tx: &mut Tx| {
                        state.call_long(
                            "ota_download",
                            serde_json::json!({}),
                            std::time::Duration::from_secs(600),
                            Box::new(|state: &mut S, res, tx: &mut Tx| match res {
                                Ok(val) => {
                                    let _ = accept_ota_state(state, &val, tx);
                                }
                                Err(err) => {
                                    state.toasts().show(format!("Ошибка загрузки: {err}"), true, None);
                                    tx.instant();
                                }
                            }),
                        );
                    },
                ))
                .child(controls::button(
                    look,
                    "hit:ota-check".into(),
                    "Проверить",
                    ButtonKind::Quiet,
                    |state: &mut S, _tx: &mut Tx| {
                        state.call_long(
                            "ota_check",
                            serde_json::json!({}),
                            std::time::Duration::from_secs(30),
                            Box::new(|state: &mut S, res, tx: &mut Tx| {
                                if let Ok(val) = res {
                                    let _ = accept_ota_state(state, &val, tx);
                                }
                            }),
                        );
                    },
                ));
        }
        "ready" => {
            // Android hands the APK to the system PackageInstaller (no self-restart);
            // Windows launches the silent NSIS `/S /RELAUNCH` upgrade.
            let install_label = if cfg!(target_os = "android") {
                "Установить обновление"
            } else {
                "Установить и перезапустить"
            };
            actions = actions.child(controls::button(
                look,
                "hit:ota-install".into(),
                install_label,
                ButtonKind::Primary,
                |state: &mut S, _tx: &mut Tx| {
                    state.call_long(
                        "ota_install",
                        serde_json::json!({}),
                        std::time::Duration::from_secs(60),
                        Box::new(|state: &mut S, res, tx: &mut Tx| match res {
                            Ok(val) => {
                                let _ = accept_ota_state(state, &val, tx);
                            }
                            Err(err) => {
                                state.toasts().show(format!("Ошибка установки: {err}"), true, None);
                                tx.instant();
                            }
                        }),
                    );
                },
            ));
        }
        _ => {
            let label = if in_flight {
                "Выполняется…"
            } else {
                "Проверить обновления"
            };
            let btn = controls::button(
                look,
                "hit:ota-check".into(),
                label,
                ButtonKind::Primary,
                |state: &mut S, _tx: &mut Tx| {
                    state.call_long(
                        "ota_check",
                        serde_json::json!({}),
                        std::time::Duration::from_secs(30),
                        Box::new(|state: &mut S, res, tx: &mut Tx| match res {
                            Ok(val) => {
                                let _ = accept_ota_state(state, &val, tx);
                            }
                            Err(err) => {
                                state.toasts().show(format!("Ошибка проверки: {err}"), true, None);
                                tx.instant();
                            }
                        }),
                    );
                },
            );
            actions = actions.child(if in_flight { btn.opacity(0.55).disabled(true) } else { btn });
        }
    }
    card = card.child(actions);

    let auto_on = ota.auto_check;
    let auto_row = row()
        .w_full()
        .gap(12.0)
        .justify_between()
        .items_center()
        .py(12.0)
        .px(14.0)
        .radius(12.0)
        .fill(look.elev.alpha(0.05))
        .border(1.0, look.elev.alpha(0.1))
        .border_layout()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(
                    text("Автопроверка обновлений")
                        .font(look.font(13.0, 500.0))
                        .color(look.fg)
                        .single_line(),
                )
                .child(
                    text("Проверять GitHub Releases каждые 6 часов в фоне")
                        .font(look.font(11.5, 400.0))
                        .color(look.fg.alpha(0.68))
                        .wrap(),
                ),
        )
        .child(controls::switch(
            look,
            "hit:ota-auto-check".into(),
            auto_on,
            move |state: &mut S, _tx: &mut Tx| {
                run_once(
                    state,
                    "ota-auto-check",
                    "ota_config_set",
                    serde_json::json!({ "autoCheck": !auto_on }),
                    |state: &mut S, val, tx: &mut Tx| {
                        let _ = accept_ota_state(state, &val, tx);
                    },
                );
            },
        ));

    let body = col()
        .w_full()
        .gap(12.0)
        .pt(6.0)
        .child(card)
        .child(auto_row)
        .child(controls::note(
            look,
            "Источник: GitHub Releases (avariiiiiiiiii/UniDTK). Каждый релиз проверяется по SHA-256 и подписи Ed25519.",
        ));

    sheet_frame::<S>(state, look, theme, "Обновления", width, height, body)
}

/// The three-line button of the top bar (`#openMenu`, `.action-btn`): 36 px, radius 11, at
/// 18 px from the top right. On hover (220 ms `ease`) its fill turns to 10 % elevated, its
/// border to 18 %, its glyph from 45 % to 85 % ink, and it lifts a point; a press shrinks it
/// to 92 %. Hidden while arranging.
pub fn opener<S: MenuHost>(state: &S, theme: &Theme, canvas: (f32, f32)) -> Option<El> {
    if state.arranging() {
        return None;
    }
    let motion = theme.motion();
    let ease = motion.tween(motion.duration(Token::Transient), crate::motion::EASE);
    let lines = [([3.0, 12.0], [21.0, 12.0]), ([3.0, 6.0], [21.0, 6.0]), ([3.0, 18.0], [21.0, 18.0])];
    let has_update = state.menu_ref().ota.has_update();
    let (_, opener_rect) = panel_geometry_with_insets(canvas, state.safe_insets());
    let mut btn = col().key("hit:menu-button").label("Меню UniDTK")
        .absolute(opener_rect.x, opener_rect.y).size(opener_rect.w, opener_rect.h).radius(11.0)
        .hover_lift(0.0, -1.0).hover_motion(ease, ease)
        .press_scale(0.92)
        .items_center().justify_center();
    if let Some(fx) = crate::surface_chrome::glass_effect_layer(theme, &crate::surface_chrome::SurfaceSpec::tile(theme.bg_base, 11.0)) {
        btn = btn
            .border(1.0, theme.bg_elevated.alpha((theme.border_opacity * 0.75).max(0.12)))
            .hover_border(theme.bg_elevated.alpha(0.28))
            .child(fx.size(opener_rect.w, opener_rect.h));
    } else {
        btn = btn
            .fill(theme.bg_base.alpha(0.78)).border(1.0, theme.bg_elevated.alpha(0.08))
            .hover_fill(theme.bg_elevated.alpha(0.1)).hover_border(theme.bg_elevated.alpha(0.18));
    }
    btn = btn
        .child(
            el().size(18.0, 18.0)
                .child(el().absolute(0.0, 0.0).size(18.0, 18.0).shape(controls::glyph(&lines, theme.fg.alpha(0.65), 2.0)))
                .child(el().absolute(0.0, 0.0).size(18.0, 18.0).shape(controls::glyph(&lines, theme.fg.alpha(0.95), 2.0)).group_opacity(0.0, 1.0)),
        )
        .on_press(|state: &mut S, tx: &mut Tx| toggle(state, tx));
    if has_update {
        btn = btn.child(
            el().absolute(26.0, 4.0)
                .size(7.0, 7.0)
                .radius(3.5)
                .fill(theme.accent)
                .border(1.5, theme.bg_base)
                .inert(),
        );
    }
    Some(btn)
}

/// The panel: right, top and bottom 12 px, `min(420px, 100vw - 24px)` wide, morphing out of
/// `hit:menu-button` via `surface::Morph` (`r[motion.clip-morph]`, `r[shell.one-morph]`).
pub fn panel<S: MenuHost>(state: &S, theme: &Theme, canvas: (f32, f32)) -> Option<El> {
    let morph = state.menu_ref().panel_morph.as_ref()?;
    let now = std::time::Instant::now();
    let pose = morph.pose(now);
    let (frame, _) = panel_geometry_with_insets(canvas, state.safe_insets());
    let width = frame.w;
    let height = frame.h;
    let window = pose.clip.window(frame);
    let look = Look { busy: std::rc::Rc::new(state.menu_ref().busy.clone()), ..Look::panel(theme) };
    let view = &state.menu_ref().view;

    let close_cross = [([18.0, 6.0], [6.0, 18.0]), ([6.0, 6.0], [18.0, 18.0])];
    let header = row().w_full().justify_between().items_center().pl(20.0).pr(16.0).pt(16.0).pb(8.0)
        .child(text("Настройки").font(look.display_font(17.0, 600.0)).color(look.fg).single_line())
        .child(controls::icon_button(&look, "hit:menu-close".into(), "Закрыть (Esc)", &close_cross, 16.0, |state: &mut S, tx: &mut Tx| close(state, tx)));
    let tabs = el().w_full().px(16.0).pb(8.0).child(controls::tabs(
        &look,
        &[("desk", "Стол"), ("look", "Вид")],
        if matches!(view, View::Look) { "look" } else { "desk" },
        |state: &mut S, id: &str, tx: &mut Tx| show_view(state, if id == "look" { View::Look } else { View::Desk }, tx),
    ));
    let overflow = state.menu_ref().overflow.clone();
    let gutter = if overflow.get() { 11.0 } else { 0.0 };
    let pane = match view {
        View::Desk => crate::menu_desk::pane(state, &look),
        View::Look => crate::menu_look::pane(state, &look, gutter),
    };
    let mut body = col().key("menu-body").w_full().grow(1.0).min_h(0.0).scroll(rune::ScrollSpec { stick_bottom: false }).pt(4.0).pb(16.0)
        .on_scroll_offset(move |at: rune::ScrollPos| overflow.set(at.max[1] > 0.5));
    if matches!(view, View::Desk) {
        body = body.pl(16.0).pr(16.0 + gutter);
    }
    let body = body.child(pane);
    let quit = controls::button(&look, "hit:menu-quit".into(), "Выйти из UniDTK", ButtonKind::Quiet, |state: &mut S, _tx: &mut Tx| {
        run_once(state, "menu-quit", "quit_app", serde_json::json!({}), |_, _, _| {});
    });
    let ota = &state.menu_ref().ota;
    let (upd_label, upd_kind) = if ota.status == "ready" {
        let ver = ota.update.as_ref().map(|u| u.version.as_str()).unwrap_or("");
        (format!("Установить v{ver}"), ButtonKind::Primary)
    } else if ota.status == "available" {
        let ver = ota.update.as_ref().map(|u| u.version.as_str()).unwrap_or("");
        (format!("Обновление v{ver}"), ButtonKind::Primary)
    } else {
        (format!("v{} · Обновления", ota.current_version), ButtonKind::Quiet)
    };
    let updates_btn = controls::button(&look, "hit:menu-updates".into(), &upd_label, upd_kind, |state: &mut S, tx: &mut Tx| {
        open_updates(state, tx);
    })
    .on_layout_tx(|state: &mut S, rect: [f32; 4], tx: &mut Tx| remember_rect(state, "hit:menu-updates", rect, tx));
    let footer = el().w_full().px(16.0).pt(10.0).pb(14.0).border_sides([1.0, 0.0, 0.0, 0.0], look.elev.alpha(0.1))
        .child(row().w_full().justify_between().items_center().gap(8.0).child(quit).child(updates_btn));

    // Laid out at full panel size from the first frame; the outer morph window clips it.
    let mut inner = col().w(width).h(height).padding(1.0).child(header);
    inner = panel_inner_paint(state, inner, theme, &look, (width, height));
    inner = inner.child(tabs).child(body).child(footer);
    if let Some((sheet, sheet_morph)) = state.menu_ref().sheet_shown.as_ref() {
        let sheet_pose = sheet_morph.pose(now);
        let sheet_window = sheet_pose.clip.window(sheet_morph.frame);
        inner = inner.child(
            el().absolute(sheet_window.x, sheet_window.y).size(sheet_window.w, sheet_window.h).clip_rounded(sheet_pose.clip.radius)
                .child(el().absolute(-sheet_window.x, -sheet_window.y).size(width, height).child(crate::menu_desk::sheet(state, &look, theme, sheet, width, height))),
        );
    }

    let clipped = el()
        .absolute(0.0, 0.0)
        .size(window.w, window.h)
        .clip_rounded(pose.clip.radius)
        .child(el().absolute(-window.x, -window.y).size(width, height).child(inner));

    let mut shell = el()
        .absolute(window.x, window.y)
        .size(window.w, window.h)
        .radius(pose.clip.radius)
        .opacity(pose.opacity)
        .child(clipped)
        .child(
            el().absolute(0.0, 0.0)
                .size(window.w, window.h)
                .radius(pose.clip.radius)
                .border(1.0, panel_border_color(theme, &look))
                .inert(),
        );
    shell = panel_outer_shadow(shell, theme, &look, false);
    if pose.open {
        shell = shell.on_press(|state: &mut S, tx: &mut Tx| {
            close_theme_menu(state, tx);
            close_variant_menu(state, tx);
            if state.menu_ref().theme_rename.is_some() {
                crate::menu_look::finish_rename(state, true, tx);
            }
        });
    }

    // Constant-size keyed outer wrapper keeps `SetWindowRgn` steady for the entire morph.
    let mut out = el()
        .key("hit:menu")
        .label("Настройки")
        .on_layout_tx(|state: &mut S, rect: [f32; 4], tx: &mut Tx| remember_rect(state, "hit:menu", rect, tx))
        .absolute(frame.x, frame.y)
        .size(width, height);
    // A shader theme's single GPU lens: an unclipped sibling directly under the clipped menu
    // interior, mounted on this constant-size wrapper (which carries no opacity group, so
    // `effect_backdrop` refracts the live scene across the whole morph) at the exact morph
    // window and radius (`r[shell.one-morph]`, `r[motion.clip-morph]`).
    if theme.uses_glass_shader() {
        let spec = crate::surface_chrome::SurfaceSpec::panel(theme.panel_surface_color(), pose.clip.radius);
        if let Some(layer) = crate::surface_chrome::glass_effect_layer(theme, &spec) {
            out = out.child(layer.absolute(window.x, window.y).size(window.w, window.h).opacity(pose.opacity));
        }
    }
    out = out.child(shell);
    out = panel_outer_shadow(out, theme, &look, true);
    if !pose.open {
        // Folding panel lets clicks pass straight through to `hit:menu-button` for instant reversal.
        out = out.inert();
    }
    Some(out)
}

/// Floating right-click context menu for a theme card in the "Вид" strip, rendered as a sibling
/// after `panel` so it is never clipped by the panel or horizontal scroll viewport.
pub fn theme_context_menu<S: MenuHost>(state: &S, theme: &Theme, canvas: (f32, f32)) -> Option<El> {
    if !state.menu_ref().shown {
        return None;
    }
    crate::menu_look::context_menu(state, theme, canvas)
}

/// Floating dropdown menu for one widget's variant selector in the "Вид" tab, rendered as an
/// unclipped sibling after `panel` so `SetWindowRgn` covers it cleanly.
pub fn variant_dropdown_menu<S: MenuHost>(state: &S, theme: &Theme, canvas: (f32, f32)) -> Option<El> {
    if !state.menu_ref().shown {
        return None;
    }
    crate::menu_look::variant_dropdown_menu(state, theme, canvas)
}

/// `shortcutCount`: "1 ярлык", "2 ярлыка", "5 ярлыков".
pub fn shortcut_count(n: usize) -> String {
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        format!("{n} ярлык")
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        format!("{n} ярлыка")
    } else {
        format!("{n} ярлыков")
    }
}

/// A sheet's frame (`.menu-sheet`): the panel's paint over the whole panel, a 15 px title and
/// a close button, its body scrolling.
pub fn sheet_frame<S: MenuHost>(state: &S, look: &Look, theme: &Theme, title: &str, width: f32, height: f32, body: El) -> El {
    let close_cross = [([18.0, 6.0], [6.0, 18.0]), ([6.0, 6.0], [18.0, 18.0])];
    let frame = col().key("hit:menu-sheet").absolute(0.0, 0.0).w(width).h(height).radius(theme.radius_surface)
        .child(
            row().w_full().justify_between().items_center().pl(20.0).pr(16.0).pt(18.0).pb(8.0)
                .child(text(title.to_string()).font(look.display_font(15.0, 600.0)).color(look.fg).single_line())
                .child(controls::icon_button(look, "hit:sheet-close".into(), "Закрыть", &close_cross, 14.0, |state: &mut S, tx: &mut Tx| close_sheet(state, tx))),
        )
        .child(col().w_full().grow(1.0).min_h(0.0).scroll(rune::ScrollSpec { stick_bottom: false }).px(20.0).pb(20.0).child(body));
    panel_paint(state, frame, theme, look, (width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A busy kernel answered the folder reload with a timeout, and the desk drew no
    // folders until the menu was opened again.
    #[test]
    fn a_failed_reload_keeps_the_last_list_for_the_desk_but_not_for_edits() {
        let stale = Loaded::Ready(vec![1, 2]).failed("timeout".into());
        assert_eq!(stale.shown(), Some(&vec![1, 2]), "the desk keeps drawing it");
        assert_eq!(stale.ready(), None, "no edit starts from a stale list");
        assert!(stale.needs_reload());
        let again = stale.failed("timeout again".into());
        assert_eq!(again, Loaded::Stale(vec![1, 2], "timeout again".into()));
        assert_eq!(Loaded::<Vec<u8>>::Loading.failed("x".into()), Loaded::Failed("x".into()));
    }

    #[test]
    fn shortcut_counts_decline_as_russian_does() {
        assert_eq!(shortcut_count(1), "1 ярлык");
        assert_eq!(shortcut_count(3), "3 ярлыка");
        assert_eq!(shortcut_count(11), "11 ярлыков");
        assert_eq!(shortcut_count(22), "22 ярлыка");
        assert_eq!(shortcut_count(0), "0 ярлыков");
    }

    #[test]
    fn ota_ui_state_parses_kernel_payload() {
        let v = serde_json::json!({
            "currentVersion": "0.1.0",
            "status": "available",
            "update": {
                "version": "0.2.0",
                "tag": "v0.2.0",
                "publishedAt": "2026-12-29T12:00:00Z",
                "notes": "Slimmer build + OTA",
                "size": 24_117_248u64
            },
            "bytesDone": 0,
            "bytesTotal": 24_117_248u64,
            "staged": false,
            "autoCheck": true,
            "lastCheckedAt": 1_798_540_000i64
        });
        let st = OtaUiState::from_value(&v);
        assert_eq!(st.current_version, "0.1.0");
        assert!(st.has_update());
        assert_eq!(st.update.as_ref().unwrap().version, "0.2.0");
        assert_eq!(format_bytes_mb(24_117_248), "23.0 МБ");
    }
}
