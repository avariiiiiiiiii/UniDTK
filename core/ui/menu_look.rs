//! The menu's "Вид" pane: a horizontally scrollable strip of compact theme cards ending with a
//! "+" card to create a fresh neutral theme, double-click inline rename, right-click context menu,
//! full per-theme auto-save, widget variants (`r[theme.widget-variants]`), and elementary
//! appearance controls with no hardcoded material binary.

use rune::el::{col, el, row, text, El};
use rune::{Color, PointerPress, Shadow, TextEdit, Tx, WheelEvent};
use serde_json::{json, Value};

use crate::controls::{self, ButtonKind, Look};
use crate::desk::Placement;
use crate::menu::{self, MenuHost, ThemeMenu, VariantMenu};
use crate::surface::Morph;
use crate::surface_chrome::{glass_effect_layer, SurfaceSpec};
use crate::theme::{CardColorMode, Theme};
use crate::theme_record::{self as record, SLOTS};
use crate::theme_schema::{slider_specs, NumFieldSpec, SliderGroup};

const CARD_W: f32 = 116.0;
const CARD_H: f32 = 88.0;
const CARD_GAP: f32 = 8.0;

const SLOT_LABELS: [(&str, &str); 8] = [
    ("neutral", "Нейтральный"),
    ("blue", "Цвет 1"),
    ("aqua", "Цвет 2"),
    ("mint", "Цвет 3"),
    ("lilac", "Цвет 4"),
    ("peach", "Цвет 5"),
    ("magenta", "Цвет 6"),
    ("coral", "Коралловый"),
];

/// Core 4 colours shown directly in the top "Цвета" block in Single mode:
/// field, label, hex or "r, g, b".
const QUICK_SINGLE_COLORS: [(&str, &str, bool); 4] = [
    ("accent", "Акцент", true),
    ("bgBase", "Фон карточек", false),
    ("fgRgb", "Текст и значки", false),
    ("surfaceRgb", "Фон панелей", false),
];

/// Secondary colour fields in "Тонкая настройка → Палитра и поверхности":
/// only tokens visibly painted by the native desk (dead tokens like `statusInfo` stay in schema only).
const DETAIL_COLOR_FIELDS: [(&str, &str, bool, Option<&str>); 6] = [
    ("surfaceRgb", "Фон панелей", false, Some("palette")),
    ("bgElevRgb", "Подсветка и рамки", false, None),
    ("scrimRgb", "Тени и подложки", false, None),
    ("statusOk", "Статус: норма", true, None),
    ("statusWarn", "Статус: внимание", true, None),
    ("statusError", "Статус: ошибка", true, None),
];

/// The value a slider shows.
pub fn format_value(field: &str, ui: f32) -> String {
    let pct = |v: f32| format!("{}%", (v * 100.0).round() as i64);
    let px = |v: f32| format!("{} пикс.", trim(v));
    match field {
        "blur" | "surfaceBlur" | "glassBevel" | "radiusCard" | "shadowOffset" => px(ui),
        "glassVibrancy" => format!("×{:.2}", ui),
        "motionScale" => if ui == 0.0 { "без анимаций".into() } else { format!("×{:.2}", ui) },
        "inkDepth" => format!("{:.2}", ui),
        "radiusStrip" => if ui >= 64.0 { "пилюля".into() } else { px(ui) },
        _ => pct(ui),
    }
}

fn trim(v: f32) -> String {
    let rounded = (v * 1000.0).round() / 1000.0;
    if rounded.fract() == 0.0 { format!("{}", rounded as i64) } else { format!("{rounded}") }
}

/// `toUi` / `fromUi`: the strip radius shows its top value as a full pill, stored as 999 px.
fn to_ui(field: &str, value: f32) -> f32 {
    if field == "radiusStrip" { value.min(64.0) } else { value }
}

fn from_ui(field: &str, ui: f32) -> f32 {
    if field == "radiusStrip" && ui >= 64.0 { 999.0 } else { ui }
}

/// Elementary typography & motion choices, followed by module-declared `lookOptions` for drawn modules.
fn choices(draws: impl Fn(&str) -> bool) -> Vec<(String, String, Vec<(Value, String)>)> {
    let mut out: Vec<(String, String, Vec<(Value, String)>)> = vec![
        ("fontDisplay".into(), "Шрифт заголовков".into(), vec![
            (json!("'Ndot', monospace"), "Ndot".into()),
            (json!("'Geist', sans-serif"), "Geist".into()),
            (json!("'Segoe UI', 'Geist', sans-serif"), "Segoe UI".into()),
            (json!("system-ui, sans-serif"), "Системный".into()),
        ]),
        ("fontBody".into(), "Шрифт текста".into(), vec![
            (json!("'Geist', sans-serif"), "Geist".into()),
            (json!("'Segoe UI', 'Geist', sans-serif"), "Segoe UI".into()),
            (json!("system-ui, sans-serif"), "Системный".into()),
            (json!("'Ndot', monospace"), "Ndot".into()),
        ]),
        ("motionProfile".into(), "Характер анимаций".into(), vec![
            (json!("responsive"), "Отзывчивый".into()),
            (json!("balanced"), "Сбалансированный".into()),
            (json!("fluid"), "Плавный".into()),
        ]),
    ];
    for module in crate::catalog::desk_modules().filter(|module| draws(&module.id)) {
        for option in module.meta.get("lookOptions").and_then(Value::as_array).into_iter().flatten() {
            let (Some(field), Some(label), Some(options)) = (option["field"].as_str(), option["label"].as_str(), option["options"].as_array()) else { continue };
            let options = options.iter().filter_map(|pair| Some((pair.get(0)?.clone(), pair.get(1)?.as_str()?.to_string()))).collect();
            out.push((field.into(), label.into(), options));
        }
    }
    out
}

/// The presets the menu offers (`getAllPresets`): the built-ins, then the user's own.
pub(crate) fn presets<S: MenuHost>(state: &S) -> Vec<Value> {
    let custom = state.layout().and_then(|l| l.config.get("customPresets")).and_then(Value::as_array).cloned().unwrap_or_default();
    record::builtins().into_iter()
        .chain(custom.iter().map(record::normalize).filter(|p| !record::is_retired(p)))
        .collect()
}

fn custom_presets<S: MenuHost>(state: &S) -> Vec<Value> {
    presets(state).into_iter().filter(|p| p["isBuiltin"] != true).collect()
}

/// The same metadata-driven selector is used by a theme and by a widget's sheet.
pub(crate) fn variant_group<S: MenuHost>(state: &S, look: &Look, module: &unidtk_api::modules::ModuleInfo, theme: &Value) -> Option<El> {
    let options = unidtk_api::widget_variants::options(&module.meta);
    if options.is_empty() || !state.draws(&module.id) { return None; }
    let theme_id = theme["id"].as_str()?.to_string();
    let empty = json!({});
    let config = state.layout().map(|layout| &layout.config).unwrap_or(&empty);
    let current = unidtk_api::widget_variants::resolve(&module.meta, config, &module.id, &module.id, &theme_id)?;
    let refs: Vec<(&str, &str)> = options.iter().map(|(id, label)| (id.as_str(), label.as_str())).collect();
    let module_id = module.id.clone();
    let key = format!("hit:variant:{theme_id}:{}", module.id);
    Some(controls::pills(look, &key, &refs, &current, move |state: &mut S, value: &str, tx: &mut Tx| {
        state.apply(vec![json!({ "op": "widget_variant", "theme": theme_id, "id": module_id, "variant": value })], tx);
    }))
}

fn theme_overrides<S: MenuHost>(state: &S) -> Value {
    state.layout().and_then(|l| l.config.get("themeOverrides")).cloned().unwrap_or(json!({}))
}

fn color_overrides<S: MenuHost>(state: &S) -> Value {
    state.layout().and_then(|l| l.config.get("colorOverrides")).cloned().unwrap_or(json!({}))
}

/// Auto-save commit: normalizes `theme` and persists ALL its fields right back to its owning store
/// (`customPresets` for user themes, `themeOverrides` + legacy `colorOverrides` for built-ins) so
/// every edit survives switching away and back.
pub fn commit<S: MenuHost>(state: &mut S, theme: &Value, tx: &mut Tx) {
    let theme = record::normalize(theme);
    let id = theme["id"].as_str().unwrap_or_default().to_string();
    let is_builtin = theme["isBuiltin"] == true;
    state.preview_theme(theme.clone());
    let mut ops = vec![json!({ "op": "theme", "theme": theme })];
    if is_builtin {
        ops.push(json!({ "op": "theme_overrides", "id": id, "value": record::overrides_of(&theme) }));
        ops.push(json!({ "op": "color_overrides", "id": id, "value": record::colors_of(&theme) }));
    } else {
        let mut list = custom_presets(state);
        if let Some(slot) = list.iter_mut().find(|p| p["id"] == id.as_str()) {
            *slot = theme;
        } else {
            list.push(theme);
        }
        ops.push(json!({ "op": "custom_presets", "presets": list }));
    }
    state.apply(ops, tx);
}

fn set_field<S: MenuHost>(state: &mut S, field: &str, value: Value, tx: &mut Tx) {
    let mut theme = state.theme_record();
    theme[field] = value;
    commit(state, &theme, tx);
}

/// Effective preset record (with overrides applied for built-ins, or the full saved custom record).
fn effective_preset<S: MenuHost>(state: &S, preset: &Value) -> Value {
    if preset["isBuiltin"] == true {
        record::normalize(&record::with_theme_overrides(preset, &theme_overrides(state), &color_overrides(state)))
    } else {
        record::normalize(preset)
    }
}

