//! Explorer's native half (`r[modules.vertical-slice]`, `r[shell.widget-contract]`):
//! full-canvas virtualized file manager overlay opened via `Win+E` / `explorer-open` /
//! desk folder shortcuts.

mod icons;
mod model;
mod tabs;
mod view;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rune::el::El;
use rune::{Key, KeyEvent, PointerEvent, TextEdit};
use serde_json::{json, Value};
use unidtk_ui::widget::{Act, FilePickRequest, Init, LocalTime, Placement, View, Widget, WidgetType};

use model::{
    join_child, next_free_name, normalize_input_path, parent_path, sort_items, tab_title,
    unique_copy_name, ContextMenu, CtxAction, DriveInfo, FileItem, Model, PickerMode, PreviewData,
    SearchHit, SortColumn, Tab, ThumbState, UserPlace, ViewMode, MY_PC,
};

const IO_TIMEOUT: Duration = Duration::from_secs(20);
const HASH_TIMEOUT: Duration = Duration::from_secs(60);
const THUMB_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(280);
const THUMB_DEBOUNCE: Duration = Duration::from_millis(35);
const MAX_THUMBS_IN_FLIGHT: usize = 4;
const WHEEL_PX_PER_NOTCH: f32 = 48.0;

#[cfg(windows)]
fn pointer_modifiers() -> (bool, bool) {
    #[link(name = "user32")]
    extern "system" {
        fn GetKeyState(n_virt_key: i32) -> i16;
    }
    const VK_SHIFT: i32 = 0x10;
    const VK_CONTROL: i32 = 0x11;
    unsafe { (GetKeyState(VK_CONTROL) < 0, GetKeyState(VK_SHIFT) < 0) }
}

#[cfg(not(windows))]
fn pointer_modifiers() -> (bool, bool) {
    (false, false)
}

pub static WIDGET: WidgetType = WidgetType {
    id: "explorer",
    events: &["explorer-open"],
    make,
    settings: None,
    overlay_only: true,
};

fn make(_: &Init<'_>) -> Box<dyn Widget> {
    Box::new(Explorer::default())
}

pub struct Explorer {
    pub(crate) model: Rc<RefCell<Model>>,
    pub(crate) address_edit: TextEdit,
    pub(crate) search_edit: TextEdit,
    pub(crate) rename_edit: TextEdit,
    pub(crate) list_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) sidebar_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) preview_offset: Rc<Cell<(f32, f32)>>,
    pub(crate) last_viewport: Cell<(f32, f32)>,
    pub(crate) last_canvas: Cell<(f32, f32)>,
    pub(crate) last_radius: Cell<f32>,
    /// The center pane's box as the last frame laid it out: the target of a tab's transition.
    /// `None` until the overlay has been drawn once, so no transition starts for a box nobody
    /// has seen yet.
    pub(crate) last_pane: Cell<Option<Placement>>,
    /// Where the overlay root and the tab strip's triggers were drawn, so a press unfolds the
    /// pane from the tab it landed on (`r[shell.one-morph]`, `r[motion.clip-morph]`).
    pub(crate) tracks: tabs::Tracked,
    /// The folder view drawn underneath a running pane unfold, so the new pane expands over
    /// the previous one with no blank gap (`r[motion.clip-morph]`).
    pub(crate) prev_pane: RefCell<Option<PrevPane>>,
    is_open: bool,
    bootstrapped: bool,
    search_due: Option<Instant>,
    thumb_due: Option<Instant>,
}

/// The previous folder view kept under a running pane unfold: either the previous tab, still
/// alive in the model at its index, or the previous folder's listing moved out of the tab
/// when a navigation replaced it (moved, never cloned).
#[derive(Debug)]
pub(crate) enum PrevPane {
    Tab(usize),
    Snapshot(Box<crate::model::Tab>),
}

impl Default for Explorer {
    fn default() -> Self {
        Self {
            model: Rc::new(RefCell::new(Model::default())),
            address_edit: TextEdit::new(""),
            search_edit: TextEdit::new(""),
            rename_edit: TextEdit::new(""),
            list_offset: Rc::new(Cell::new((0.0, 0.0))),
            sidebar_offset: Rc::new(Cell::new((0.0, 0.0))),
            preview_offset: Rc::new(Cell::new((0.0, 0.0))),
            last_viewport: Cell::new((720.0, 520.0)),
            last_canvas: Cell::new((1280.0, 720.0)),
            last_radius: Cell::new(14.0),
            last_pane: Cell::new(None),
            tracks: tabs::Tracked::default(),
            prev_pane: RefCell::new(None),
            is_open: false,
            bootstrapped: false,
            search_due: None,
            thumb_due: None,
        }
    }
}

impl Explorer {
    /// Unfolds the center pane from the trigger the user pressed (`r[shell.one-morph]`,
    /// `r[motion.clip-morph]`): the clip starts at that trigger's own drawn rectangle — a tab
    /// pill above the pane, a sidebar row beside it, a folder tile inside it — with no
    /// projection onto the pane's edges, and grows over the canonical `calculateDuration` of
    /// the growth (`r[motion.no-hardcoded-ms]`, obeying reduced motion). A press that arrives
    /// while the previous unfold still runs turns from the live clip instead of restarting
    /// (`r[motion.reversal]`), which is what keeps A -> B -> C smooth.
    fn pane_transition(&mut self, trigger: &str, act: &mut Act<'_>) {
        let Some(target) = self.last_pane.get() else { return };
        let raw_origin = tabs::pane_origin(self.tracks.local(trigger));
        // Project off-pane triggers (tab pills, `+`, sidebar places) onto the nearest pane edge
        // while keeping in-pane folder tiles, rows, and drive cards at their exact drawn rect
        // (`r[motion.clip-morph]`).
        let origin = unidtk_ui::surface::project_origin(raw_origin, target);
        act.open_unfold(tabs::PANE_KEY, target, origin, tabs::TAB_RADIUS.max(10.0), 0.0);
    }

    /// Navigates with the pane unfolding from the pressed trigger's own drawn rect — a
    /// sidebar place or drive — over the previous folder view (`r[motion.clip-morph]`).
    fn navigate_from(&mut self, trigger: &str, raw_path: String, act: &mut Act<'_>) {
        if self.tracks.local(trigger).is_some() {
            self.pane_transition(trigger, act);
        }
        self.navigate(raw_path, act);
    }

    fn open_for_path(&mut self, raw_path: &str, act: &mut Act<'_>) {
        self.open_for_path_inner(raw_path, true, (1120.0, 680.0), act);
    }

