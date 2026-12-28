# The Desk, the Menu, and Themes

The desk is the window behind the icons, with widgets on it. This chapter states how widgets are placed, how they nest, and how a theme paints them. Animation has its own chapters, [Motion](motion.md) and [Surfaces](surfaces.md).

## Placing widgets

r[desk.positions]

A widget's position is `config.positions[id]`: `x` and `y`, plus a corner anchor `anchor ∈ {tl, tr, bl, br}` with its offset `ax`/`ay`. `placeOnCanvas` in `core/ui/unidtk-core.js` reads it; without an `anchor` the corner is `tl`. Arrange mode snaps to a 16 px grid and to corners, and writes the corner on "Done"; "Undo" or Esc restores everything it touched. The arrange island stands at the right edge, in the slot of the side menu; `config.arrangeSide` (`"left"` or `"right"`) is the user's choice of edge, a preference that "Undo" does not revert.

r[desk.position-merge]

A host other than the page changes the layout only through `desk_position_set {id, x?, y?, ax?, ay?, w?, h?, anchor?, version?}` (one widget's position) or `desk_apply {ops, baseRev?}` (a list of named operations applied together: `position`, `place` (a plain place, the corner pin dropped), `set_position` (a whole record back), `settings` (a widget's own named settings beside its geometry, never a geometry field), `forget`, `positions` (the whole map back), `structure` (`hidden`, `instances`, `nested` back), `hide`, `show`, `nest`, `eject`, `add_instance`, `remove_instance`, `arrange_side`, `theme`, `theme_overrides`, `color_overrides`, `custom_presets`, `widget_variant`, `widget_variants_remove_theme`), never by writing the layout whole. With `baseRev`, a layout that changed since that revision is refused as `conflict`; a caller that computed its operations from a snapshot (arrange mode, an undo) reads the layout again. `desk_apply` with nothing stored starts from the modules' first-run layout (`getDefaultWidgetConfig`), and it and `desk_layout_get` see the layout migrated as the page migrates it on load (`migrateWidgetConfig`). The kernel validates the fields (module settings are refused by `position` and go through `settings`), merges them into `positions[id]` inside one redb write transaction, and publishes the state event `desk-layout-changed {rev, instance, config}` with the whole blob (`instance` names the kernel run, because revisions start from the clock and two runs do not compare). `desk_layout_get` answers `{rev, instance, config}`; a frame with a higher `rev` is newer than that answer. Commit and publication happen under one lock, so frames leave in commit order, and the page's whole-layout save (`save_widget_config`) goes through the same lock and publishes too. `desk_position_set` into a missing layout is refused: the page seeds the first layout from the modules' default placements. While `desk.host` is `native` the page does not exist, so the host is the only writer. The record also carries `w`, `h` and `version` (the clock face), which `desk.positions` does not list. Code: `core/kernel/desk_layout.rs`.

r[desk.relayout-not-reset]

The widget canvas is never reset (`widgetsCanvas.innerHTML = ""`) when the geometry changes, the window moves between monitors, or `display-changed` fires. `relayoutWidgets()` moves and resizes the existing widgets, so their state, network connections, and the user's input survive.

r[desk.folders]

A folder shortcut (`FolderItem`: `target`, `args`, `kind`) refers to the real target, not to a copy of a `.lnk` file. Start menu entries, icons, and launching go through `core/kernel/start_menu.rs`, which runs COM on an STA thread; editing on the desk is `folder-body.js`.

r[desk.no-blocking-dialogs]

An irreversible action runs at once and is offered back as a 5 second "Undo" toast (`toast.js`). `alert` and `confirm` are not used.

## Nesting

r[desk.nesting]

A widget can live inside another widget instead of on the desk (`core/ui/nesting.js`). Two `metadata.json` fields decide it: `container` (the widget hosts others; folders always do) and `embeddable: {module, render}` (the file and export that draw the compact form). `canNest(child, host)` is the only gate: it rejects a widget inside itself, a host that is not a container, a container as a child, and a child without `embeddable`.