/// The fallback preset when an id no longer resolves: Nothing Classic looked up by its stable id,
/// never by positional indexing into `builtins()`.
fn default_builtin() -> Value {
    record::builtin("nothing-dark").unwrap_or_else(|| record::builtins().into_iter().next().unwrap())
}

/// `selectPreset`: applies the preset with all its saved edits; widget sizes follow where the
/// user kept the old preset's defaults (`migrateSizesToPreset`).
fn select_preset<S: MenuHost>(state: &mut S, id: &str, tx: &mut Tx) {
    let all = presets(state);
    let preset = all.iter().find(|p| p["id"] == id).cloned().unwrap_or_else(default_builtin);
    let found = effective_preset(state, &preset);
    let old = state.theme_record();
    let positions = state.layout().and_then(|l| l.config.get("positions")).cloned().unwrap_or(json!({}));
    let mut ops = vec![json!({ "op": "theme", "theme": found })];
    for (widget, w, h) in record::size_moves(&positions, &found, Some(&old)) {
        ops.push(json!({ "op": "position", "id": widget, "w": w, "h": h }));
    }
    state.preview_theme(found);
    state.apply(ops, tx);
}

fn shuffle<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    let current = state.theme_record();
    state.menu().previous_colors = Some(json!({ "palette": current["palette"], "tintMap": current["tintMap"] }));
    let targets = record::tint_targets(crate::catalog::desk_modules().map(|m| &m.meta));
    let rolled = record::roll_colors(record::new_color_seed(), &targets);
    apply_colors(state, &rolled, tx);
}

/// `applyColors`: the active theme with another palette and tint map, stored at once.
fn apply_colors<S: MenuHost>(state: &mut S, colors: &Value, tx: &mut Tx) {
    let mut theme = state.theme_record();
    theme["palette"] = colors["palette"].clone();
    theme["tintMap"] = colors["tintMap"].clone();
    commit(state, &theme, tx);
}

/// `restorePreviousColors`: swaps back, so a second undo would redo.
fn restore_colors<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    let Some(back) = state.menu().previous_colors.take() else { return };
    let current = state.theme_record();
    state.menu().previous_colors = Some(json!({ "palette": current["palette"], "tintMap": current["tintMap"] }));
    apply_colors(state, &back, tx);
}

/// Creates a brand-new custom theme from a clean neutral baseline (not a copy of the active theme),
/// activates it immediately, persists it and scrolls the strip so the new card and "+" stay in view.
fn create_blank_custom<S: MenuHost>(state: &mut S, tx: &mut Tx) {
    menu::close_theme_menu(state, tx);
    menu::close_variant_menu(state, tx);
    if state.menu_ref().theme_rename.is_some() {
        finish_rename(state, true, tx);
    }
    let all = presets(state);
    let name = record::next_custom_name(&all);
    let base_id = format!("custom-{}", now_ms());
    let mut id = base_id.clone();
    let mut suffix = 1u32;
    while all.iter().any(|p| p["id"] == id.as_str()) {
        id = format!("{base_id}-{suffix}");
        suffix += 1;
    }
    let preset = record::blank_theme(&id, &name);
    let mut list = custom_presets(state);
    list.push(preset.clone());
    let ops = vec![
        json!({ "op": "custom_presets", "presets": list }),
        json!({ "op": "theme", "theme": preset }),
    ];
    state.menu().pending_scroll_to_add = Some(id);
    state.preview_theme(preset);
    state.apply(ops, tx);
    tx.scroll_into_view_in("menu-theme-strip", "hit:preset-add");
}

/// Starts inline rename on custom theme `id`.
pub fn start_rename<S: MenuHost>(state: &mut S, id: &str, tx: &mut Tx) {
    let all = presets(state);
    let Some(preset) = all.iter().find(|p| p["id"] == id && p["isBuiltin"] != true) else { return };
    let current = preset["name"].as_str().unwrap_or_default().to_string();
    menu::close_theme_menu(state, tx);
    state.menu().theme_rename = Some((id.to_string(), TextEdit::new(current).with_input_budget(rune::InputBudget::chars(32).user_input_only())));
    tx.focus(format!("hit:theme-rename:{id}"), false);
}

/// Ends inline rename: `keep = true` commits the trimmed name (Enter / outside click), `keep = false`
/// cancels (Escape) without closing the side menu.
pub fn finish_rename<S: MenuHost>(state: &mut S, keep: bool, tx: &mut Tx) {
    let Some((id, edit)) = state.menu().theme_rename.take() else { return };
    if !keep {
        return;
    }
    let name: String = edit.text.trim().chars().take(32).collect();
    if name.is_empty() {
        return;
    }
    let mut list = custom_presets(state);
    let Some(slot) = list.iter_mut().find(|p| p["id"] == id.as_str()) else { return };
    if slot["name"].as_str() == Some(name.as_str()) {
        return;
    }
    slot["name"] = json!(name);
    let mut ops = vec![json!({ "op": "custom_presets", "presets": list })];
    let mut active = state.theme_record();
    if active["id"] == id.as_str() {
        active["name"] = json!(name);
        let active = record::normalize(&active);
        state.preview_theme(active.clone());
        ops.push(json!({ "op": "theme", "theme": active }));
    }
    state.apply(ops, tx);
}

fn delete_custom<S: MenuHost>(state: &mut S, id: &str, tx: &mut Tx) {
    menu::close_theme_menu(state, tx);
    if state.menu_ref().theme_rename.as_ref().is_some_and(|(rid, _)| rid == id) {
        state.menu().theme_rename = None;
    }
    let list_before = custom_presets(state);
    let Some(index) = list_before.iter().position(|p| p["id"] == id) else { return };
    let preset = list_before[index].clone();
    let list: Vec<Value> = list_before.into_iter().filter(|p| p["id"] != id).collect();
    let saved_variants = state.layout().and_then(|layout| layout.config["widgetVariants"].get(id)).cloned().unwrap_or(json!({}));
    let was_active = state.theme_record()["id"] == id;
    let mut ops = vec![
        json!({ "op": "custom_presets", "presets": list }),
        json!({ "op": "theme_overrides", "id": id, "value": null }),
        json!({ "op": "color_overrides", "id": id, "value": null }),
        json!({ "op": "widget_variants_remove_theme", "theme": id }),
    ];
    if was_active {
        let classic = effective_preset(state, &default_builtin());
        state.preview_theme(classic.clone());
        ops.push(json!({ "op": "theme", "theme": classic }));
    }
    state.apply(ops, tx);
    let name = preset["name"].as_str().unwrap_or_default().to_string();
    menu::undo_toast(state, format!("Тема «{name}» удалена"), Box::new(move |state: &mut S, tx: &mut Tx| {
        let back = record::normalize(&preset);
        let back_id = back["id"].as_str().unwrap_or_default().to_string();
        let mut list = custom_presets(state);
        if !list.iter().any(|p| p["id"] == back_id.as_str()) {
            let at = index.min(list.len());
            list.insert(at, back.clone());
        }
        let mut ops = vec![json!({ "op": "custom_presets", "presets": list })];
        for module in crate::catalog::desk_modules() {
            let Some(variant) = saved_variants.get(module.id.as_str()).and_then(Value::as_str) else { continue };
            if unidtk_api::widget_variants::options(&module.meta).iter().any(|(vid, _)| vid == variant) {
                ops.push(json!({ "op": "widget_variant", "theme": back_id, "id": module.id, "variant": variant }));
            }
        }
        if was_active {
            state.preview_theme(back.clone());
            ops.push(json!({ "op": "theme", "theme": back }));
        }
        state.apply(ops, tx);
    }));
}