    fn open_for_path_inner(
        &mut self,
        raw_path: &str,
        clear_picker: bool,
        size: (f32, f32),
        act: &mut Act<'_>,
    ) {
        let mut target = normalize_input_path(raw_path);
        {
            let mut m = self.model.borrow_mut();
            if clear_picker && m.picker.take().is_some() {
                m.bump();
            }
            if target != MY_PC && std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file()) {
                m.pending_reveal_file = Some(target.clone());
                target = parent_path(&target);
            } else {
                m.pending_reveal_file = None;
            }
        }
        if !self.is_open || !clear_picker {
            self.is_open = true;
            act.open_canvas_overlay(size);
        }
        if !self.bootstrapped {
            self.bootstrapped = true;
            self.load_initial(if target == MY_PC { None } else { Some(target) }, act);
        } else if target != MY_PC {
            self.open_or_switch_tab(target, act);
        } else {
            self.refresh_sidebar(act);
            let cur = self.model.borrow().tab().path.clone();
            if cur != MY_PC {
                self.scan_active(act);
            }
        }
        act.redraw();
    }

    pub(crate) fn confirm_picker(&mut self, chosen: Option<String>, act: &mut Act<'_>) {
        let pick_id = {
            let mut m = self.model.borrow_mut();
            let Some(picker) = m.picker.take() else { return };
            m.bump();
            picker.id
        };
        self.clear_transient();
        self.is_open = false;
        act.complete_file_pick(pick_id, chosen);
        act.redraw();
    }

    pub(crate) fn confirm_current_pick(&mut self, act: &mut Act<'_>) {
        let candidate = self.model.borrow().picker_candidate();
        if let Some(path) = candidate {
            self.confirm_picker(Some(path), act);
        }
    }

    pub(crate) fn cancel_current_pick(&mut self, act: &mut Act<'_>) {
        self.confirm_picker(None, act);
    }

    pub(crate) fn close_overlay(&mut self, act: &mut Act<'_>) {
        if self.model.borrow().picker.is_some() {
            self.cancel_current_pick(act);
            return;
        }
        self.clear_transient();
        self.last_pane.set(None);
        {
            let mut m = self.model.borrow_mut();
            m.thumbs.clear();
            m.thumbs.shrink_to_fit();
            m.thumbs_in_flight = 0;
            m.preview = None;
            m.search_results.clear();
            m.search_results.shrink_to_fit();
            m.bump();
        }
        self.is_open = false;
        act.close();
        act.redraw();
    }

    fn clear_transient(&mut self) {
        let mut m = self.model.borrow_mut();
        m.context_menu_closing = None;
        m.context_menu = None;
        m.renaming_path = None;
        m.editing_address = false;
        if m.search_indexed_root.is_some() {
            m.search_indexed_root = None;
        }
        m.bump();
    }

    fn load_initial(&mut self, open_target: Option<String>, act: &mut Act<'_>) {
        self.refresh_sidebar(act);
        act.call::<Explorer>("explorer_sort_get", json!({}), |e, res, act| {
            if let Ok(val) = res {
                if let Some(arr) = val.as_array() {
                    let col = arr.first().and_then(Value::as_str).unwrap_or("name");
                    let asc = arr.get(1).and_then(Value::as_bool).unwrap_or(true);
                    let mut m = e.model.borrow_mut();
                    m.sort_col = SortColumn::parse(col);
                    m.sort_asc = asc;
                    m.resort_active();
                    act.redraw();
                }
            }
        });
        act.call::<Explorer>("explorer_tabs_get", json!({}), move |e, res, act| {
            let saved: Vec<(String, String)> = res
                .ok()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            {
                let mut m = e.model.borrow_mut();
                m.tabs_restored = true;
                if !saved.is_empty() {
                    m.tabs.clear();
                    for (path, title) in saved {
                        let id = m.next_tab_id;
                        m.next_tab_id += 1;
                        let mut tab = Tab::new(id, normalize_input_path(&path));
                        if !title.is_empty() {
                            tab.title = title;
                        }
                        m.tabs.push(tab);
                    }
                    m.active_tab = 0;
                }
                m.bump();
            }
            if let Some(target) = open_target {
                e.open_or_switch_tab(target, act);
            } else {
                e.scan_active(act);
            }
            act.redraw();
        });
    }

    fn refresh_sidebar(&mut self, act: &mut Act<'_>) {
        act.call::<Explorer>("get_user_places", json!({}), |e, res, act| {
            if let Ok(Value::Array(arr)) = res {
                let places: Vec<UserPlace> = arr.iter().filter_map(UserPlace::from_json).collect();
                let mut m = e.model.borrow_mut();
                m.places = places;
                m.bump();
                act.redraw();
            }
        });
        // Non-blocking fast drive-letter seed before full capacity scan (#179).
        act.call::<Explorer>("get_raw_drives", json!({}), |e, res, act| {
            if let Ok(Value::Array(arr)) = res {
                let mut m = e.model.borrow_mut();
                if m.drives.is_empty() {
                    m.drives = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|p| DriveInfo {
                            display: format!("Диск ({})", p.trim_end_matches('\\')),
                            path: p.to_string(),
                            is_removable: false,
                            total_space: None,
                            free_space: None,
                        })
                        .collect();
                    m.bump();
                    act.redraw();
                }
            }
        });
        act.call_within::<Explorer>("get_drives", json!({}), IO_TIMEOUT, |e, res, act| {
            let mut m = e.model.borrow_mut();
            m.drives_loaded = true;
            if let Ok(Value::Array(arr)) = res {
                m.drives = arr.iter().filter_map(DriveInfo::from_json).collect();
            }
            m.bump();
            act.redraw();
        });
    }

    fn save_tabs(&self, act: &mut Act<'_>) {
        let m = self.model.borrow();
        if !m.tabs_restored {
            return;
        }
        let pairs: Vec<(String, String)> = m
            .tabs
            .iter()
            .map(|t| (t.path.clone(), t.title.clone()))
            .collect();
        act.send("explorer_tabs_set", json!({ "tabs": pairs }));
    }

    fn open_or_switch_tab(&mut self, target: String, act: &mut Act<'_>) {
        let existing = {
            let m = self.model.borrow();
            m.tabs
                .iter()
                .position(|t| t.path.eq_ignore_ascii_case(&target))
        };
        if let Some(idx) = existing {
            self.switch_tab(idx, act);
        } else {
            self.add_tab(target, act);
        }
    }

    pub(crate) fn add_tab(&mut self, path: String, act: &mut Act<'_>) {
        let norm = normalize_input_path(&path);
        {
            let mut m = self.model.borrow_mut();
            // The previous tab stays drawn under the unfold from the `+` the user pressed.
            *self.prev_pane.borrow_mut() = Some(PrevPane::Tab(m.active_tab));
            let id = m.next_tab_id;
            m.next_tab_id += 1;
            m.tabs.push(Tab::new(id, norm));
            m.active_tab = m.tabs.len() - 1;
            m.selected.clear();
            m.focus_path = None;
            m.anchor_path = None;
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
            m.renaming_path = None;
            m.editing_address = false;
            m.bump();
        }
        self.list_offset.set((0.0, 0.0));
        act.tx.scroll_to_y("explorer-list-scroll", 0.0);
        // The new tab takes the place of the `+` the user pressed, so the pane unfolds from there.
        self.pane_transition(tabs::TAB_ADD_KEY, act);
        self.save_tabs(act);
        self.scan_active(act);
        act.redraw();
    }

    pub(crate) fn switch_tab(&mut self, idx: usize, act: &mut Act<'_>) {
        let (scroll_y, tab_id) = {
            let mut m = self.model.borrow_mut();
            if idx >= m.tabs.len() {
                return;
            }
            let cur_y = self.list_offset.get().0;
            // The tab being left stays drawn under the unfold from the pressed tab pill.
            *self.prev_pane.borrow_mut() = Some(PrevPane::Tab(m.active_tab));
            m.tab_mut().scroll_y = cur_y;
            m.active_tab = idx;
            m.selected.clear();
            m.focus_path = None;
            m.anchor_path = None;
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
            m.renaming_path = None;
            m.editing_address = false;
            m.search_active = false;
            m.search_query.clear();
            m.bump();
            (m.tab().scroll_y, m.tab().id)
        };
        self.search_edit.replace_text("");
        self.list_offset.set((scroll_y, 0.0));
        act.tx.scroll_to_y("explorer-list-scroll", scroll_y);
        self.pane_transition(&tabs::tab_key(tab_id), act);
        self.scan_active(act);
        act.redraw();
    }

    pub(crate) fn close_tab(&mut self, idx: usize, act: &mut Act<'_>) {
        let (switch_to, closed) = {
            let mut m = self.model.borrow_mut();
            if idx >= m.tabs.len() {
                return;
            }
            let was_active = m.active_tab == idx;
            let closed = m.tabs[idx].id;
            if m.tabs.len() == 1 {
                let id = m.next_tab_id;
                m.next_tab_id += 1;
                m.tabs[0] = Tab::new(id, MY_PC.to_string());
                m.active_tab = 0;
            } else {
                m.tabs.remove(idx);
                if m.active_tab >= m.tabs.len() {
                    m.active_tab = m.tabs.len() - 1;
                }
            }
            m.selected.clear();
            m.focus_path = None;
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
            m.renaming_path = None;
            m.bump();
            // Only a closed active tab changes what the pane shows, and then it unfolds from
            // the neighbour the user is left on.
            (was_active.then(|| m.tab().id), closed)
        };
        self.tracks.forget(&tabs::tab_key(closed));
        // The closed tab leaves the model, so no previous-view underlay outlives it.
        self.prev_pane.borrow_mut().take();
        if let Some(id) = switch_to {
            self.pane_transition(&tabs::tab_key(id), act);
        }
        self.save_tabs(act);
        self.scan_active(act);
        act.redraw();
    }

    /// Moves the previous folder's listing out of the tab into the underlay snapshot (moved,
    /// never cloned) when a navigation to `target` replaces it, so the view can keep drawing
    /// the previous folder under a running pane unfold.
    fn snapshot_prev_pane_for(&mut self, target: &str) {
        let mut m = self.model.borrow_mut();
        let tab = m.tab_mut();
        if !tab.path.eq_ignore_ascii_case(target) {
            let items = std::mem::take(&mut tab.items);
            let mut snapshot = tab.clone();
            snapshot.items = items;
            *self.prev_pane.borrow_mut() = Some(PrevPane::Snapshot(Box::new(snapshot)));
        }
    }

    pub(crate) fn navigate(&mut self, raw_path: String, act: &mut Act<'_>) {
        let target = normalize_input_path(&raw_path);
        // Keep the previous folder view under a running pane unfold.
        self.snapshot_prev_pane_for(&target);
        {
            let mut m = self.model.borrow_mut();
            let tab = m.tab_mut();
            if !tab.path.eq_ignore_ascii_case(&target) {
                tab.history.truncate(tab.history_index + 1);
                tab.history.push(target.clone());
                tab.history_index = tab.history.len() - 1;
                tab.path = target;
                tab.title = tab_title(&tab.path);
                tab.items.clear();
                tab.error = None;
                tab.scroll_y = 0.0;
            }
            m.selected.clear();
            m.focus_path = None;
            m.anchor_path = None;
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
            m.renaming_path = None;
            m.editing_address = false;
            m.search_active = false;
            m.search_query.clear();
            m.preview = None;
            m.bump();
        }
        self.search_edit.replace_text("");
        self.list_offset.set((0.0, 0.0));
        act.tx.scroll_to_y("explorer-list-scroll", 0.0);
        self.save_tabs(act);
        self.scan_active(act);
        act.redraw();
    }

    pub(crate) fn go_back(&mut self, act: &mut Act<'_>) {
        let moved = {
            let mut m = self.model.borrow_mut();
            let tab = m.tab_mut();
            if tab.can_back() {
                tab.history_index -= 1;
                tab.path = tab.history[tab.history_index].clone();
                tab.title = tab_title(&tab.path);
                tab.error = None;
                m.selected.clear();
                m.focus_path = None;
                if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
                m.bump();
                true
            } else {
                false
            }
        };
        if moved {
            self.list_offset.set((0.0, 0.0));
            act.tx.scroll_to_y("explorer-list-scroll", 0.0);
            self.save_tabs(act);
            self.scan_active(act);
            act.redraw();
        }
    }

    pub(crate) fn go_forward(&mut self, act: &mut Act<'_>) {
        let moved = {
            let mut m = self.model.borrow_mut();
            let tab = m.tab_mut();
            if tab.can_forward() {
                tab.history_index += 1;
                tab.path = tab.history[tab.history_index].clone();
                tab.title = tab_title(&tab.path);
                tab.error = None;
                m.selected.clear();
                m.focus_path = None;
                if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
                m.bump();
                true
            } else {
                false
            }
        };
        if moved {
            self.list_offset.set((0.0, 0.0));
            act.tx.scroll_to_y("explorer-list-scroll", 0.0);
            self.save_tabs(act);
            self.scan_active(act);
            act.redraw();
        }
    }

    pub(crate) fn go_up(&mut self, act: &mut Act<'_>) {
        let up = parent_path(&self.model.borrow().tab().path);
        self.navigate(up, act);
    }

    pub(crate) fn refresh(&mut self, act: &mut Act<'_>) {
        self.refresh_sidebar(act);
        self.scan_active(act);
    }

    fn scan_active(&mut self, act: &mut Act<'_>) {
        let (tab_id, nav_gen, path) = {
            let mut m = self.model.borrow_mut();
            let tab = m.tab_mut();
            if tab.path == MY_PC {
                tab.loading = false;
                tab.error = None;
                m.bump();
                return;
            }
            tab.nav_gen = tab.nav_gen.wrapping_add(1);
            tab.loading = true;
            tab.error = None;
            let info = (tab.id, tab.nav_gen, tab.path.clone());
            m.bump();
            info
        };

        act.call_within::<Explorer>("scan_directory", json!({ "path": path }), IO_TIMEOUT, move |e, res, act| {
            let mut schedule_thumbs = false;
            let mut revealed: Option<(usize, String, ViewMode)> = None;
            {
                let mut m = e.model.borrow_mut();
                let sort_col = m.sort_col;
                let sort_asc = m.sort_asc;
                let view_mode = m.view_mode;
                let pending_reveal = m.pending_reveal_file.clone();
                let mut matched_reveal: Option<(usize, String)> = None;
                if let Some(tab) = m.tabs.iter_mut().find(|t| t.id == tab_id && t.nav_gen == nav_gen) {
                    tab.loading = false;
                    match res {
                        Ok(Value::Array(arr)) => {
                            let mut items: Vec<FileItem> = arr.iter().filter_map(FileItem::from_json).collect();
                            sort_items(&mut items, sort_col, sort_asc);
                            if let Some(ref reveal) = pending_reveal {
                                if parent_path(reveal).eq_ignore_ascii_case(&tab.path) {
                                    if let Some((idx, item)) = items
                                        .iter()
                                        .enumerate()
                                        .find(|(_, item)| item.path.eq_ignore_ascii_case(reveal))
                                    {
                                        matched_reveal = Some((idx, item.path.clone()));
                                    }
                                }
                            }
                            tab.items = items;
                            tab.error = None;
                            schedule_thumbs = true;
                        }
                        Ok(_) => {
                            tab.items.clear();
                            tab.error = Some("Неожиданный ответ от scan_directory".into());
                        }
                        Err(err) => {
                            tab.items.clear();
                            tab.error = Some(err);
                        }
                    }
                    if let Some((idx, found_path)) = matched_reveal {
                        m.pending_reveal_file = None;
                        m.selected.clear();
                        m.selected.insert(found_path.clone());
                        m.focus_path = Some(found_path.clone());
                        m.anchor_path = Some(found_path.clone());
                        revealed = Some((idx, found_path, view_mode));
                    } else if m
                        .pending_reveal_file
                        .as_deref()
                        .is_some_and(|r| parent_path(r).eq_ignore_ascii_case(&path))
                    {
                        m.pending_reveal_file = None;
                    }
                    m.bump();
                }
            }
            if let Some((idx, found_path, mode)) = revealed {
                let (vp_w, vp_h) = e.last_viewport.get();
                let row_y = match mode {
                    ViewMode::List => idx as f32 * view::LIST_ROW_H,
                    ViewMode::Grid => (idx / view::grid_columns(vp_w)) as f32 * view::GRID_ROW_H,
                };
                let target_y = (row_y - vp_h * 0.35).max(0.0);
                e.list_offset.set((target_y, e.list_offset.get().1));
                act.tx.scroll_to_y("explorer-list-scroll", target_y);
                e.load_preview_for(&found_path, act);
            }
            if schedule_thumbs {
                e.pump_visible_thumbs(act);
            }
            act.redraw();
        });
    }

    fn pump_visible_thumbs(&mut self, act: &mut Act<'_>) {
        let candidates: Vec<(String, u32)> = {
            let mut m = self.model.borrow_mut();
            let mut out = Vec::new();
            let avail = MAX_THUMBS_IN_FLIGHT.saturating_sub(m.thumbs_in_flight);
            if avail == 0 {
                return;
            }
            // Prioritize currently previewed image if open.
            if m.show_preview {
                if let Some(sel_path) = m.selected.iter().next().cloned() {
                    let is_img = m.tab().items.iter().any(|i| i.path == sel_path && i.is_image());
                    if is_img && !m.thumbs.contains_key(&sel_path) {
                        m.thumbs.insert(sel_path.clone(), ThumbState::Pending);
                        m.thumbs_in_flight += 1;
                        out.push((sel_path, 320));
                    }
                }
            }
            let (vp_w, vp_h) = self.last_viewport.get();
            let scroll_y = self.list_offset.get().0;
            let (first_item, last_item) = match m.view_mode {
                ViewMode::List => {
                    let first = ((scroll_y / view::LIST_ROW_H).floor() as usize).saturating_sub(4);
                    let visible = ((vp_h / view::LIST_ROW_H).ceil() as usize) + 10;
                    (first, first + visible)
                }
                ViewMode::Grid => {
                    let cols = view::grid_columns(vp_w);
                    let first_row = ((scroll_y / view::GRID_ROW_H).floor() as usize).saturating_sub(2);
                    let vis_rows = ((vp_h / view::GRID_ROW_H).ceil() as usize) + 5;
                    (first_row * cols, (first_row + vis_rows) * cols)
                }
            };
            let max_px = if m.view_mode == ViewMode::Grid { 128 } else { 64 };
            let items_len = m.tab().items.len();
            let range_end = last_item.min(items_len);
            let paths: Vec<String> = m
                .tab()
                .items
                .get(first_item.min(items_len)..range_end)
                .into_iter()
                .flatten()
                .filter(|i| i.is_image())
                .map(|i| i.path.clone())
                .collect();

            if m.thumbs.len() > 256 {
                let keep: std::collections::HashSet<&str> =
                    paths.iter().map(String::as_str).collect();
                m.thumbs.retain(|k, v| matches!(v, ThumbState::Pending) || keep.contains(k.as_str()));
            }
            for path in paths {
                if out.len() >= avail {
                    break;
                }
                if !m.thumbs.contains_key(&path) {
                    m.thumbs.insert(path.clone(), ThumbState::Pending);
                    m.thumbs_in_flight += 1;
                    out.push((path, max_px));
                }
            }
            out
        };

        for (path, max_px) in candidates {
            let key = path.clone();
            act.call_within::<Explorer>(
                "get_image_thumbnail",
                json!({ "path": path, "maxPx": max_px }),
                THUMB_TIMEOUT,
                move |e, res, act| {
                    {
                        let mut m = e.model.borrow_mut();
                        m.thumbs_in_flight = m.thumbs_in_flight.saturating_sub(1);
                        match res {
                            Ok(Value::String(thumb)) if !thumb.is_empty() => {
                                m.thumbs.insert(key, ThumbState::Ready(thumb));
                            }
                            _ => {
                                m.thumbs.insert(key, ThumbState::Failed);
                            }
                        }
                        m.bump();
                    }
                    e.pump_visible_thumbs(act);
                    act.redraw();
                },
            );
        }
    }

    pub(crate) fn toggle_sort(&mut self, col: SortColumn, act: &mut Act<'_>) {
        let (col_str, asc) = {
            let mut m = self.model.borrow_mut();
            if m.sort_col == col {
                m.sort_asc = !m.sort_asc;
            } else {
                m.sort_col = col;
                m.sort_asc = matches!(col, SortColumn::Name | SortColumn::Type);
            }
            m.resort_active();
            (m.sort_col.as_str().to_string(), m.sort_asc)
        };
        act.send("explorer_sort_set", json!({ "column": col_str, "ascending": asc }));
        act.redraw();
    }

    pub(crate) fn set_view_mode(&mut self, mode: ViewMode, act: &mut Act<'_>) {
        {
            let mut m = self.model.borrow_mut();
            if m.view_mode == mode {
                return;
            }
            m.view_mode = mode;
            m.bump();
        }
        self.pump_visible_thumbs(act);
        act.redraw();
    }

    pub(crate) fn toggle_preview(&mut self, act: &mut Act<'_>) {
        let selected_one = {
            let mut m = self.model.borrow_mut();
            m.show_preview = !m.show_preview;
            m.bump();
            if m.show_preview && m.selected.len() == 1 {
                m.selected.iter().next().cloned()
            } else {
                None
            }
        };
        if let Some(path) = selected_one {
            self.load_preview_for(&path, act);
        }
        self.pump_visible_thumbs(act);
        act.redraw();
    }

    fn load_preview_for(&mut self, path: &str, act: &mut Act<'_>) {
        let is_text = {
            let mut m = self.model.borrow_mut();
            if !m.show_preview {
                return;
            }
            let Some(item) = m.tab().items.iter().find(|i| i.path == path) else {
                m.preview = None;
                return;
            };
            let text_ok = item.is_text();
            let mut pd = PreviewData::for_path(path.to_string());
            pd.text_loading = text_ok;
            m.preview = Some(pd);
            m.bump();
            text_ok
        };
        if is_text {
            let p = path.to_string();
            act.call_within::<Explorer>(
                "get_text_preview",
                json!({ "path": p, "maxBytes": 16384 }),
                IO_TIMEOUT,
                move |e, res, act| {
                    let mut m = e.model.borrow_mut();
                    if let Some(pd) = m.preview.as_mut().filter(|pd| pd.path == p) {
                        pd.text_loading = false;
                        pd.text = res.ok().and_then(|v| v.as_str().map(String::from));
                        m.bump();
                        act.redraw();
                    }
                },
            );
        }
        self.pump_visible_thumbs(act);
    }

    pub(crate) fn compute_hash(&mut self, path: &str, sha256: bool, act: &mut Act<'_>) {
        {
            let mut m = self.model.borrow_mut();
            let pd = m
                .preview
                .get_or_insert_with(|| PreviewData::for_path(path.to_string()));
            if pd.path != path {
                *pd = PreviewData::for_path(path.to_string());
            }
            if sha256 {
                if pd.sha256_loading {
                    return;
                }
                pd.sha256_loading = true;
            } else {
                if pd.md5_loading {
                    return;
                }
                pd.md5_loading = true;
            }
            m.bump();
        }
        let p = path.to_string();
        let cmd = if sha256 { "hash_file_sha256" } else { "hash_file_md5" };
        act.call_within::<Explorer>(cmd, json!({ "path": p }), HASH_TIMEOUT, move |e, res, act| {
            let mut m = e.model.borrow_mut();
            if let Some(pd) = m.preview.as_mut().filter(|pd| pd.path == p) {
                if sha256 {
                    pd.sha256_loading = false;
                } else {
                    pd.md5_loading = false;
                }
                match res {
                    Ok(Value::String(h)) => {
                        if sha256 {
                            pd.sha256 = Some(h);
                        } else {
                            pd.md5 = Some(h);
                        }
                    }
                    Err(err) => act.error(format!("Хэш: {err}")),
                    _ => {}
                }
                m.bump();
                act.redraw();
            }
        });
    }

    pub(crate) fn click_item_pointer(&mut self, path: &str, act: &mut Act<'_>) {
        let (ctrl, shift) = pointer_modifiers();
        self.click_item(path, ctrl, shift, act);
    }

    pub(crate) fn click_item(&mut self, path: &str, ctrl: bool, shift: bool, act: &mut Act<'_>) {
        let in_picker = self.model.borrow().picker.is_some();
        let (ctrl, shift) = if in_picker { (false, false) } else { (ctrl, shift) };
        let now = Instant::now();
        let double_click = {
            let m = self.model.borrow();
            !ctrl
                && !shift
                && m.last_click
                    .as_ref()
                    .is_some_and(|(prev, at)| prev == path && now.duration_since(*at) <= Duration::from_millis(400))
        };

        if double_click {
            self.model.borrow_mut().last_click = None;
            self.open_item(path, act);
            return;
        }

        let single_selected = {
            let mut m = self.model.borrow_mut();
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
            m.last_click = Some((path.to_string(), now));
            if shift {
                let items: Vec<String> = m.tab().items.iter().map(|i| i.path.clone()).collect();
                let anchor = m.anchor_path.clone().unwrap_or_else(|| path.to_string());
                if let (Some(a), Some(b)) = (
                    items.iter().position(|p| p == &anchor),
                    items.iter().position(|p| p == path),
                ) {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    m.selected.clear();
                    for p in &items[lo..=hi] {
                        m.selected.insert(p.clone());
                    }
                }
            } else if ctrl {
                if !m.selected.remove(path) {
                    m.selected.insert(path.to_string());
                }
                m.anchor_path = Some(path.to_string());
            } else {
                m.selected.clear();
                m.selected.insert(path.to_string());
                m.anchor_path = Some(path.to_string());
            }
            m.focus_path = Some(path.to_string());
            m.bump();
            if m.selected.len() == 1 {
                m.selected.iter().next().cloned()
            } else {
                None
            }
        };

        if let Some(p) = single_selected {
            self.load_preview_for(&p, act);
        }
        act.redraw();
    }

    pub(crate) fn open_item(&mut self, path: &str, act: &mut Act<'_>) {
        let (is_dir, picker_folder) = {
            let m = self.model.borrow();
            let is_dir = m
                .tab()
                .items
                .iter()
                .find(|i| i.path == path)
                .map(|i| i.is_dir)
                .unwrap_or(false);
            (is_dir, m.picker.as_ref().map(|p| p.folder))
        };
        if is_dir {
            // A folder opened from the grid or list unfolds the pane from that tile's or
            // row's own drawn rect, over the previous folder view.
            let trigger = format!("file:{path}");
            if self.tracks.local(&trigger).is_some() {
                self.pane_transition(&trigger, act);
            }
            self.navigate(path.to_string(), act);
        } else if let Some(folder_mode) = picker_folder {
            if !folder_mode {
                self.confirm_picker(Some(path.to_string()), act);
            }
        } else {
            let p = path.to_string();
            act.call::<Explorer>("open_path_default", json!({ "path": p }), |_, res, act| {
                if let Err(err) = res {
                    act.error(format!("Не удалось открыть: {err}"));
                }
            });
        }
    }

    pub(crate) fn begin_address_edit(&mut self, act: &mut Act<'_>) {
        let cur = {
            let mut m = self.model.borrow_mut();
            m.editing_address = true;
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); act.close_popup("explorer-context-menu"); }
            let p = m.tab().path.clone();
            m.bump();
            if p == MY_PC { String::new() } else { p }
        };
        self.address_edit = TextEdit::new(cur);
        act.tx.focus("hit:exp-address-input", true);
        act.redraw();
    }

    pub(crate) fn commit_address(&mut self, act: &mut Act<'_>) {
        let raw = self.address_edit.text.clone();
        self.model.borrow_mut().editing_address = false;
        self.navigate(raw, act);
    }

    pub(crate) fn cancel_address(&mut self, act: &mut Act<'_>) {
        let mut m = self.model.borrow_mut();
        if m.editing_address {
            m.editing_address = false;
            m.bump();
            act.redraw();
        }
    }

    pub(crate) fn on_search_changed(&mut self, act: &mut Act<'_>) {
        let trimmed = self.search_edit.text.trim().to_string();
        {
            let mut m = self.model.borrow_mut();
            m.search_query = trimmed.clone();
            if trimmed.chars().count() < 2 {
                m.search_active = false;
                m.search_loading = false;
                m.search_results.clear();
                self.search_due = None;
                if m.search_indexed_root.take().is_some() {
                    act.send("clear_search_index", json!({}));
                }
            } else {
                m.search_active = true;
                m.search_loading = true;
                self.search_due = Some(Instant::now() + SEARCH_DEBOUNCE);
            }
            m.bump();
        }
        act.redraw();
    }

    pub(crate) fn clear_search(&mut self, act: &mut Act<'_>) {
        self.search_edit.replace_text("");
        self.search_due = None;
        let had_index = {
            let mut m = self.model.borrow_mut();
            m.search_query.clear();
            m.search_active = false;
            m.search_loading = false;
            m.search_results.clear();
            m.bump();
            m.search_indexed_root.take().is_some()
        };
        if had_index {
            act.send("clear_search_index", json!({}));
        }
        act.redraw();
    }

    fn execute_search(&mut self, act: &mut Act<'_>) {
        let (query, root, need_index, seq) = {
            let mut m = self.model.borrow_mut();
            let q = m.search_query.clone();
            if q.chars().count() < 2 {
                m.search_active = false;
                m.search_loading = false;
                return;
            }
            let root = m.tab().path.clone();
            if root == MY_PC {
                m.search_loading = false;
                m.search_results.clear();
                m.bump();
                act.toast("Откройте диск или папку для поиска");
                return;
            }
            m.search_seq = m.search_seq.wrapping_add(1);
            let need = m.search_indexed_root.as_deref() != Some(root.as_str());
            (q, root, need, m.search_seq)
        };

        if need_index {
            let root_clone = root.clone();
            act.call_within::<Explorer>("build_search_index", json!({ "root": root }), IO_TIMEOUT, move |e, res, act| {
                if let Err(err) = res {
                    let mut m = e.model.borrow_mut();
                    m.search_loading = false;
                    m.bump();
                    act.error(format!("Индекс поиска: {err}"));
                    act.redraw();
                    return;
                }
                e.model.borrow_mut().search_indexed_root = Some(root_clone);
                e.run_search_query(query, seq, act);
            });
        } else {
            self.run_search_query(query, seq, act);
        }
    }

    fn run_search_query(&mut self, query: String, seq: u64, act: &mut Act<'_>) {
        act.call::<Explorer>("search_files", json!({ "query": query }), move |e, res, act| {
            let mut m = e.model.borrow_mut();
            if m.search_seq != seq {
                return;
            }
            m.search_loading = false;
            match res {
                Ok(Value::Array(arr)) => {
                    m.search_results = arr.iter().filter_map(SearchHit::from_json).collect();
                }
                Err(err) => act.error(format!("Поиск: {err}")),
                _ => m.search_results.clear(),
            }
            m.bump();
            act.redraw();
        });
    }

    pub(crate) fn open_search_hit(&mut self, path: &str, is_dir: bool, act: &mut Act<'_>) {
        self.clear_search(act);
        if is_dir {
            self.navigate(path.to_string(), act);
        } else {
            self.model.borrow_mut().pending_reveal_file = Some(path.to_string());
            let parent = parent_path(path);
            self.navigate(parent, act);
        }
    }

    pub(crate) fn open_context_menu(&mut self, target: Option<String>, pt: PointerEvent, act: &mut Act<'_>) {
        let menu_w = 232.0_f32;
        let (count, x, y) = {
            let mut m = self.model.borrow_mut();
            match target.as_ref() {
                // A right-click on an item outside the selection makes that item the selection, so
                // no action of its menu acts on a stale pick from before — Copy Path copies the
                // item the user right-clicked, never whatever happened to be selected.
                Some(p) => {
                    if !m.selected.contains(p) {
                        m.selected.clear();
                        m.selected.insert(p.clone());
                        m.focus_path = Some(p.clone());
                        m.anchor_path = Some(p.clone());
                    }
                }
                // A right-click on the folder's own background drops the selection, as Explorer and
                // Finder do: the menu then means the folder it was opened on, so Copy Path copies
                // that folder rather than an item picked earlier.
                None => {
                    if !m.selected.is_empty() {
                        m.selected.clear();
                        m.anchor_path = None;
                    }
                }
            }
            let in_folder = m.tab().path != MY_PC;
            let count = if target.is_some() {
                8
            } else if in_folder {
                6
            } else {
                2
            };
            let menu_h = 10.0 + count as f32 * 32.0;
            let (cw, ch) = self.last_canvas.get();
            let x = pt.window_x.clamp(8.0, (cw - menu_w - 8.0).max(8.0));
            let y = pt.window_y.clamp(8.0, (ch - menu_h - 8.0).max(8.0));
            m.context_menu_closing = None;
            m.context_menu = Some(ContextMenu { x, y, target_path: target });
            m.bump();
            (count, x, y)
        };
        let menu_h = 10.0 + count as f32 * 32.0;
        let target_frame = Placement { x, y, w: menu_w, h: menu_h };
        let origin = Placement { x: pt.window_x - 10.0, y: pt.window_y - 10.0, w: 20.0, h: 20.0 };
        let origin = unidtk_ui::surface::project_origin(origin, target_frame);
        act.open_popup("explorer-context-menu", target_frame, origin, 10.0, self.last_radius.get());
        act.redraw();
    }

    pub(crate) fn run_context_action(&mut self, action: CtxAction, act: &mut Act<'_>) {
        let target = {
            let mut m = self.model.borrow_mut();
            let menu = m.context_menu.take();
            let t = menu.as_ref().and_then(|c| c.target_path.clone());
            if let Some(menu) = menu {
                m.context_menu_closing = Some(menu);
                act.close_popup("explorer-context-menu");
            }
            m.bump();
            t
        };
        match action {
            CtxAction::Open => {
                if let Some(p) = target {
                    self.open_item(&p, act);
                }
            }
            CtxAction::OpenTerminal => {
                let dir = target.unwrap_or_else(|| self.model.borrow().tab().path.clone());
                act.call::<Explorer>("open_terminal", json!({ "path": dir }), |_, res, act| {
                    if let Err(err) = res {
                        act.error(format!("Терминал: {err}"));
                    }
                });
            }
            CtxAction::NewFolder => self.create_new_folder(act),
            CtxAction::NewFile => self.create_new_file(act),
            CtxAction::Rename => {
                if let Some(p) = target.or_else(|| self.model.borrow().focus_path.clone()) {
                    self.begin_rename(&p, act);
                }
            }
            CtxAction::Copy => self.copy_selection(false, act),
            CtxAction::Cut => self.copy_selection(true, act),
            CtxAction::Paste => self.paste_here(act),
            CtxAction::CopyPath => {
                let joined = {
                    let m = self.model.borrow();
                    let selection: Vec<String> =
                        m.selected_items().into_iter().map(|i| i.path.clone()).collect();
                    let folder = m.tab().path.clone();
                    copy_path_targets(&selection, &folder, target.as_deref()).join("\r\n")
                };
                if !joined.is_empty() {
                    self.copy_text(&joined, act);
                }
            }
            CtxAction::CompressZip => self.compress_selection(act),
            CtxAction::ExtractZip => {
                if let Some(p) = target {
                    self.extract_zip(&p, act);
                }
            }
            CtxAction::Delete => self.delete_selection(act),
            CtxAction::Refresh => self.refresh(act),
        }
        act.redraw();
    }

    pub(crate) fn open_terminal_here(&mut self, act: &mut Act<'_>) {
        let dir = self.model.borrow().tab().path.clone();
        act.call::<Explorer>("open_terminal", json!({ "path": dir }), |_, res, act| {
            if let Err(err) = res {
                act.error(format!("Терминал: {err}"));
            }
        });
    }

    pub(crate) fn create_new_folder(&mut self, act: &mut Act<'_>) {
        let (dir, full) = {
            let m = self.model.borrow();
            let tab = m.tab();
            if tab.path == MY_PC {
                return;
            }
            let name = next_free_name(&tab.items, "Новая папка", "");
            (tab.path.clone(), join_child(&tab.path, &name))
        };
        let target = full.clone();
        act.call::<Explorer>("create_directory", json!({ "path": full }), move |e, res, act| {
            match res {
                Ok(_) => {
                    if e.model.borrow().tab().path.eq_ignore_ascii_case(&dir) {
                        e.scan_active(act);
                        e.begin_rename(&target, act);
                    }
                }
                Err(err) => act.error(format!("Новая папка: {err}")),
            }
        });
    }

    pub(crate) fn create_new_file(&mut self, act: &mut Act<'_>) {
        let (dir, full) = {
            let m = self.model.borrow();
            let tab = m.tab();
            if tab.path == MY_PC {
                return;
            }
            let name = next_free_name(&tab.items, "Новый файл", ".txt");
            (tab.path.clone(), join_child(&tab.path, &name))
        };
        let target = full.clone();
        act.call::<Explorer>("create_empty_file", json!({ "path": full }), move |e, res, act| {
            match res {
                Ok(_) => {
                    if e.model.borrow().tab().path.eq_ignore_ascii_case(&dir) {
                        e.scan_active(act);
                        e.begin_rename(&target, act);
                    }
                }
                Err(err) => act.error(format!("Новый файл: {err}")),
            }
        });
    }

    pub(crate) fn begin_rename(&mut self, path: &str, act: &mut Act<'_>) {
        let Some(name) = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return;
        };
        self.rename_edit = TextEdit::new(name);
        {
            let mut m = self.model.borrow_mut();
            m.view_mode = ViewMode::List;
            m.renaming_path = Some(path.to_string());
            m.selected.clear();
            m.selected.insert(path.to_string());
            m.focus_path = Some(path.to_string());
            m.bump();
        }
        act.redraw();
    }

    pub(crate) fn commit_rename(&mut self, act: &mut Act<'_>) {
        let Some(old_path) = self.model.borrow_mut().renaming_path.take() else {
            return;
        };
        let new_name = self.rename_edit.text.trim().to_string();
        self.model.borrow_mut().bump();
        if new_name.is_empty() {
            act.redraw();
            return;
        }
        let parent = parent_path(&old_path);
        if parent == MY_PC {
            return;
        }
        let new_path = join_child(&parent, &new_name);
        if new_path == old_path {
            act.redraw();
            return;
        }
        act.call::<Explorer>("rename_path", json!({ "from": old_path, "to": new_path }), |e, res, act| {
            match res {
                Ok(_) => e.scan_active(act),
                Err(err) => act.error(format!("Переименование: {err}")),
            }
        });
    }

    pub(crate) fn cancel_rename(&mut self, act: &mut Act<'_>) {
        let mut m = self.model.borrow_mut();
        if m.renaming_path.take().is_some() {
            m.bump();
            act.redraw();
        }
    }

    fn copy_selection(&mut self, cut: bool, act: &mut Act<'_>) {
        let paths: Vec<String> = {
            let mut m = self.model.borrow_mut();
            let sel: Vec<String> = m.selected_items().into_iter().map(|i| i.path.clone()).collect();
            if sel.is_empty() {
                return;
            }
            m.clipboard.paths = sel.clone();
            m.clipboard.cut = cut;
            m.bump();
            sel
        };
        let count = paths.len();
        act.call::<Explorer>("copy_to_clipboard", json!({ "paths": paths, "cut": cut }), move |_, res, act| {
            match res {
                Ok(_) => act.toast(if cut {
                    format!("Вырезано: {count}")
                } else {
                    format!("Скопировано: {count}")
                }),
                Err(err) => act.error(format!("Буфер обмена: {err}")),
            }
        });
        act.redraw();
    }

    fn paste_here(&mut self, act: &mut Act<'_>) {
        let (dest_dir, local_paths, is_cut) = {
            let m = self.model.borrow();
            let dir = m.tab().path.clone();
            if dir == MY_PC {
                return;
            }
            (dir, m.clipboard.paths.clone(), m.clipboard.cut)
        };
        if !local_paths.is_empty() {
            self.run_paste_list(dest_dir, local_paths, is_cut, act);
        } else {
            act.call::<Explorer>("paste_from_clipboard", json!({}), move |e, res, act| {
                if let Ok(Value::Array(arr)) = res {
                    let paths: Vec<String> = arr.iter().filter_map(Value::as_str).map(String::from).collect();
                    if !paths.is_empty() {
                        e.run_paste_list(dest_dir, paths, false, act);
                    }
                }
            });
        }
    }

    fn run_paste_list(&mut self, dest_dir: String, sources: Vec<String>, cut: bool, act: &mut Act<'_>) {
        let dir_items = self.model.borrow().tab().items.clone();
        for src in sources {
            let Some(base) = Path::new(&src).file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let is_dir = Path::new(&src).is_dir();
            let target_name = if cut {
                base
            } else {
                unique_copy_name(&dir_items, &base, is_dir)
            };
            let dst = join_child(&dest_dir, &target_name);
            let cmd = if cut { "rename_path" } else { "copy_path" };
            act.call_within::<Explorer>(cmd, json!({ "from": src, "to": dst }), IO_TIMEOUT, |e, res, act| {
                if let Err(err) = res {
                    act.error(format!("Вставка: {err}"));
                }
                e.scan_active(act);
            });
        }
        if cut {
            let mut m = self.model.borrow_mut();
            m.clipboard.paths.clear();
            m.clipboard.cut = false;
            m.bump();
        }
    }

    fn delete_selection(&mut self, act: &mut Act<'_>) {
        let paths: Vec<String> = {
            let m = self.model.borrow();
            m.selected_items().into_iter().map(|i| i.path.clone()).collect()
        };
        if paths.is_empty() {
            return;
        }
        let total = paths.len();
        for p in paths {
            act.call_within::<Explorer>("delete_to_recycle_bin", json!({ "path": p }), IO_TIMEOUT, |e, res, act| {
                if let Err(err) = res {
                    act.error(format!("Удаление: {err}"));
                }
                e.scan_active(act);
            });
        }
        self.model.borrow_mut().selected.clear();
        act.toast(format!("Перемещено в корзину: {total}"));
    }

    fn compress_selection(&mut self, act: &mut Act<'_>) {
        let (dir, files, archive_path) = {
            let m = self.model.borrow();
            let tab = m.tab();
            if tab.path == MY_PC {
                return;
            }
            let sel: Vec<String> = m.selected_items().into_iter().map(|i| i.path.clone()).collect();
            if sel.is_empty() {
                return;
            }
            let base = if sel.len() == 1 {
                Path::new(&sel[0])
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "archive".into())
            } else {
                "Архив".into()
            };
            let name = next_free_name(&tab.items, &base, ".zip");
            (tab.path.clone(), sel, join_child(&tab.path, &name))
        };
        self.model.borrow_mut().busy_label = Some("Создание ZIP…".into());
        act.call_within::<Explorer>(
            "create_zip_archive",
            json!({ "files": files, "archivePath": archive_path }),
            HASH_TIMEOUT,
            move |e, res, act| {
                e.model.borrow_mut().busy_label = None;
                match res {
                    Ok(_) => {
                        act.toast("Архив создан");
                        if e.model.borrow().tab().path.eq_ignore_ascii_case(&dir) {
                            e.scan_active(act);
                        }
                    }
                    Err(err) => act.error(format!("ZIP: {err}")),
                }
                act.redraw();
            },
        );
    }

    fn extract_zip(&mut self, archive_path: &str, act: &mut Act<'_>) {
        let (dir, dest) = {
            let m = self.model.borrow();
            let tab = m.tab();
            if tab.path == MY_PC {
                return;
            }
            let stem = Path::new(archive_path)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "extracted".into());
            let folder = next_free_name(&tab.items, &stem, "");
            (tab.path.clone(), join_child(&tab.path, &folder))
        };
        self.model.borrow_mut().busy_label = Some("Распаковка ZIP…".into());
        act.call_within::<Explorer>(
            "extract_archive",
            json!({ "archivePath": archive_path, "destDir": dest }),
            HASH_TIMEOUT,
            move |e, res, act| {
                e.model.borrow_mut().busy_label = None;
                match res {
                    Ok(_) => {
                        act.toast("Архив распакован");
                        if e.model.borrow().tab().path.eq_ignore_ascii_case(&dir) {
                            e.scan_active(act);
                        }
                    }
                    Err(err) => act.error(format!("Распаковка: {err}")),
                }
                act.redraw();
            },
        );
    }

    pub(crate) fn copy_text(&mut self, text: &str, act: &mut Act<'_>) {
        act.call::<Explorer>("set_clipboard_text", json!({ "text": text }), |_, res, act| {
            match res {
                Ok(_) => act.toast("Скопировано в буфер обмена"),
                Err(err) => act.error(format!("Буфер обмена: {err}")),
            }
        });
    }

    /// `Ctrl+Shift+C`: the paths of the selection, of the focused item when nothing is selected, or
    /// of the current folder when it is a real one. One clipboard write and a toast — never a
    /// blocking dialog (`r[desk.no-blocking-dialogs]`).
    pub(crate) fn copy_paths_from_selection(&mut self, act: &mut Act<'_>) {
        let joined = {
            let m = self.model.borrow();
            let mut paths: Vec<String> =
                m.selected_items().into_iter().map(|i| i.path.clone()).collect();
            if paths.is_empty() {
                // The keyboard cursor still names an item after a background right-click dropped
                // the selection; only a path this folder really lists counts, so a folder change
                // never copies a leftover from the previous one.
                let focus = m.focus_path.clone();
                paths.extend(focus.filter(|p| m.tab().items.iter().any(|i| &i.path == p)));
            }
            let folder = m.tab().path.clone();
            copy_path_targets(&paths, &folder, None).join("\r\n")
        };
        if joined.is_empty() {
            act.toast("Нечего копировать: нет выбранного пути");
            return;
        }
        self.copy_text(&joined, act);
    }

    fn move_focus(&mut self, delta: isize, jump_end: Option<bool>, act: &mut Act<'_>) {
        let next = {
            let mut m = self.model.borrow_mut();
            let len = m.tab().items.len();
            if len == 0 {
                return;
            }
            let cur_idx = m
                .focus_path
                .as_deref()
                .and_then(|p| m.tab().items.iter().position(|i| i.path == p));
            let target_idx = match jump_end {
                Some(false) => 0,
                Some(true) => len - 1,
                None => match cur_idx {
                    Some(i) => (i as isize + delta).clamp(0, len as isize - 1) as usize,
                    None => 0,
                },
            };
            let path = m.tab().items[target_idx].path.clone();
            m.selected.clear();
            m.selected.insert(path.clone());
            m.focus_path = Some(path.clone());
            m.anchor_path = Some(path.clone());
            m.bump();
            (target_idx, path, m.view_mode)
        };
        let (idx, path, mode) = next;
        let (vp_w, vp_h) = self.last_viewport.get();
        let row_y = match mode {
            ViewMode::List => idx as f32 * view::LIST_ROW_H,
            ViewMode::Grid => (idx / view::grid_columns(vp_w)) as f32 * view::GRID_ROW_H,
        };
        let cur_scroll = self.list_offset.get().0;
        let row_h = if mode == ViewMode::List { view::LIST_ROW_H } else { view::GRID_ROW_H };
        if row_y < cur_scroll {
            self.list_offset.set((row_y, self.list_offset.get().1));
            act.tx.scroll_to_y("explorer-list-scroll", row_y);
        } else if row_y + row_h > cur_scroll + vp_h - 32.0 {
            let target_y = (row_y + row_h - (vp_h - 32.0)).max(0.0);
            self.list_offset.set((target_y, self.list_offset.get().1));
            act.tx.scroll_to_y("explorer-list-scroll", target_y);
        }
        self.load_preview_for(&path, act);
        act.redraw();
    }
}