Nesting is one level deep, so a cycle cannot exist. `config.nested` (`{hostId: [childId]}`) is the user's intent and is never trimmed. `effectiveNested(stored, widgets)` computes what applies now: a child whose host is absent shows on the desk until the host returns, and a child listed twice belongs to the first host.

## Themes

r[theme.tokens-only]

Appearance comes from tokens, never from hardcoded values: `--dur-*`, `--ease-*`, `--r-*`, `--blur-*`, `--theme-*`, `--z-surface-*`. The source of truth is `core/ui/motion.js` for timing and `core/ui/theme.js` for presets; the values in `:root` of `core/ui/styles.css` are only a fallback.

`core/ui/theme.js` ships two built-in presets, Nothing Classic and Sea Glass, plus user themes created from a clean neutral baseline via the horizontal theme strip's `+` card. Schema v5 composes every theme from orthogonal elementary properties (`cardColorMode`: `"single"` or `"palette"`, `folderIcons`: `"color"` or `"mono"` in opened desk folders, `borderOpacity`, unified surface optics `glassOpacity`/`blur`/`glassGrain`/`glassSheen`/`glassRim`/`glassDepth`/`glassShadow`/`shadowOffset`/`surfaceTint`, automatic OKLCH light/dark polarity and readable ink, geometry, and typography) rather than a hardcoded `material` preset; v4 records migrate losslessly in place. A preset changes only appearance: positions are user data, sizes are preset defaults, and the user's edits win. Every edit auto-saves immediately into the custom theme record (`customPresets`) or the built-in override map (`themeOverrides`). The theme is applied before the first paint from the `paint` cache, and a change fires `unidtk-theme-changed`. The native host reads the same stored record and normalizes it as `normalizeTheme` does (`core/desktop/theme.rs`): the built-in preset of the same id is the base, Nothing Classic otherwise, and all elementary optics and font stacks come from it, never from constants in a widget.

r[theme.module-contracts]

`theme.js` and the menu name no module. A module declares its share of the theme in `metadata.json`: `tints [{id, label, default, role}]` (a surface that can be tinted; `default` is a palette slot; `role` groups targets that share one color when colors are shuffled) and `lookOptions` (module settings that belong to the theme). `registerThemeContracts(modules)` reads them.

r[theme.widget-variants]

A widget with several appearances declares `variants` in its `metadata.json`: a default id and at least two `{id, label}` options (Clock, Glyph Bar, MP3 Player). The shared API in `core/api/src/widget_variants.rs` resolves `config.widgetVariants[themeId][moduleId]`, which applies to every instance of that module. Both hosts offer the active theme's widgets in the appearance menu and every theme's choice in the widget sheet. Native writes use one `desk_apply` operation per binding; the layout event updates existing widgets.

Without an explicit binding, `legacyPositionField` may name an older per-instance setting; invalid ids fall back to the module default. `themeDefaults` and `legacyMaterialDefaults` migrate older appearances into bindings without overwriting the user's choices. Once bound, changing card coloring or optics never selects a variant. New blank custom themes start from each module's default variant rather than copying the active theme's bindings; deleting a theme removes its bindings and undo restores them under the original theme id. The build validates declarations.

r[theme.contrast]

A theme declares `onAccentRgb`, the color of text on the accent. `Theme::normalize` applies `readable_on(accent, on_accent)` (`>= 4.5:1` WCAG AA, else the higher-contrast of white and near-black `#101014`) so solid accent buttons, badges, and avatars stay readable for any user-chosen accent. Foreground accent text, icons, borders, and tinted pills painted directly over a card or panel surface use `Theme::accent_ink_on(surface)` (`View::accent_ink()` / `Look::accent_ink`), which keeps the accent exact when contrast is at least `4.5:1`, shifts OKLCH lightness preserving hue when needed, and falls back to readable surface ink for near-achromatic low-contrast accents.

r[theme.per-theme-colors]

Each built-in theme's user edits are stored per theme id in `config.themeOverrides` (all style fields: colors, palette, `tintMap`, optics, geometry, fonts) with `config.colorOverrides` kept as a legacy fallback; custom themes persist their full normalized record directly in `config.customPresets`.