fn reset_builtin<S: MenuHost>(state: &mut S, id: &str, tx: &mut Tx) {
    let Some(factory) = record::builtin(id) else { return };
    let factory = record::normalize(&factory);
    let prev_theme_ov = theme_overrides(state).get(id).cloned();
    let prev_color_ov = color_overrides(state).get(id).cloned();
    let was_active = state.theme_record()["id"] == id;
    let prev_active = was_active.then(|| state.theme_record());
    let mut ops = vec![
        json!({ "op": "theme_overrides", "id": id, "value": null }),
        json!({ "op": "color_overrides", "id": id, "value": null }),
    ];
    if was_active {
        state.preview_theme(factory.clone());
        ops.push(json!({ "op": "theme", "theme": factory }));
    }
    state.apply(ops, tx);
    let name = factory["name"].as_str().unwrap_or_default().to_string();
    let id = id.to_string();
    menu::undo_toast(state, format!("Тема «{name}» сброшена"), Box::new(move |state: &mut S, tx: &mut Tx| {
        let mut ops = Vec::new();
        if let Some(ov) = &prev_theme_ov {
            ops.push(json!({ "op": "theme_overrides", "id": id, "value": ov }));
        }
        if let Some(ov) = &prev_color_ov {
            ops.push(json!({ "op": "color_overrides", "id": id, "value": ov }));
        }
        if let Some(prev) = &prev_active {
            let prev = record::normalize(prev);
            state.preview_theme(prev.clone());
            ops.push(json!({ "op": "theme", "theme": prev }));
        } else if state.theme_record()["id"] == id.as_str() {
            let restored = record::normalize(&record::with_theme_overrides(
                &factory,
                &prev_theme_ov.as_ref().map_or_else(|| json!({}), |v| json!({ &id: v })),
                &prev_color_ov.as_ref().map_or_else(|| json!({}), |v| json!({ &id: v })),
            ));
            state.preview_theme(restored.clone());
            ops.push(json!({ "op": "theme", "theme": restored }));
        }
        if !ops.is_empty() {
            state.apply(ops, tx);
        }
    }));
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

fn hex_color(value: &Value) -> Color {
    value.as_str().and_then(rune::color::hex).unwrap_or(Color::WHITE)
}

fn rgb_color(value: &Value) -> Color {
    value.as_str().map(|rgb| record::normalize_rgb(&json!(rgb)).unwrap_or_default())
        .and_then(|rgb| {
            let parts: Vec<u8> = rgb.split(", ").filter_map(|p| p.parse().ok()).collect();
            (parts.len() == 3).then(|| rune::color::hex(&format!("#{:02x}{:02x}{:02x}", parts[0], parts[1], parts[2]))).flatten()
        })
        .unwrap_or(Color::WHITE)
}

fn theme_menu_geometry(press: (f32, f32), is_builtin: bool, canvas: (f32, f32)) -> (Placement, Placement) {
    let width = 196.0;
    let items_count = if is_builtin { 1 } else { 2 };
    let height = 10.0 + items_count as f32 * 32.0;
    let x = press.0.min(canvas.0 - width - 4.0).max(4.0);
    let y = press.1.min(canvas.1 - height - 4.0).max(4.0);
    let frame = Placement { x, y, w: width, h: height };
    let origin = Placement { x: press.0 - 6.0, y: press.1 - 6.0, w: 12.0, h: 12.0 };
    (frame, origin)
}

fn variant_menu_geometry(trigger: [f32; 4], options_len: usize, canvas: (f32, f32)) -> (Placement, Placement) {
    let width = 186.0;
    let max_h = (canvas.1 - 32.0).min(280.0);
    let content_h = options_len as f32 * 32.0 + options_len.saturating_sub(1) as f32 * 1.0;
    let natural_h = 10.0 + content_h;
    let height = natural_h.min(max_h);
    let x = (trigger[0] + trigger[2] - width).min(canvas.0 - width - 8.0).max(8.0);
    let below = trigger[1] + trigger[3] + 4.0;
    let y = if below + height + 8.0 <= canvas.1 {
        below
    } else {
        (trigger[1] - height - 4.0).max(8.0)
    };
    let frame = Placement { x, y, w: width, h: height };
    let origin = Placement { x: trigger[0], y: trigger[1], w: trigger[2], h: trigger[3] };
    (frame, origin)
}

/// Wraps a popup's full-size inner element inside its `surface::Morph` clip shell and a
/// constant-size keyed outer wrapper so `SetWindowRgn` never churns during the animation
/// (`r[motion.clip-morph]`, `r[shell.window-region]`).
fn morph_popup_shell<S: MenuHost>(
    key: &'static str,
    label: &'static str,
    morph: &Morph,
    theme: &Theme,
    inner: El,
    border: Color,
    shadow_alpha: f32,
    scrim: Color,
) -> El {
    let pose = morph.pose(std::time::Instant::now());
    let frame = morph.frame;
    let window = pose.clip.window(frame);
    let clipped = el()
        .absolute(0.0, 0.0)
        .size(window.w, window.h)
        .clip_rounded(pose.clip.radius)
        .child(el().absolute(-window.x, -window.y).size(frame.w, frame.h).child(inner));

    let mut shell = el()
        .absolute(window.x, window.y)
        .size(window.w, window.h)
        .radius(pose.clip.radius)
        .opacity(pose.opacity)
        .shadow(12.0, 36.0, scrim.alpha(shadow_alpha))
        .child(clipped)
        .child(
            el().absolute(0.0, 0.0)
                .size(window.w, window.h)
                .radius(pose.clip.radius)
                .border(1.0, border)
                .inert(),
        );
    if pose.open {
        shell = shell.on_press(|_: &mut S| {});
    }

    let mut out = el()
        .key(key)
        .label(label)
        .absolute(frame.x, frame.y)
        .size(frame.w, frame.h)
        .shadow(12.0, 36.0, Color::TRANSPARENT);
    // Keep the GPU glass layer outside `clip_rounded` (`site.in_layer == false`) so floating
    // theme/variant menus refract live underlying UI across open, resting, and close morphs.
    if let Some(fx) = glass_effect_layer(theme, &SurfaceSpec::popup(theme.panel_surface_color(), pose.clip.radius)) {
        out = out.child(
            el().instant_changes()
                .absolute(window.x, window.y)
                .size(window.w, window.h)
                .child(fx.instant_changes().opacity(pose.opacity.clamp(0.0, 1.0))),
        );
    }
    out = out.child(shell);
    if !pose.open {
        out = out.inert();
    }
    out
}

/// Floating right-click context menu for a theme card in the strip (`r[shell.one-morph]`).
pub fn context_menu<S: MenuHost>(state: &S, theme: &Theme, _canvas: (f32, f32)) -> Option<El> {
    let open = state.menu_ref().theme_menu.as_ref()?;
    let look = Look::panel(theme);
    let frame = open.morph.frame;
    let border = if theme.is_light_surface() { Color::WHITE.alpha(0.85) } else { theme.bg_elevated.alpha(0.14) };
    let hover = if theme.is_light_surface() { Color::WHITE.alpha(0.55) } else { theme.bg_elevated.alpha(0.12) };

    let mut list = col().w_full();

    let id = open.id.clone();
    if open.is_builtin {
        let active = state.theme_record();
        let modified = record::builtin_is_modified(&id, &active, &theme_overrides(state), &color_overrides(state));
        let mut item = row()
            .key("hit:theme-ctx-reset")
            .w_full()
            .min_h(32.0)
            .px(12.0)
            .py(6.0)
            .radius(9.0)
            .items_center()
            .child(text("Сбросить к исходным").font(look.font(13.0, 400.0)).color(look.fg).single_line());
        if modified {
            item = item.hover(hover).on_press(move |state: &mut S, tx: &mut Tx| {
                menu::close_theme_menu(state, tx);
                reset_builtin(state, &id, tx);
            });
        } else {
            item = item.opacity(0.45);
        }
        list = list.child(item);
    } else {
        let rename_id = id.clone();
        let delete_id = id;
        list = list
            .child(
                row()
                    .key("hit:theme-ctx-rename")
                    .w_full()
                    .min_h(32.0)
                    .px(12.0)
                    .py(6.0)
                    .radius(9.0)
                    .items_center()
                    .hover(hover)
                    .child(text("Переименовать").font(look.font(13.0, 400.0)).color(look.fg).single_line())
                    .on_press(move |state: &mut S, tx: &mut Tx| {
                        start_rename(state, &rename_id, tx);
                        tx.scroll_into_view(format!("hit:preset:{rename_id}"));
                    }),
            )
            .child(
                row()
                    .key("hit:theme-ctx-delete")
                    .w_full()
                    .min_h(32.0)
                    .px(12.0)
                    .py(6.0)
                    .radius(9.0)
                    .items_center()
                    .hover(hover)
                    .child(text("Удалить").font(look.font(13.0, 400.0)).color(look.status_error).single_line())
                    .on_press(move |state: &mut S, tx: &mut Tx| {
                        delete_custom(state, &delete_id, tx);
                    }),
            );
    }
    // Non-shader themes fill with `theme.surface_opacity`; shader themes leave the body clear so
    // `morph_popup_shell`'s unclipped sibling glass layer refracts live UI behind the menu.
    let mut body = col().w(frame.w).h(frame.h).padding(5.0);
    if !theme.uses_glass_shader() {
        body = body.fill(theme.panel_surface_color().alpha(theme.surface_opacity));
    }
    body = body.child(list);
    Some(morph_popup_shell::<S>("hit:theme-menu", "Меню темы", &open.morph, theme, body, border, 0.35, theme.scrim))
}

/// Floating dropdown menu for one widget's variant selector (`hit:variant-menu`, `r[shell.one-morph]`).
pub fn variant_dropdown_menu<S: MenuHost>(state: &S, theme: &Theme, _canvas: (f32, f32)) -> Option<El> {
    let open = state.menu_ref().variant_menu.as_ref()?;
    let module = crate::catalog::desk_modules().find(|m| m.id == open.module_id)?;
    let options = unidtk_api::widget_variants::options(&module.meta);
    if options.is_empty() {
        return None;
    }
    let empty = json!({});
    let config = state.layout().map(|l| &l.config).unwrap_or(&empty);
    let current = unidtk_api::widget_variants::resolve(&module.meta, config, &module.id, &module.id, &open.theme_id)
        .unwrap_or_default();
    let look = Look::panel(theme);
    let frame = open.morph.frame;
    let content_h = options.len() as f32 * 32.0 + options.len().saturating_sub(1) as f32 * 1.0;
    let natural_h = 10.0 + content_h;
    let viewport_h = (frame.h - 10.0).max(0.0);
    let border = if theme.is_light_surface() { Color::WHITE.alpha(0.85) } else { theme.bg_elevated.alpha(0.16) };
    let hover = if theme.is_light_surface() { Color::WHITE.alpha(0.55) } else { theme.bg_elevated.alpha(0.12) };
    let check_glyph = [([5.0, 12.5], [10.0, 17.5]), ([10.0, 17.5], [19.0, 7.0])];

    let mut rows = col().w_full().gap(1.0);
    for (vid, label) in options {
        let selected = vid == current;
        let theme_id = open.theme_id.clone();
        let module_id = open.module_id.clone();
        let val = vid.clone();
        let mut item = row()
            .key(format!("hit:variant-opt:{module_id}:{vid}"))
            .w_full()
            .min_h(32.0)
            .px(10.0)
            .py(5.0)
            .gap(8.0)
            .radius(8.0)
            .items_center()
            .justify_between()
            .fill(if selected { look.elev.alpha(0.12) } else { Color::TRANSPARENT })
            .hover(hover)
            .child(
                text(label)
                    .font(look.font(12.5, if selected { 600.0 } else { 400.0 }))
                    .color(if selected { look.fg } else { look.fg.alpha(0.88) })
                    .single_line()
                    .truncate(),
            );
        if selected {
            item = item.child(el().size(13.0, 13.0).shape(controls::glyph(&check_glyph, look.accent_ink, 2.2)));
        }
        rows = rows.child(item.on_press(move |state: &mut S, tx: &mut Tx| {
            menu::close_variant_menu(state, tx);
            state.apply(vec![json!({ "op": "widget_variant", "theme": theme_id, "id": module_id, "variant": val })], tx);
        }));
    }

    // Must be `col()` (column flex), never `el()` (row flex): in a row flex container with a
    // definite height, Taffy stretches `rows` to `viewport_h` along the cross axis so vertical
    // overflow collapses to zero and scrolling never activates.
    let content = if natural_h > frame.h + 0.5 {
        col()
            .key(format!("variant-menu-scroll:{}", open.module_id))
            .w_full()
            .h(viewport_h)
            .min_h(0.0)
            .scroll(rune::ScrollSpec { stick_bottom: false })
            .child(rows)
    } else {
        rows
    };

    // Non-shader themes fill with `theme.surface_opacity`; shader themes leave the body clear so
    // `morph_popup_shell`'s unclipped sibling glass layer refracts live UI behind the dropdown.
    let mut body = col().w(frame.w).h(frame.h).padding(5.0);
    if !theme.uses_glass_shader() {
        body = body.fill(theme.panel_surface_color().alpha(theme.surface_opacity));
    }
    body = body.child(content);
    Some(morph_popup_shell::<S>("hit:variant-menu", "Выбор варианта виджета", &open.morph, theme, body, border, 0.38, theme.scrim))
}

/// Compact one-line dropdown row for a widget's variant in the Appearance tab.
fn variant_row<S: MenuHost>(state: &S, look: &Look, module: &unidtk_api::modules::ModuleInfo, theme: &Value) -> Option<El> {
    let options = unidtk_api::widget_variants::options(&module.meta);
    if options.is_empty() || !state.draws(&module.id) {
        return None;
    }
    let options_len = options.len();
    let theme_id = theme["id"].as_str()?.to_string();
    let empty = json!({});
    let config = state.layout().map(|layout| &layout.config).unwrap_or(&empty);
    let current = unidtk_api::widget_variants::resolve(&module.meta, config, &module.id, &module.id, &theme_id)?;
    let current_label = options.iter().find(|(id, _)| id == &current).map(|(_, l)| l.as_str()).unwrap_or(&current);
    let name = module.meta["name"].as_str().unwrap_or(&module.id);
    let key = format!("hit:variant-trigger:{}", module.id);
    let layout_key = key.clone();
    let press_key = key.clone();
    let module_id = module.id.clone();
    let is_open = state
        .menu_ref()
        .variant_menu
        .as_ref()
        .is_some_and(|m| m.module_id == module.id && m.morph.is_open());

    let trigger = controls::select_trigger(look, key, current_label, is_open, move |state: &mut S, tx: &mut Tx| {
        menu::close_theme_menu(state, tx);
        let now = std::time::Instant::now();
        let theme_now = Theme::normalize(&state.theme_record());
        let trigger_rect = state
            .menu_ref()
            .rects
            .get(&press_key)
            .copied()
            .unwrap_or([900.0, 226.0, 162.0, 30.0]);
        let (frame, origin) = variant_menu_geometry(trigger_rect, options_len, state.canvas());
        let target_radius = theme_now.radius_card.min(14.0);

        if state.menu_ref().variant_menu.as_ref().is_some_and(|m| m.module_id == module_id) {
            if state.menu_ref().variant_menu.as_ref().is_some_and(|m| m.morph.is_open()) {
                menu::close_variant_menu(state, tx);
            } else if let Some(popup) = state.menu().variant_menu.as_mut() {
                popup.theme_id = theme_id.clone();
                popup.morph.sync_frame(frame, origin);
                popup.morph.target_radius = target_radius.min(frame.w.min(frame.h) / 2.0).max(0.0);
                popup.morph.reopen(now);
                tx.instant();
                crate::surface::keep_frames(tx);
            }
            return;
        }
        let motion = theme_now.motion();
        let morph = Morph::open_popup("variant-menu", &motion, frame, origin, 9.0, target_radius, now);
        state.menu().variant_menu = Some(VariantMenu {
            module_id: module_id.clone(),
            theme_id: theme_id.clone(),
            morph,
        });
        tx.instant();
        crate::surface::keep_frames(tx);
    })
    .on_drawn_layout_tx(move |state: &mut S, rect: [f32; 4], tx: &mut Tx| menu::remember_rect(state, &layout_key, rect, tx));

    Some(
        row()
            .w_full()
            .min_h(36.0)
            .gap(10.0)
            .items_center()
            .justify_between()
            .child(text(name.to_string()).font(look.font(13.0, 400.0)).color(look.fg.alpha(0.84)).single_line())
            .child(trigger),
    )
}

/// The miniature preview for a glass-shader theme: a soft diagonal ambient backdrop built from the
/// preview theme's own accent, panel tint and base, behind translucent mini tiles with a bright
/// specular rim — so the lens visibly shows depth (`r[theme.per-theme-colors]`: every colour is
/// the theme's own token, no hardcoded theme ids). A cyan-magenta spectral edge glint appears
/// when the theme carries chromatic dispersion.
fn glass_swatch(preview: &Theme) -> El {
    let rim = Color::WHITE.alpha((preview.glass_specular * 0.55).clamp(0.22, 0.72));
    let glint = (preview.glass_dispersion > 0.05).then(|| {
        let strength = (preview.glass_dispersion * 0.6).clamp(0.12, 0.5);
        (
            rune::color::hex("#7df9ff").unwrap_or(Color::WHITE).alpha(strength),
            rune::color::hex("#ff7ad9").unwrap_or(Color::WHITE).alpha(strength),
        )
    });
    let tile = |tint: Color| {
        let fill = preview.card_fill_color(tint).alpha(preview.glass_opacity.max(0.18));
        let mut tile = el().size(20.0, 20.0).radius(7.0).fill(fill);
        tile = match glint {
            // The spectral edge keeps the bright specular rim at its middle stop.
            Some((cyan, magenta)) => tile.border_linear_gradient(1.0, std::f32::consts::FRAC_PI_4, [(0.0, cyan), (0.5, rim), (1.0, magenta)]),
            None => tile.border(1.0, rim),
        };
        tile
    };

    row()
        .w_full()
        .gap(5.0)
        .padding(6.0)
        .radius(10.0)
        .linear_gradient(
            std::f32::consts::FRAC_PI_4,
            [
                (0.0, preview.accent.alpha(0.50)),
                (0.55, preview.tint("panel", "calm", "lilac").alpha(0.42)),
                (1.0, preview.bg_base.alpha(0.90)),
            ],
        )
        .child(tile(preview.tint("clock", "calm", "lilac")))
        .child(tile(preview.tint("folder", "folder", "mint")))
        .child(tile(preview.accent))
}

/// Compact theme card (`CARD_W x CARD_H`) painted in its own elementary tokens.
fn theme_card<S: MenuHost>(state: &S, look: &Look, preset: &Value, active: &Value) -> El {
    let id = preset["id"].as_str().unwrap_or_default().to_string();
    let is_builtin = preset["isBuiltin"] == true;
    let checked = preset["id"] == active["id"];
    // Preview shows live active values on the active card, and saved overrides on inactive built-ins.
    let shown = if checked { active.clone() } else { effective_preset(state, preset) };
    let preview = Theme::normalize(&shown);
    let surface = preview.panel_surface_color();
    let fg = preview.panel_ink();
    let accent = preview.accent;

    // Glass-shader themes (Liquid Glass and any user theme with lens optics) get an ambient
    // backdrop behind translucent mini tiles; crisp themes keep the flat swatch untouched.
    let swatch = if preview.uses_glass_shader() {
        glass_swatch(&preview)
    } else {
        match preview.card_color_mode {
            CardColorMode::Palette => row().gap(5.0)
                .child(el().size(20.0, 20.0).radius(7.0).fill(accent))
                .child(el().size(20.0, 20.0).radius(7.0).fill(preview.tint("clock", "calm", "lilac")))
                .child(el().size(20.0, 20.0).radius(7.0).fill(preview.tint("folder", "folder", "mint"))),
            CardColorMode::Single => row().gap(5.0)
                .child(el().size(20.0, 20.0).radius(7.0).fill(accent))
                .child(el().size(20.0, 20.0).radius(7.0).fill(preview.bg_base).border(1.0, fg.alpha(0.18)))
                .child(el().size(20.0, 20.0).radius(7.0).fill(fg.alpha(0.22))),
        }
    };

    let renaming = state.menu_ref().theme_rename.as_ref().filter(|(rid, _)| rid == &id);
    let label_el = match renaming {
        Some((_, edit)) => {
            let input_bg = if preview.is_light_surface() { Color::WHITE.alpha(0.85) } else { preview.scrim.alpha(0.55) };
            let edit_id = id.clone();
            el().w_full().px(4.0).py(1.0).radius(6.0)
                .border(1.0, look.accent_ink).border_layout().fill(input_bg)
                .on_press(|_: &mut S| {})
                .child(
                    controls::text_field(edit, look.font(12.0, 600.0), fg)
                        .single_line()
                        .key(format!("hit:theme-rename:{id}"))
                        .label("Название темы")
                        .on_edit(move |state: &mut S| {
                            let menu = state.menu();
                            if menu.theme_rename.as_ref().is_some_and(|(rid, _)| rid == &edit_id) {
                                &mut menu.theme_rename.as_mut().expect("checked").1
                            } else {
                                &mut menu.rename_scratch
                            }
                        })
                        .on_submit(|state: &mut S, tx: &mut Tx| finish_rename(state, true, tx)),
                )
        }
        None => text(shown["name"].as_str().unwrap_or_default().to_string())
            .font(look.font(12.0, 600.0))
            .color(fg)
            .single_line()
            .truncate(),
    };

    let mut card = col()
        .key(format!("hit:preset:{id}"))
        .size(CARD_W, CARD_H)
        .padding(10.0)
        .gap(6.0)
        .radius(14.0)
        .fill(surface)
        .border(2.0, if checked { look.accent_ink } else { Color::TRANSPARENT })
        .border_layout()
        .child(swatch)
        .child(el().grow(1.0))
        .child(label_el);

    if preview.glass_sheen > 0.0 {
        card = card.radial_gradient(
            [0.18, 0.08],
            [1.2 * CARD_W, 0.95 * CARD_H],
            [(0.0, Color::WHITE.alpha(preview.glass_sheen * 0.65)), (0.58, Color::WHITE.alpha(0.0))],
        );
    }
    if preview.glass_rim > 0.0 {
        card = card.box_shadow(Shadow { y: 1.5, color: Color::WHITE.alpha(preview.glass_rim * 0.8), inset: true, ..Default::default() });
    } else {
        card = card.box_shadow(Shadow { spread: 1.0, color: rune::color::hex("#80808040").unwrap_or(Color::BLACK), inset: true, ..Default::default() });
    }
    if preview.glass_shadow > 0.0 {
        card = card.box_shadow(Shadow { y: 4.0, blur: 10.0, color: preview.scrim.alpha(preview.glass_shadow * 0.25), ..Default::default() });
    }

    let press_id = id.clone();
    card = card.on_press(move |state: &mut S, tx: &mut Tx| {
        menu::close_theme_menu(state, tx);
        menu::close_variant_menu(state, tx);
        if state.menu_ref().theme_rename.as_ref().is_some_and(|(rid, _)| rid != &press_id) {
            finish_rename(state, true, tx);
        }
        let before = state.theme_record();
        let before_id = before["id"].as_str().unwrap_or_default().to_string();
        if before_id != press_id {
            select_preset(state, &press_id, tx);
            let name = state.theme_record()["name"].as_str().unwrap_or_default().to_string();
            menu::undo_toast(state, format!("Тема «{name}»"), Box::new(move |state: &mut S, tx: &mut Tx| select_preset(state, &before_id, tx)));
        }
    });

    if !is_builtin {
        let dbl_id = id.clone();
        card = card.on_double_press(move |state: &mut S, tx: &mut Tx| {
            start_rename(state, &dbl_id, tx);
        });
    }

    let ctx_id = id;
    card.on_secondary_press(move |state: &mut S, press: PointerPress, tx: &mut Tx| {
        menu::close_variant_menu(state, tx);
        if state.menu_ref().theme_rename.is_some() {
            finish_rename(state, true, tx);
        }
        let theme_now = Theme::normalize(&state.theme_record());
        let motion = theme_now.motion();
        let (frame, origin) = theme_menu_geometry((press.x, press.y), is_builtin, state.canvas());
        let morph = Morph::open_popup("theme-menu", &motion, frame, origin, 6.0, theme_now.radius_card.min(16.0), std::time::Instant::now());
        state.menu().theme_menu = Some(ThemeMenu { id: ctx_id.clone(), is_builtin, morph });
        tx.instant();
        crate::surface::keep_frames(tx);
    })
}

/// The "+" card at the end of the theme strip: creates a fresh neutral theme in one click.
fn add_theme_card<S: MenuHost>(look: &Look) -> El {
    let plus = [([12.0, 5.0], [12.0, 19.0]), ([5.0, 12.0], [19.0, 12.0])];
    col()
        .key("hit:preset-add")
        .label("Создать новую тему")
        .size(CARD_W, CARD_H)
        .padding(10.0)
        .gap(6.0)
        .radius(14.0)
        .items_center()
        .justify_center()
        .fill(look.elev.alpha(0.05))
        .hover_fill(look.elev.alpha(0.12))
        .border(1.5, look.fg.alpha(0.24))
        .border_dash(4.0, 4.0)
        .border_layout()
        .child(el().size(22.0, 22.0).shape(controls::glyph(&plus, look.fg.alpha(0.8), 2.0)))
        .child(text("Новая").font(look.font(12.0, 500.0)).color(look.fg.alpha(0.78)).single_line())
        .on_press(|state: &mut S, tx: &mut Tx| create_blank_custom(state, tx))
}

/// A colour well (`.menu-color`): 26 px, radius 8, adaptive border so light colours never vanish.
fn color_well<S: MenuHost>(look: &Look, key: String, colour: Color, label: &str, pick: impl Fn(&mut S, [u8; 3], &mut Tx) + Send + Sync + Clone + 'static) -> El {
    let initial = srgb_bytes(colour);
    row().key(key).min_h(34.0).gap(8.0).items_center().grow(1.0)
        .child(
            el().size(26.0, 26.0).radius(8.0).fill(colour)
                .border(1.0, look.fg.alpha(0.26))
                .box_shadow(Shadow { spread: 1.0, color: look.scrim.alpha(0.18), inset: true, ..Default::default() }),
        )
        .child(text(label.to_string()).font(look.font(12.5, 400.0)).color(look.fg.alpha(0.88)).single_line().truncate())
        .on_press(move |state: &mut S, tx: &mut Tx| {
            menu::close_theme_menu(state, tx);
            menu::close_variant_menu(state, tx);
            let pick = pick.clone();
            state.pick_color(initial, Box::new(move |state: &mut S, rgb, tx: &mut Tx| pick(state, rgb, tx)));
        })
}

fn slider_row<S: MenuHost>(look: &Look, active: &Value, spec: &NumFieldSpec) -> El {
    let stored = active[spec.field].as_f64().unwrap_or(0.0) as f32;
    let ui = to_ui(spec.field, stored);
    let field = spec.field;
    col().pt(10.0).gap(6.0)
        .child(controls::field_label(look, spec.label, &format_value(field, ui)))
        .child(controls::slider(
            look,
            format!("hit:slider:{field}"),
            ui,
            (spec.ui_min as f32, spec.ui_max as f32, spec.step as f32),
            move |state: &mut S, ui: f32, _tx: &mut Tx| {
                let mut theme = state.theme_record();
                let value = from_ui(field, ui);
                theme[field] = json!(value);
                if field == "radiusCard" {
                    theme["radiusSurface"] = json!(value + 8.0);
                }
                state.preview_theme(theme);
            },
            |state: &mut S, tx: &mut Tx| {
                let theme = state.theme_record();
                commit(state, &theme, tx);
            },
        ))
}

/// A quiet sub-group label inside «Поверхность и оптика»: 10.5 px semi-bold uppercase, muted,
/// so the three optics groups read as one structured block without competing with section titles.
fn optics_group_label(look: &Look, label: &str) -> El {
    el().w_full().pt(10.0).pb(2.0).pl(2.0).pr(2.0)
        .child(text(label.to_uppercase()).font(look.display_font(10.5, 600.0).tracking(0.66)).color(look.fg.alpha(0.45)).single_line())
}

pub fn srgb_bytes(colour: Color) -> [u8; 3] {
    let hex = colour.hex();
    [1, 3, 5].map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0))
}