impl Widget for Explorer {
    fn content(&self, _v: &View<'_>) -> Option<El> {
        None
    }

    fn overlay(&self, v: &View<'_>) -> Option<El> {
        Some(view::render_overlay(self, v))
    }

    fn overlay_popup(&self, v: &View<'_>) -> Option<El> {
        view::render_context_menu(self, v)
    }

    fn on_event(&mut self, name: &str, payload: &Value, snapshot: bool, act: &mut Act<'_>) {
        if name == "explorer-open" && !snapshot {
            let path = payload.as_str().unwrap_or("");
            self.open_for_path(path, act);
        }
    }

    fn on_connected(&mut self, act: &mut Act<'_>) {
        if self.is_open {
            self.refresh(act);
        }
    }

    fn overlay_closed(&mut self, act: &mut Act<'_>) {
        self.is_open = false;
        self.last_pane.set(None);
        let had_index = {
            let mut m = self.model.borrow_mut();
            m.picker = None;
            m.pending_reveal_file = None;
            m.search_indexed_root.take().is_some()
        };
        if had_index {
            act.send("clear_search_index", json!({}));
        }
        self.clear_transient();
    }

    fn can_pick_files(&self) -> bool {
        true
    }

    fn start_file_pick(&mut self, request: FilePickRequest, act: &mut Act<'_>) -> bool {
        {
            let mut m = self.model.borrow_mut();
            m.picker = Some(PickerMode {
                id: request.id,
                folder: request.folder,
                title: request.title,
            });
            m.selected.clear();
            m.focus_path = None;
            m.anchor_path = None;
            m.bump();
        }
        let target = request.initial_dir.as_deref().unwrap_or("");
        self.open_for_path_inner(target, false, (1040.0, 640.0), act);
        true
    }