fn color_grid<S: MenuHost>(look: &Look, active: &Value, fields: &[(&'static str, &'static str, bool)], prefix: &str) -> El {
    let mut wells = col().w_full().gap(6.0);
    for pair in fields.chunks(2) {
        let mut line = row().w_full().gap(8.0);
        for (field, label, is_hex) in pair {
            let (field, is_hex) = (*field, *is_hex);
            let colour = if is_hex { hex_color(&active[field]) } else { rgb_color(&active[field]) };
            line = line.child(color_well(look, format!("{prefix}:{field}"), colour, label, move |state: &mut S, rgb: [u8; 3], tx: &mut Tx| {
                let value = if is_hex { format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]) } else { format!("{}, {}, {}", rgb[0], rgb[1], rgb[2]) };
                set_field(state, field, json!(value), tx);
            }));
        }
        if pair.len() == 1 {
            line = line.child(el().grow(1.0));
        }
        wells = wells.child(line);
    }
    wells
}

pub fn pane<S: MenuHost>(state: &S, look: &Look, gutter: f32) -> El {
    let active = state.theme_record();
    let color_mode = active["cardColorMode"].as_str().unwrap_or("single").to_string();
    let palette_mode = color_mode == "palette";
    let for_mode = |m: Option<&str>| m.is_none_or(|m| m == color_mode);
    let mut pane = col().w_full();

    // 1. Edge-to-edge horizontally scrollable theme strip ending with the "+" card.
    //    No right-side clipping padding or right-edge fade hides the peeking 4th card.
    let all = presets(state);
    let can_scroll = all.len() >= 3;
    let mut theme_header = row()
        .w_full()
        .pl(16.0)
        .pr(16.0 + gutter)
        .pt(10.0)
        .pb(6.0)
        .items_center()
        .justify_between()
        .child(text("Тема").font(look.display_font(14.0, 600.0)).color(look.fg.alpha(0.95)).single_line());
    let mut theme_actions = row().gap(6.0).items_center();
    let active_id = active["id"].as_str().unwrap_or_default().to_string();
    let active_builtin_modified = active["isBuiltin"] == true
        && record::builtin_is_modified(&active_id, &active, &theme_overrides(state), &color_overrides(state));
    if active_builtin_modified {
        let reset_id = active_id.clone();
        theme_actions = theme_actions.child(
            row()
                .key("hit:reset-theme")
                .label("Сбросить тему к исходным")
                .h(24.0)
                .px(8.0)
                .radius(7.0)
                .items_center()
                .fill(look.elev.alpha(0.06))
                .hover_fill(look.elev.alpha(0.14))
                .child(text("Сбросить").font(look.font(11.5, 500.0)).color(look.fg.alpha(0.82)).single_line())
                .on_press(move |state: &mut S, tx: &mut Tx| {
                    menu::close_theme_menu(state, tx);
                    reset_builtin(state, &reset_id, tx);
                }),
        );
    }
    if can_scroll {
        let left_arrow = [([15.0, 6.0], [9.0, 12.0]), ([9.0, 12.0], [15.0, 18.0])];
        let right_arrow = [([9.0, 6.0], [15.0, 12.0]), ([15.0, 12.0], [9.0, 18.0])];
        let step = CARD_W + CARD_GAP;
        let nav_btn = |key: &str, label: &str, lines: &[([f32; 2], [f32; 2]); 2], dir: f32| {
            col()
                .key(key.to_string())
                .label(label.to_string())
                .size(24.0, 24.0)
                .radius(7.0)
                .items_center()
                .justify_center()
                .fill(look.elev.alpha(0.06))
                .hover_fill(look.elev.alpha(0.14))
                .child(el().size(13.0, 13.0).shape(controls::glyph(lines, look.fg.alpha(0.8), 2.0)))
                .on_press(move |state: &mut S, tx: &mut Tx| {
                    let (cur, max) = state.menu_ref().strip_scroll.get();
                    if max > 0.5 {
                        let next = (cur + dir * step).clamp(0.0, max);
                        state.menu_ref().strip_scroll.set((next, max));
                        tx.scroll_to("menu-theme-strip", next, 0.0);
                    }
                })
        };
        theme_actions = theme_actions.child(
            row()
                .gap(4.0)
                .child(nav_btn("hit:strip-prev", "Прокрутить темы влево", &left_arrow, -1.0))
                .child(nav_btn("hit:strip-next", "Прокрутить темы вправо", &right_arrow, 1.0)),
        );
    }
    if active_builtin_modified || can_scroll {
        theme_header = theme_header.child(theme_actions);
    }
    pane = pane.child(theme_header);

    let mut strip = row().gap(CARD_GAP).pl(16.0).pr(16.0).py(4.0);
    for preset in &all {
        strip = strip.child(theme_card::<S>(state, look, preset, &active));
    }
    strip = strip.child(add_theme_card::<S>(look));
    let strip_scroll = state.menu_ref().strip_scroll.clone();
    pane = pane.child(
        el().key("menu-theme-strip")
            .w_full()
            .h(CARD_H + 8.0)
            .scroll_x()
            .on_scroll_offset(move |at: rune::ScrollPos| strip_scroll.set((at.offset[0], at.max[0])))
            .on_wheel(|state: &mut S, ev: WheelEvent, tx: &mut Tx| {
                let (cur, max) = state.menu_ref().strip_scroll.get();
                if max <= 0.5 {
                    return false;
                }
                let delta = if ev.dx.abs() > ev.dy.abs() { -ev.dx } else { -ev.dy };
                if delta.abs() < 0.01 {
                    return false;
                }
                let next = (cur + delta).clamp(0.0, max);
                state.menu_ref().strip_scroll.set((next, max));
                tx.scroll_to("menu-theme-strip", next, 0.0);
                true
            })
            .child(strip),
    );

    // Padded content container below the edge-to-edge strip.
    let mut inner = col().w_full().pl(16.0).pr(16.0 + gutter);

    // 2. Android wallpaper picker for Sea Glass blur / custom launcher backdrop (`#[cfg(target_os = "android")]`).
    #[cfg(target_os = "android")]
    {
        inner = inner.child(controls::section_heading(look, "Обои рабочего стола", true));
        inner = inner.child(
            row()
                .w_full()
                .gap(8.0)
                .child(controls::button(
                    look,
                    "hit:android-wallpaper-pick".into(),
                    "Выбрать обои…",
                    ButtonKind::Normal,
                    |state: &mut S, _tx: &mut Tx| {
                        state.call(
                            "android_pick_wallpaper",
                            json!({}),
                            Box::new(|_: &mut S, _, _: &mut Tx| {}),
                        );
                    },
                ))
                .child(controls::button(
                    look,
                    "hit:android-wallpaper-reset".into(),
                    "Системные",
                    ButtonKind::Quiet,
                    |state: &mut S, _tx: &mut Tx| {
                        state.call(
                            "android_clear_wallpaper",
                            json!({}),
                            Box::new(|state: &mut S, _, _: &mut Tx| {
                                state.toasts().show("Используются системные обои", false, None);
                            }),
                        );
                    },
                )),
        );
    }

    // 2. Per-theme widget variants (`r[theme.widget-variants]`) — compact 1-line dropdowns, open.
    let variant_modules: Vec<_> = crate::catalog::desk_modules()
        .filter(|module| state.draws(&module.id) && !unidtk_api::widget_variants::options(&module.meta).is_empty())
        .collect();
    if !variant_modules.is_empty() {
        inner = inner.child(controls::section_heading(look, "Варианты виджетов", true));
        let mut list = col().w_full().gap(4.0);
        for module in variant_modules {
            if let Some(item) = variant_row(state, look, module, &active) {
                list = list.child(item);
            }
        }
        inner = inner.child(list);
    }

    // 3. Quick colour controls: card coloring mode + 4 core colours (Single) or Accent + Palette shuffle.
    inner = inner.child(controls::section_heading(look, "Цвета", true));
    let folder_icons = active["folderIcons"].as_str().unwrap_or("color").to_string();
    inner = inner
        .child(controls::field_heading(look, "Окраска карточек"))
        .child(controls::pills(
            look,
            "hit:choice:cardColorMode",
            &[("single", "Единый цвет"), ("palette", "Палитра")],
            &color_mode,
            |state: &mut S, value: &str, tx: &mut Tx| set_field(state, "cardColorMode", json!(value), tx),
        ))
        .child(controls::field_heading(look, "Иконки в папках"))
        .child(controls::pills(
            look,
            "hit:choice:folderIcons",
            &[("color", "Цветные"), ("mono", "Монохром")],
            &folder_icons,
            |state: &mut S, value: &str, tx: &mut Tx| set_field(state, "folderIcons", json!(value), tx),
        ));

    if palette_mode {
        inner = inner.child(
            el().pt(10.0).child(color_well(
                look,
                "hit:color-quick:accent".into(),
                hex_color(&active["accent"]),
                "Акцентный цвет",
                |state: &mut S, rgb: [u8; 3], tx: &mut Tx| {
                    set_field(state, "accent", json!(format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])), tx);
                },
            )),
        );
        let mut seen: Vec<String> = Vec::new();
        for slot in SLOTS {
            if let Some(hex) = active["palette"][slot].as_str() {
                if !seen.iter().any(|s| s == hex) {
                    seen.push(hex.to_string());
                }
            }
        }
        let mut accents = row().gap(8.0).px(4.0).pt(8.0).flex_wrap();
        for hex in seen {
            let checked = active["accent"].as_str().is_some_and(|a| a.eq_ignore_ascii_case(&hex));
            let colour = rune::color::hex(&hex).unwrap_or(Color::WHITE);
            let mut swatch = el().key(format!("hit:accent:{hex}")).label(format!("Акцент {hex}")).size(26.0, 26.0).radius(13.0).fill(colour).border(1.5, look.fg.alpha(0.24));
            if checked {
                swatch = swatch
                    .box_shadow(Shadow { x: 0.0, y: 0.0, blur: 0.0, spread: 2.0, color: look.surface, inset: false })
                    .box_shadow(Shadow { x: 0.0, y: 0.0, blur: 0.0, spread: 4.0, color: look.accent_ink, inset: false });
            }
            accents = accents.child(swatch.on_press(move |state: &mut S, tx: &mut Tx| set_field(state, "accent", json!(hex), tx)));
        }
        inner = inner.child(accents).child(
            row().gap(8.0).py(8.0).child(controls::button(look, "hit:shuffle".into(), "Перемешать цвета", ButtonKind::Normal, |state: &mut S, tx: &mut Tx| {
                shuffle(state, tx);
                menu::undo_toast(state, "Цвета перемешаны".into(), Box::new(|state: &mut S, tx: &mut Tx| restore_colors(state, tx)));
            })),
        );
    } else {
        inner = inner.child(el().w_full().pt(10.0).child(color_grid::<S>(look, &active, &QUICK_SINGLE_COLORS, "hit:color-quick")));
    }

    // 4. "Тонкая настройка" — grouped elementary settings with muted sub-headings.
    let fine_open = state.menu_ref().fine_open;
    let mut fine = col().w_full().mt(16.0).border_sides([1.0, 0.0, 0.0, 0.0], look.elev.alpha(0.10))
        .child(controls::summary(look, "hit:fine".into(), "Тонкая настройка", fine_open, |state: &mut S, _tx: &mut Tx| {
            let menu = state.menu();
            menu.fine_open = !menu.fine_open;
        }));
    if fine_open {
        let mut body = col().w_full();

        // Surface & optics (all sliders active in every theme), data-driven from the schema
        // (`r[theme.tokens-only]`: one table in `theme_schema`, no local copies here).
        body = body.child(controls::sub_heading(look, "Поверхность и оптика"));
        body = body.child(optics_group_label(look, "Прозрачность и размытие"));
        for spec in slider_specs(SliderGroup::TransparencyAndBlur) {
            body = body.child(slider_row::<S>(look, &active, spec));
        }
        body = body.child(optics_group_label(look, "Оптика стекла"));
        for spec in slider_specs(SliderGroup::GlassOptics) {
            body = body.child(slider_row::<S>(look, &active, spec));
        }
        body = body.child(optics_group_label(look, "Свет, тени и рамки"));
        for spec in slider_specs(SliderGroup::LightShadowBorder) {
            body = body.child(slider_row::<S>(look, &active, spec));
        }

        // Geometry.
        body = body.child(controls::sub_heading(look, "Геометрия"));
        for spec in slider_specs(SliderGroup::Geometry) {
            body = body.child(slider_row::<S>(look, &active, spec));
        }

        // Detailed colors & per-widget palette assignment.
        body = body.child(controls::sub_heading(look, "Палитра и поверхности"));
        if palette_mode {
            for spec in slider_specs(SliderGroup::Ink) {
                body = body.child(slider_row::<S>(look, &active, spec));
            }
            body = body.child(controls::field_heading(look, "Палитра оттенков"));
            let mut wells = col().gap(6.0);
            for pair in SLOT_LABELS.chunks(2) {
                let mut line = row().gap(8.0);
                for (slot, label) in pair {
                    let slot = *slot;
                    line = line.child(color_well(look, format!("hit:slot:{slot}"), hex_color(&active["palette"][slot]), label, move |state: &mut S, rgb: [u8; 3], tx: &mut Tx| {
                        let mut theme = state.theme_record();
                        theme["palette"][slot] = json!(format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]));
                        commit(state, &theme, tx);
                    }));
                }
                wells = wells.child(line);
            }
            body = body.child(wells).child(controls::field_heading(look, "Каким цветом окрашено"));
            let targets = record::tint_targets(crate::catalog::desk_modules().filter(|m| state.draws(&m.id)).map(|m| &m.meta));
            let labels = tint_labels();
            let theme_now = Theme::normalize(&active);
            let mut tints = col().gap(4.0);
            for (target, default, role) in targets {
                let current = theme_now.tint_slot(&target, &role, &default);
                let label = labels.iter().find(|(id, _)| *id == target).map_or(target.clone(), |(_, l)| l.clone());
                let mut dots = row().gap(4.0);
                for slot in SLOTS {
                    let target = target.clone();
                    dots = dots.child(
                        el().key(format!("hit:tint:{target}:{slot}")).size(24.0, 24.0).radius(12.0)
                            .fill(hex_color(&active["palette"][slot]))
                            .border(2.0, if current == slot { look.fg } else { Color::TRANSPARENT })
                            .on_press(move |state: &mut S, tx: &mut Tx| {
                                let mut theme = state.theme_record();
                                theme["tintMap"][target.as_str()] = json!(slot);
                                commit(state, &theme, tx);
                            }),
                    );
                }
                tints = tints.child(
                    row().w_full().justify_between().items_center().gap(8.0)
                        .child(text(label).font(look.font(12.0, 400.0)).color(look.fg.alpha(0.84)).single_line())
                        .child(dots),
                );
            }
            body = body.child(tints);
        }

        body = body.child(controls::field_heading(look, "Дополнительные цвета и статусы"));
        let detail_fields: Vec<(&'static str, &'static str, bool)> = DETAIL_COLOR_FIELDS
            .iter()
            .filter(|(.., m)| for_mode(*m))
            .map(|(f, l, h, _)| (*f, *l, *h))
            .collect();
        body = body.child(color_grid::<S>(look, &active, &detail_fields, "hit:color"));

        // Typography, motion & module lookOptions.
        body = body.child(controls::sub_heading(look, "Шрифты и анимации"));
        for (field, label, options) in choices(|id| state.draws(id)) {
            let current = active.get(&field).cloned().unwrap_or(Value::Null);
            let checked = options.iter().find(|(value, _)| value.to_string() == current.to_string()).map(|(value, _)| value.to_string()).unwrap_or_default();
            let keyed: Vec<(String, String)> = options.iter().map(|(value, label)| (value.to_string(), label.clone())).collect();
            let refs: Vec<(&str, &str)> = keyed.iter().map(|(v, l)| (v.as_str(), l.as_str())).collect();
            let field_for = field.clone();
            body = body.child(
                col().pt(10.0).gap(6.0)
                    .child(controls::field_label(look, &label, ""))
                    .child(controls::pills(look, &format!("hit:choice:{field}"), &refs, &checked, move |state: &mut S, value: &str, tx: &mut Tx| {
                        let value: Value = serde_json::from_str(value).unwrap_or(Value::Null);
                        set_field(state, &field_for, value, tx);
                    })),
            );
        }
        for spec in slider_specs(SliderGroup::Motion) {
            body = body.child(slider_row::<S>(look, &active, spec));
        }
        body = body.child(el().h(10.0));

        fine = fine.child(body);
    }
    pane.child(inner.child(fine))
}

/// The tint targets' labels: the core's two, then each module's `tints` labels.
fn tint_labels() -> Vec<(String, String)> {
    let mut labels = vec![("panel".to_string(), "Панели".to_string()), ("folder".to_string(), "Папки".to_string())];
    for module in crate::catalog::desk_modules() {
        for tint in module.meta.get("tints").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(id), Some(label)) = (tint["id"].as_str(), tint["label"].as_str()) {
                labels.push((id.to_string(), label.to_string()));
            }
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::Layout;
    use crate::menu::Menu;
    use crate::toast::Toasts;

    struct FakeHost {
        menu: Menu,
        layout: Layout,
        toasts: Toasts<FakeHost>,
        draft: Option<Value>,
        grain: rune::Pixels,
    }

    impl FakeHost {
        fn new(config: Value) -> Self {
            Self {
                menu: Menu::default(),
                layout: Layout::from_event(&json!({ "rev": 1, "instance": "t", "config": config })).unwrap(),
                toasts: Toasts::default(),
                draft: None,
                grain: rune::Pixels::new(),
            }
        }

        fn apply_local(&mut self, ops: Vec<Value>) {
            let mut cfg = self.layout.config.clone();
            let root = cfg.as_object_mut().unwrap();
            for op in ops {
                match op["op"].as_str().unwrap() {
                    "theme" => { root.insert("theme".into(), op["theme"].clone()); }
                    "custom_presets" => { root.insert("customPresets".into(), op["presets"].clone()); }
                    "theme_overrides" => {
                        let map = root.entry("themeOverrides").or_insert_with(|| json!({})).as_object_mut().unwrap();
                        let id = op["id"].as_str().unwrap().to_string();
                        if op["value"].is_null() { map.remove(&id); } else { map.insert(id, op["value"].clone()); }
                    }
                    "color_overrides" => {
                        let map = root.entry("colorOverrides").or_insert_with(|| json!({})).as_object_mut().unwrap();
                        let id = op["id"].as_str().unwrap().to_string();
                        if op["value"].is_null() { map.remove(&id); } else { map.insert(id, op["value"].clone()); }
                    }
                    "widget_variant" => {
                        let map = root.entry("widgetVariants").or_insert_with(|| json!({})).as_object_mut().unwrap();
                        let row = map.entry(op["theme"].as_str().unwrap().to_string()).or_insert_with(|| json!({})).as_object_mut().unwrap();
                        row.insert(op["id"].as_str().unwrap().to_string(), op["variant"].clone());
                    }
                    "widget_variants_remove_theme" => {
                        if let Some(map) = root.get_mut("widgetVariants").and_then(Value::as_object_mut) {
                            map.remove(op["theme"].as_str().unwrap());
                        }
                    }
                    _ => {}
                }
            }
            self.layout = Layout::from_event(&json!({ "rev": self.layout.rev + 1, "instance": "t", "config": cfg })).unwrap();
            self.draft = None;
        }
    }

    impl MenuHost for FakeHost {
        fn menu(&mut self) -> &mut Menu { &mut self.menu }
        fn menu_ref(&self) -> &Menu { &self.menu }
        fn layout(&self) -> Option<&Layout> { Some(&self.layout) }
        fn toasts(&mut self) -> &mut Toasts<Self> { &mut self.toasts }
        fn theme_record(&self) -> Value {
            record::normalize(self.draft.as_ref().unwrap_or(&self.layout.config["theme"]))
        }
        fn preview_theme(&mut self, record: Value) { self.draft = Some(record); }
        fn apply(&mut self, ops: Vec<Value>, _tx: &mut Tx) { self.apply_local(ops); }
        fn call(&mut self, _cmd: &str, _args: Value, _then: Box<dyn FnOnce(&mut Self, Result<Value, String>, &mut Tx) + Send>) {}
        fn enter_arrange(&mut self, _tx: &mut Tx) {}
        fn svg(&self, _markup: &str, _size: f32, _colour: Color) -> Option<rune::Pixels> { None }
        fn draws(&self, _id: &str) -> bool { true }
        fn settings_factory(&self, _id: &str) -> Option<crate::settings::Factory> { None }
        fn grain(&self) -> (&rune::Pixels, (f32, f32)) { (&self.grain, (0.0, 0.0)) }
        fn shortcut_icon(&self, _target: &str, _icon: &str) -> Option<rune::Pixels> { None }
        fn pick_color(&mut self, _initial: [u8; 3], _then: Box<dyn FnOnce(&mut Self, [u8; 3], &mut Tx) + Send>) {}
        fn canvas(&self) -> (f32, f32) { (1280.0, 720.0) }
        fn desk_size(&self) -> (f32, f32) { (1224.0, 664.0) }
        fn arranging(&self) -> bool { false }
    }

    #[test]
    fn slider_values_read_as_the_page_writes_them() {
        assert_eq!(format_value("glassOpacity", 0.9), "90%");
        assert_eq!(format_value("borderOpacity", 0.12), "12%");
        assert_eq!(format_value("blur", 16.0), "16 пикс.");
        assert_eq!(format_value("motionScale", 0.0), "без анимаций");
        assert_eq!(format_value("motionScale", 1.25), "×1.25");
        assert_eq!(format_value("inkDepth", 0.3), "0.30");
        assert_eq!(format_value("radiusStrip", 64.0), "пилюля");
        assert_eq!((to_ui("radiusStrip", 999.0), from_ui("radiusStrip", 64.0), from_ui("radiusStrip", 30.0)), (64.0, 999.0, 30.0));
    }

    #[test]
    fn glass_optics_values_format_from_the_schema() {
        assert_eq!(format_value("surfaceBlur", 18.0), "18 пикс.");
        assert_eq!(format_value("glassBevel", 20.0), "20 пикс.");
        assert_eq!(format_value("glassVibrancy", 1.28), "×1.28");
        assert_eq!(format_value("surfaceOpacity", 0.52), "52%");
        assert_eq!(format_value("glassRefraction", 0.68), "68%");
        assert_eq!(format_value("glassDispersion", 0.55), "55%");
        assert_eq!(format_value("glassSpecular", 0.78), "78%");
    }

    #[test]
    fn presets_list_all_three_builtins_by_stable_id() {
        let host = FakeHost::new(json!({ "theme": record::builtin("nothing-dark").unwrap() }));
        let list = presets(&host);
        let ids: Vec<&str> = list.iter().map(|p| p["id"].as_str().unwrap_or_default()).collect();
        assert_eq!(ids, ["nothing-dark", "sea-glass", "liquid-glass"]);
    }

    #[test]
    fn liquid_glass_optics_edits_autosave_across_switches() {
        let mut host = FakeHost::new(json!({ "theme": record::builtin("nothing-dark").unwrap() }));
        let mut tx = Tx::default();

        // Select Liquid Glass and edit the lens tokens: `set_field` commits through `commit`
        // (the desk_apply auto-save) straight into the built-in's themeOverrides.
        select_preset(&mut host, "liquid-glass", &mut tx);
        assert_eq!(host.theme_record()["id"], "liquid-glass");
        set_field(&mut host, "glassRefraction", json!(0.42), &mut tx);
        set_field(&mut host, "surfaceOpacity", json!(0.66), &mut tx);

        // Switch away and back: the overrides survive the round-trip.
        select_preset(&mut host, "sea-glass", &mut tx);
        select_preset(&mut host, "liquid-glass", &mut tx);
        let back = host.theme_record();
        assert_eq!(back["glassRefraction"].as_f64(), Some(0.42));
        assert_eq!(back["surfaceOpacity"].as_f64(), Some(0.66));

        // The other built-ins keep their factory optics, untouched by Liquid Glass edits.
        select_preset(&mut host, "nothing-dark", &mut tx);
        assert_eq!(host.theme_record()["glassRefraction"].as_f64(), Some(0.0));
        assert_eq!(host.theme_record()["surfaceOpacity"].as_f64(), Some(0.97));
    }

    #[test]
    fn the_choices_are_elementary_without_material_and_include_drawn_module_options() {
        let fields: Vec<String> = choices(|_| true).into_iter().map(|(field, ..)| field).collect();
        assert_eq!(&fields[..3], ["fontDisplay", "fontBody", "motionProfile"]);
        assert!(!fields.iter().any(|f| f == "material"), "hardcoded material choice must be gone: {fields:?}");
        assert!(fields.iter().any(|f| f == "mgLayout") && fields.iter().any(|f| f == "avatarColor"));
        let drawn: Vec<String> = choices(|id| id == "clock").into_iter().map(|(field, ..)| field).collect();
        assert!(!drawn.iter().any(|f| f == "mgLayout" || f == "avatarColor"), "{drawn:?}");
    }

    #[test]
    fn plus_creates_a_clean_neutral_theme_and_all_edits_autosave_across_switches() {
        let mut host = FakeHost::new(json!({ "theme": record::builtin("sea-glass").unwrap() }));
        let mut tx = Tx::default();

        // Active theme is Sea Glass (palette). Clicking "+" must NOT copy Sea Glass.
        create_blank_custom(&mut host, &mut tx);
        let created = host.theme_record();
        let custom_id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["name"], "Тема 1");
        assert_eq!(created["cardColorMode"], "single", "blank theme starts neutral, not a copy of Sea Glass");

        // Tweak non-color elementary settings on the custom theme.
        set_field(&mut host, "blur", json!(28), &mut tx);
        set_field(&mut host, "glassGrain", json!(0.4), &mut tx);
        set_field(&mut host, "borderOpacity", json!(0.0), &mut tx);
        set_field(&mut host, "fontBody", json!("'Segoe UI', 'Geist', sans-serif"), &mut tx);

        // Switch to built-in Sea Glass, tweak blur there too, then switch back to custom theme.
        select_preset(&mut host, "sea-glass", &mut tx);
        set_field(&mut host, "blur", json!(12), &mut tx);
        select_preset(&mut host, &custom_id, &mut tx);
        let back_custom = host.theme_record();
        assert_eq!((back_custom["blur"].as_i64(), back_custom["glassGrain"].as_f64(), back_custom["borderOpacity"].as_f64()), (Some(28), Some(0.4), Some(0.0)));
        assert_eq!(back_custom["fontBody"], "'Segoe UI', 'Geist', sans-serif");

        // Switch back to Sea Glass: its non-color edit survived in themeOverrides too!
        select_preset(&mut host, "sea-glass", &mut tx);
        assert_eq!(host.theme_record()["blur"], 12);

        // Reset built-in Sea Glass restores factory defaults, and undo restores the override.
        reset_builtin(&mut host, "sea-glass", &mut tx);
        assert_eq!(host.theme_record()["blur"], 0);
        let undo = host.toasts.take_action().expect("reset undo toast");
        undo(&mut host, &mut tx);
        assert_eq!(host.theme_record()["blur"], 12);
    }

    #[test]
    fn inline_rename_and_delete_with_undo_preserve_theme_identity() {
        let mut host = FakeHost::new(json!({ "theme": record::builtin("nothing-dark").unwrap() }));
        let mut tx = Tx::default();
        create_blank_custom(&mut host, &mut tx);
        let custom_id = host.theme_record()["id"].as_str().unwrap().to_string();

        // Start inline rename, type new name, cancel on Escape -> unchanged.
        start_rename(&mut host, &custom_id, &mut tx);
        host.menu.theme_rename.as_mut().unwrap().1.text = "Ночной неон".into();
        finish_rename(&mut host, false, &mut tx);
        assert_eq!(host.theme_record()["name"], "Тема 1");

        // Rename and commit on Enter -> saved in both active theme and customPresets.
        start_rename(&mut host, &custom_id, &mut tx);
        host.menu.theme_rename.as_mut().unwrap().1.text = "Ночной неон".into();
        finish_rename(&mut host, true, &mut tx);
        assert_eq!(host.theme_record()["name"], "Ночной неон");
        assert_eq!(custom_presets(&host)[0]["name"], "Ночной неон");

        // Delete active custom theme -> falls back to Nothing Classic; undo restores exact id & name.
        delete_custom(&mut host, &custom_id, &mut tx);
        assert_eq!(host.theme_record()["id"], "nothing-dark");
        assert!(custom_presets(&host).is_empty());
        let undo = host.toasts.take_action().expect("delete undo toast");
        undo(&mut host, &mut tx);
        assert_eq!(host.theme_record()["id"], custom_id);
        assert_eq!(host.theme_record()["name"], "Ночной неон");
        assert_eq!(custom_presets(&host).len(), 1);
    }

    #[test]
    fn variant_dropdown_scrolls_vertically_and_reset_sizes_button_is_removed() {
        let mut host = FakeHost::new(json!({ "theme": record::builtin("nothing-dark").unwrap() }));
        host.menu.fine_open = true;
        let theme = Theme::normalize(&host.theme_record());
        let trigger = [1060.0, 220.0, 162.0, 30.0];
        let (frame, origin) = variant_menu_geometry(trigger, 10, host.canvas());
        let zero_motion = crate::motion::Motion { profile: crate::motion::Profile::Balanced, scale: 0.0, reduced: false };
        let morph = Morph::open_popup("variant-menu", &zero_motion, frame, origin, 9.0, theme.radius_card.min(14.0), std::time::Instant::now());
        host.menu.shown = true;
        host.menu.open = true;
        host.menu.variant_menu = Some(VariantMenu { module_id: "clock".into(), theme_id: "nothing-dark".into(), morph });

        rune::ensure_headless_hooks();
        let mut rt = rune::Runtime::new(
            host,
            |state: &FakeHost, _| {
                let theme = Theme::normalize(&state.theme_record());
                let look = Look::panel(&theme);
                let mut root = el().size(1280.0, 720.0).child(pane(state, &look, 0.0));
                if let Some(dropdown) = variant_dropdown_menu(state, &theme, state.canvas()) {
                    root = root.child(dropdown);
                }
                root
            },
            (1280.0, 720.0),
            rune::Env::default(),
        );
        rt.frame(0.016);

        let before = rt.elements();
        assert!(!before.iter().any(|e| e.key.as_deref() == Some("hit:reset-sizes")), "reset-sizes button must be removed");
        let last_before = before
            .iter()
            .find(|e| e.key.as_deref() == Some("hit:variant-opt:clock:grid-second"))
            .expect("clock grid-second variant option present")
            .rect[1];

        let cx = frame.x + frame.w * 0.5;
        let cy = frame.y + frame.h * 0.5;
        rt.wheel(cx, cy, -120.0);
        for _ in 0..8 {
            rt.frame(0.016);
        }

        let after = rt.elements();
        let last_after = after
            .iter()
            .find(|e| e.key.as_deref() == Some("hit:variant-opt:clock:grid-second"))
            .expect("clock grid-second variant option present after scroll")
            .rect[1];
        assert!(
            last_after < last_before - 10.0,
            "variant dropdown must scroll vertically on wheel (before={last_before}, after={last_after})"
        );
    }
}