    fn cancel_file_pick(&mut self, request_id: u64, _act: &mut Act<'_>) {
        let mut m = self.model.borrow_mut();
        if m.picker.as_ref().is_some_and(|p| p.id == request_id) {
            m.picker = None;
            m.bump();
        }
        self.is_open = false;
    }

    fn outside(&mut self, act: &mut Act<'_>) -> bool {
        if self.model.borrow().context_menu.is_some() {
            let mut m = self.model.borrow_mut();
            if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); }
            m.bump();
            drop(m);
            act.close_popup("explorer-context-menu");
            act.redraw();
            return true;
        }
        false
    }

    fn escape(&mut self, act: &mut Act<'_>) -> bool {
        {
            let mut m = self.model.borrow_mut();
            if m.context_menu.is_some() {
                if let Some(menu) = m.context_menu.take() { m.context_menu_closing = Some(menu); }
                m.bump();
                drop(m);
                act.close_popup("explorer-context-menu");
                act.redraw();
                return true;
            }
            if m.renaming_path.take().is_some() {
                m.bump();
                act.redraw();
                return true;
            }
            if m.editing_address {
                m.editing_address = false;
                m.bump();
                act.redraw();
                return true;
            }
            if m.search_active || !m.search_query.is_empty() {
                drop(m);
                self.clear_search(act);
                return true;
            }
        }
        false
    }

    fn key(&mut self, event: &KeyEvent, act: &mut Act<'_>) -> bool {
        let editing_text = {
            let m = self.model.borrow();
            m.editing_address || m.renaming_path.is_some()
        };
        if editing_text {
            return false;
        }
        if event.mods.alt {
            match event.key {
                Key::Left => {
                    self.go_back(act);
                    return true;
                }
                Key::Right => {
                    self.go_forward(act);
                    return true;
                }
                Key::Up => {
                    self.go_up(act);
                    return true;
                }
                _ => {}
            }
        }
        if event.is_command('a') {
            let mut m = self.model.borrow_mut();
            let all: Vec<String> = m.tab().items.iter().map(|i| i.path.clone()).collect();
            m.selected = all.into_iter().collect();
            m.bump();
            act.redraw();
            return true;
        }
        // `Ctrl+Shift+C` copies paths rather than the files: the selection, the focused item, or
        // the folder. `is_command` ignores Shift, so this has to be checked before the plain
        // `Ctrl+C` copy below handles the same chord.
        if is_copy_path_chord(event) {
            self.copy_paths_from_selection(act);
            return true;
        }
        if event.is_command('c') {
            self.copy_selection(false, act);
            return true;
        }
        if event.is_command('x') {
            self.copy_selection(true, act);
            return true;
        }
        if event.is_command('v') {
            self.paste_here(act);
            return true;
        }
        if event.is_command('t') {
            self.add_tab(MY_PC.to_string(), act);
            return true;
        }
        if event.is_command('w') {
            let idx = self.model.borrow().active_tab;
            self.close_tab(idx, act);
            return true;
        }
        if event.is_command('l') {
            self.begin_address_edit(act);
            return true;
        }
        if event.is_command('f') {
            act.tx.focus("hit:exp-search", true);
            return true;
        }
        match event.key {
            Key::Down => {
                let step = if self.model.borrow().view_mode == ViewMode::Grid {
                    view::grid_columns(self.last_viewport.get().0) as isize
                } else {
                    1
                };
                self.move_focus(step, None, act);
                true
            }
            Key::Up => {
                let step = if self.model.borrow().view_mode == ViewMode::Grid {
                    view::grid_columns(self.last_viewport.get().0) as isize
                } else {
                    1
                };
                self.move_focus(-step, None, act);
                true
            }
            Key::Right if self.model.borrow().view_mode == ViewMode::Grid => {
                self.move_focus(1, None, act);
                true
            }
            Key::Left if self.model.borrow().view_mode == ViewMode::Grid => {
                self.move_focus(-1, None, act);
                true
            }
            Key::Home => {
                self.move_focus(0, Some(false), act);
                true
            }
            Key::End => {
                self.move_focus(0, Some(true), act);
                true
            }
            Key::PageDown => {
                self.move_focus(10, None, act);
                true
            }
            Key::PageUp => {
                self.move_focus(-10, None, act);
                true
            }
            Key::Enter => {
                let (focus, folder_picker) = {
                    let m = self.model.borrow();
                    (m.focus_path.clone(), m.picker.as_ref().is_some_and(|p| p.folder))
                };
                if let Some(p) = focus {
                    self.open_item(&p, act);
                    return true;
                }
                if folder_picker {
                    self.confirm_current_pick(act);
                    return true;
                }
                false
            }
            Key::Backspace => {
                self.go_up(act);
                true
            }
            Key::Delete => {
                self.delete_selection(act);
                true
            }
            Key::Function(2) => {
                let focus = self.model.borrow().focus_path.clone();
                if let Some(p) = focus {
                    self.begin_rename(&p, act);
                    return true;
                }
                false
            }
            Key::Function(5) => {
                self.refresh(act);
                true
            }
            _ => false,
        }
    }

    fn overlay_wheel(&mut self, x: f32, _y: f32, delta: f32, _touchpad: bool, act: &mut Act<'_>) -> bool {
        let (vp_w, _) = self.last_viewport.get();
        let show_preview = self.model.borrow().show_preview;
        let (key, cell) = if x < view::SIDEBAR_W {
            ("explorer-sidebar-scroll", &self.sidebar_offset)
        } else if show_preview && x > view::SIDEBAR_W + vp_w {
            ("explorer-preview-scroll", &self.preview_offset)
        } else {
            ("explorer-list-scroll", &self.list_offset)
        };
        let (cur, max) = cell.get();
        let step = -(delta / 120.0) * WHEEL_PX_PER_NOTCH;
        let next = if max > 0.0 {
            (cur + step).clamp(0.0, max)
        } else {
            (cur + step).max(0.0)
        };
        if (next - cur).abs() < 0.01 {
            return false;
        }
        cell.set((next, max));
        act.tx.scroll_to_y(key, next);
        if key == "explorer-list-scroll" {
            self.thumb_due = Some(Instant::now() + THUMB_DEBOUNCE);
        }
        true
    }

    fn wake(&self, _now: &LocalTime) -> Option<f64> {
        let now = Instant::now();
        let mut earliest: Option<Duration> = None;
        for due in [self.search_due, self.thumb_due].into_iter().flatten() {
            let rem = due.saturating_duration_since(now);
            earliest = Some(earliest.map_or(rem, |e| e.min(rem)));
        }
        earliest.map(|d| d.as_secs_f64().max(0.016))
    }

    fn tick(&mut self, _now: &LocalTime, act: &mut Act<'_>) -> bool {
        let now = Instant::now();
        let mut changed = false;
        if self.search_due.is_some_and(|d| now >= d) {
            self.search_due = None;
            self.execute_search(act);
            changed = true;
        }
        if self.thumb_due.is_some_and(|d| now >= d) {
            self.thumb_due = None;
            self.pump_visible_thumbs(act);
            changed = true;
        }
        changed
    }
}

/// The paths "Copy Path" puts on the clipboard, in listing order: the right-clicked item when it
/// is outside the selection (a stale selection must never stand in for the item the user actually
/// right-clicked), the whole selection when the right-clicked item is part of it, and the current
/// folder for a click on its own background — never the synthetic `MY_PC` root, which names no
/// real path and so yields nothing to copy.
fn copy_path_targets(selection: &[String], folder: &str, target: Option<&str>) -> Vec<String> {
    if let Some(target) = target {
        return if selection.iter().any(|p| p.as_str() == target) {
            selection.to_vec()
        } else {
            vec![target.to_string()]
        };
    }
    if !selection.is_empty() {
        return selection.to_vec();
    }
    if folder == MY_PC || folder.is_empty() {
        return Vec::new();
    }
    vec![folder.to_string()]
}

/// `Ctrl+Shift+C` on any layout. The platform reports the chord as `Key::Command('c')`, or, where
/// it types the C0 `ETX` character instead, as that character — which is folded back to `'c'`
/// here. AltGr (`Ctrl+Alt`) reaches this as typed text, never as a command, so it stays typing.
fn is_copy_path_chord(event: &KeyEvent) -> bool {
    if !event.mods.shift {
        return false;
    }
    match &event.key {
        Key::Command(c) => *c == 'c' || *c == '\u{3}',
        Key::Text(t) => t.as_str() == "\u{3}",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FileItem, Tab};
    use rune::Mods;

    fn item(name: &str, path: &str, is_dir: bool) -> FileItem {
        FileItem {
            name: name.to_string(),
            path: path.to_string(),
            ext: String::new(),
            is_dir,
            is_hidden: false,
            file_size: None,
            modified_time: None,
            created_time: None,
            modified_raw: 0,
            created_raw: 0,
        }
    }

    fn explorer_with_old_folder() -> Explorer {
        let e = Explorer::default();
        {
            let mut m = e.model.borrow_mut();
            m.tabs.clear();
            let mut tab = Tab::new(1, "C:/old".into());
            tab.items = vec![item("a.txt", "C:/old/a.txt", false), item("sub", "C:/old/sub", true)];
            tab.scroll_y = 17.0;
            m.tabs.push(tab);
            m.active_tab = 0;
        }
        e
    }

    /// (b) A navigation keeps the previous folder view under the unfold: its listing moves
    /// out of the live tab into the snapshot (path, items and scroll preserved), so the view
    /// can keep drawing it beneath the clip instead of showing a blank pane.
    #[test]
    fn a_navigation_moves_the_previous_listing_under_the_unfold() {
        let mut e = explorer_with_old_folder();
        e.snapshot_prev_pane_for("C:/new");
        {
            let m = e.model.borrow();
            assert!(m.tab().items.is_empty(), "the live tab is re-scanned, its listing moved out");
        }
        match e.prev_pane.borrow().as_ref() {
            Some(PrevPane::Snapshot(tab)) => {
                assert_eq!(tab.path, "C:/old");
                assert_eq!(tab.items.len(), 2);
                assert_eq!(tab.items[0].path, "C:/old/a.txt");
                assert_eq!(tab.scroll_y, 17.0, "the previous scroll position is preserved");
            }
            other => panic!("expected a moved-out snapshot, got {other:?}"),
        }
        // (c) The snapshot keeps the previous viewport state; the live tab's own scroll is
        // reset by the navigation itself, never by the morph.
        e.prev_pane.borrow_mut().take();
        e.snapshot_prev_pane_for("C:/old");
        assert!(e.prev_pane.borrow().is_none(), "a same-path navigation keeps no snapshot");
    }

    /// (b) A tab switch keeps the previous tab alive in the model and references it by index,
    /// so the underlay draws it without copying its listing.
    #[test]
    fn a_tab_switch_references_the_previous_tab_by_index() {
        let e = explorer_with_old_folder();
        {
            let mut m = e.model.borrow_mut();
            m.tabs.push(Tab::new(2, "C:/new".into()));
            *e.prev_pane.borrow_mut() = Some(PrevPane::Tab(m.active_tab));
            m.active_tab = 1;
        }
        let prev = e.prev_pane.borrow();
        match prev.as_ref() {
            Some(PrevPane::Tab(idx)) => {
                let m = e.model.borrow();
                assert_eq!(*idx, 0);
                assert_eq!(m.tabs[*idx].path, "C:/old");
                assert_eq!(m.tabs[*idx].items.len(), 2, "the previous listing is still in the model");
            }
            other => panic!("expected a tab index, got {other:?}"),
        }
    }

    fn selection(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_string()).collect()
    }

    /// A right-click on an item with nothing selected copies that item.
    #[test]
    fn copy_path_copies_the_single_right_clicked_item() {
        let paths = copy_path_targets(&[], "C:/x", Some("C:/x/b.txt"));
        assert_eq!(paths, selection(&["C:/x/b.txt"]));
        assert_eq!(paths.join("\r\n"), "C:/x/b.txt");
    }

    /// A right-click inside the selection keeps it whole: every selected path, one per line.
    #[test]
    fn copy_path_joins_the_whole_selection_when_the_target_is_in_it() {
        let selected = selection(&["C:/x/a.txt", "C:/x/b.txt"]);
        assert_eq!(
            copy_path_targets(&selected, "C:/x", Some("C:/x/b.txt")).join("\r\n"),
            "C:/x/a.txt\r\nC:/x/b.txt",
            "the right-clicked item is part of the selection, so the whole selection is copied",
        );
    }

    /// A right-click on an item the selection does not hold copies that item, never the stale
    /// selection left over from before.
    #[test]
    fn copy_path_prefers_an_unselected_right_clicked_item_over_the_selection() {
        let selected = selection(&["C:/x/a.txt", "C:/x/c.txt"]);
        assert_eq!(
            copy_path_targets(&selected, "C:/x", Some("C:/x/b.txt")),
            selection(&["C:/x/b.txt"]),
            "the item the user right-clicked wins over the earlier selection",
        );
    }

    /// A click on the folder's own background copies the folder, and the synthetic `My PC` root
    /// that names no real path yields nothing.
    #[test]
    fn copy_path_falls_back_to_the_folder_itself() {
        assert_eq!(copy_path_targets(&[], "C:/x", None), selection(&["C:/x"]));
        assert_eq!(copy_path_targets(&selection(&["C:/x/a.txt"]), "C:/x", None), selection(&["C:/x/a.txt"]));
        assert!(copy_path_targets(&[], MY_PC, None).is_empty(), "«Этот компьютер» is no path");
    }

    /// `Ctrl+Shift+C` reaches the handler as a command chord, and plain `Ctrl+C` stays the file
    /// copy: the Shift flag is what tells them apart.
    #[test]
    fn ctrl_shift_c_is_the_copy_path_chord() {
        let chord = |key: Key, mods: Mods| KeyEvent { key, mods };
        let both = Mods { shift: true, cmd: true, ..Mods::NONE };
        assert!(is_copy_path_chord(&chord(Key::Command('c'), both)));
        assert!(is_copy_path_chord(&chord(Key::Command('\u{3}'), both)), "the ETX form on Windows");
        assert!(is_copy_path_chord(&chord(Key::Text("\u{3}".into()), both)));
        assert!(!is_copy_path_chord(&chord(Key::Command('c'), Mods::CMD)), "plain Ctrl+C copies files");
        assert!(!is_copy_path_chord(&chord(Key::Command('x'), both)), "Ctrl+Shift+X is no copy path");
        assert!(!is_copy_path_chord(&chord(Key::Text("c".into()), Mods::SHIFT)), "a typed «c» is text");
    }
}
