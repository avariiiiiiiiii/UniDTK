# The native shell and the widget contract

The native desk (`core/desktop`, the `unidtk-shell` library, drawn by Rune) replaces the page step by step ([the Rune host plan](../dev/plan-rune-host.md)). This chapter states what the shell owns, what a module's widget owns, and the contract between them. The page's own rules stay in [desk.md](desk.md), [motion.md](motion.md) and [surfaces.md](surfaces.md); the shell keeps them, and this chapter says how.

## Who owns what

r[shell.widget-contract]

A module that draws on the native desk has a third half, `modules/<id>/native/`, the crate `unidtk-native-<id>` ([modules.vertical-slice](modules.md#r-modules.vertical-slice)). It implements `unidtk_shell::widget::Widget` and exports one `WidgetType` (its module id, the kernel events it receives, how one is made, and whether it is `overlay_only`). The `unidtk-desktop` binary (`core/desktop/main.rs`) registers every native half; `toolchain/build.rs` fails the build when a half is missing from that list or from the application's dependencies.

The shell owns, once, for every widget:

- where the card lands: the record, its anchor, the theme's preset size, the module's `defaultPlacement` ([desk.positions](desk.md#r-desk.positions));
- the card's chrome in both materials, with its grain, sheen, wash and shadows ([theme.tokens-only](desk.md#r-theme.tokens-only)), the header of a header card, the strip radius;
- the one surface morph from tile to surface ([shell.one-morph](#r-shell.one-morph));
- the nesting zone ([desk.nesting](desk.md#r-desk.nesting)), arrange mode, the hit region;
- the wake schedule ([shell.wake-schedule](#r-shell.wake-schedule)) and the kernel link.

A widget owns only what is its own: what it draws inside the chrome (`content`), unclipped decorations around its tile (`tile_decor`), the size of its surface (`surface`), an independent popup surface over a stationary tile (`overlay`, with an unclipped `overlay_popup` layer such as a context menu), its compact form for a host's zone (`compact`), the controls it adds over its tile in arrange mode (`arrange_tools`), and how it answers the kernel's events, reconnects (`on_connected`, `on_gap`), a timer, Escape, a press on the bare desk, the wheel (`Widget::wheel` over its tile, `Widget::overlay_wheel` over its open overlay), and keyboard input (`Widget::key` while it is the open surface). The native window never receives a real wheel, because it is a child of the desktop: the kernel's `WH_MOUSE_LL` hook sends one over the host's region as the control message `wheel` (window pixels, scaled by the host window's own DPI, and whether it is a touchpad's, which follows the system's scroll direction). The kernel forwarder coalesces pending wheels in a single slot so a wheel burst never evicts keys or focus-loss signals, and stamps each wheel with `surface_epoch` so a wheel queued for a dismissed overlay cannot hit a newer one. A wheel over a card's tile reaches `Widget::wheel` in whole notches; a wheel over an open overlay reaches `Widget::overlay_wheel` and over an open container surface reaches `Widget::surface_wheel`, both in the surface's own points with the raw delta and the `touchpad` flag. While the menu or arrange mode is open the shell routes no wheel.

What a module declares as data lives in its `metadata.json` ([modules.metadata](modules.md#r-modules.metadata)): `"chrome": "bare"` (the widget draws the whole card, no header; the default is a header card), `"flatChrome": "none"` (under the flat material the card paints nothing of its own and does not clip: a transparent strip whose glow is not cut), `"radius": "strip"` (a full pill under jelly), `instanceSize` (an added instance's size), `container`, `embeddable`, `singleton`, the tints and the default placement. `build.rs` refuses any other value of `chrome`, `flatChrome` or `radius`, and an `instanceSize` without a numeric `w` and `h`.

A widget reads through a `View` (the theme, the motion tokens, the local time, its tile and box, the morph's progress, the shell's grain texture, and the shared image cache via `image_file` / `image_load`) and writes through an `Act` (kernel commands whose answers come back to it, its own record through `desk_apply`, toasts, its surface or overlay). It never holds the shell's state. A `virtual_rows` builder gets `&Host` rather than a `View` (Rune ties the closure to the window's state), so `View::host` is not public; `Host::widget_view(id)` returns the same view the shell passes, for a row builder that needs the theme, ink or tile, and `Host::widget::<W>(id)` gives read-only access to the mounted widget (for example, its live `TextEdit` during inline rename).

The shell passes the effective `widgetVariant` in the record it gives `Widget::sync` and `WidgetType::make`, resolved by the shared [variant contract](desk.md#r-theme.widget-variants). A widget may override its card's transparent chrome with `Widget::clear_chrome`, its resting corner radius with `Widget::card_radius` (so a circular player disc keeps a full circle independently of `radiusCard`), and its canonical resting size and arrange-mode resize rules with `Widget::normalize_size` and `Widget::resize` (so strip widgets such as the Glyph Bar stay aspect-locked and inside the desk canvas without module hardcoding in the shell).

A module's settings pane has two parts. The declared fields ([modules.settings-contract](modules.md#r-modules.settings-contract)) are the shell's: `settings_pane::GenericPane` reads `settings_get`, draws a switch, a text or number field, pills, or a list of rows with add and remove for each declaration (a `Record` is left to the module), writes one field at a time through `settings_set` with the version it read, shows a refusal under its field, reads again when the version moved, and draws a `secret` field with `.secure().revealed(true)` so `udtk host tree` never reads it. A `WidgetType` can also register a `settings` factory for a live section of its own (VPN: the link, the device id, the home server), drawn below the declared fields (`settings_pane::Composite`). The shell offers "Configure…" on a module sheet when the module declares settings (`settings_specs`, loaded with the menu's lists) or registers a factory, even when the tile is hidden or the module is off. The shell owns the menu navigation and mounts one pane per opening. `Settings::load` reads from the kernel and `Settings::pane` draws the module's controls with the menu's `Look`. `settings::View` binds presses and text edits to that pane, and `settings::Act` sends commands through the existing UI door and reports results through menu toasts.

## Identity

r[shell.widget-identity]

A widget lives under its desk id (the module id, or an instance's id) with a generation. The shell makes, keeps and drops widgets so they are the ones the layout shows, and tells each its record when the layout changes. A handler a widget binds (`View::on`, `View::on_drag`, `View::edit`) finds the widget again by its id when the press arrives; a widget gone meanwhile is not found and nothing happens. An answer to a command (`Act::call`) reaches the widget only if it is the same generation; a widget made later under the same id never receives the old one's answer.

Every element a widget keys carries its desk id, so two instances of one module never share a key.

Each settings opening has a generation of its own. The shell accepts its input and command replies while that generation is open. The menu can still draw the pane as it slides out.

## The morph

r[shell.one-morph]

Every object-to-surface open on the native desk is one morph, driven frame by frame by the shell from one progress value, with the page's curves ([motion.clip-morph](motion.md#r-motion.clip-morph)):

- the card is laid out at its surface's box from the first frame; what moves is the clip, from the tile's rectangle and radius to the whole box and the surface radius;
- the open runs on `expoOut` over `calculateDuration` of the growth;
- the close runs on `surfaceExit` through three keyframes: from where the clip is, to 85 % of the way at 0.8 with the tile's radius, to the tile; it lasts `0.65 x T x sqrt(r)`, `r` the share of the way still to go;
- a reversal starts the other leg from the clip as it is ([motion.reversal](motion.md#r-motion.reversal));
- the jelly wash fades in over 0.3 of the open on `expoOut` and out over the second half of the close on `surfaceExit`;
- the content is not faded: the clip alone reveals and hides it, as the page opens widgets with their body transitions off;
- the header's icon flies from the tile into the box, and a widget flies its own parts with `View::fly`, which places a rectangle between the tile and the surface at the morph's progress ([motion.shared-flight](surfaces.md#r-motion.shared-flight));
- whatever starts, turns or closes a morph (the shell's open and close, the menu's sheet) calls `surface::keep_frames` in the same handler: Rune runs a frame's `poll`, which steps the morph, before the input of that frame, and every commit here is `instant`, so without the call no frame follows the press and the morph waits for the next timer wake.

Every other element that appears and leaves (a toast, the arrange island, a resize handle, a widget's arrange tools) enters and leaves on the page's token and easing through `Motion::presence`, which gives Rune's `Transition` the CSS curve in place of its presence springs ([motion.canonical-tokens](motion.md#r-motion.canonical-tokens)). A paint change Rune moves on a spring (a border that turns 14 % in arrange mode, a switch's track) takes one without bounce over the same token.

A morph can always be taken back: a press on a card that is opening (its header, its body, a bare card anywhere) folds it from where it is, and a press on one that is closing opens it again from where it is ([motion.reversal](motion.md#r-motion.reversal)). The page blocked both (`pointer-events: none`); the native desk does not. A press on the bare desk outside the shell (the kernel's mouse hook sees it land on `Progman`, `WorkerW` or the icons) closes the top layer, as the page's outside-click listener hears presses on the desk only; a press in another window takes the keys back from the shell and closes nothing. One surface is open at a time ([motion.widget-integrity](motion.md#r-motion.widget-integrity)); a closing one draws above the cards at rest, the one opened last on top.

A surface's box is either a fixed rectangle (`SurfaceSize::Box`) or the widget's own content (`SurfaceSize::Body`), and for `Body` the shell adds the nesting zone's height: a card with nothing nested is exactly as tall as what it draws, and one that hosts widgets grows by their compact heights, as a folder grows with its items. A header card counts its own chrome in the number it reports. A widget may name `Widget::surface_anchor` (`SurfaceAnchor::GrowLeft` / `GrowRight`) so the box grows from one edge of its tile instead of being centred; the shell clamps it inside the canvas with the usual 10 pt margin and passes the real `tile_in_box` to `surface()` and `content()`.

A widget whose popup floats over a stationary tile (such as the MP3 player's library, settings, or graph panel) opens an overlay (`Act::open_overlay`) instead of morphing its card. The card stays in place while the overlay opens from the pressed zone's rectangle and radius, smooth-resizes on `--dur-layout` (`Act::resize_overlay`, e.g., when switching between settings and the graph), reverses from its live frame on reopen, and notifies `Widget::overlay_closed` once the close completes. Every overlay frame is centred on its tile and clamped inside the desk canvas with a 10 pt margin, so a popup near a display edge never clips off-screen (#483).

An `overlay_only` widget has no resting desk tile. When it is enabled the shell mounts it, keeps its `Widget::content` as `None`, and lets it open a canvas-centred overlay through `Act::open_canvas_overlay(size)` (clamped with a 16 pt desk margin) on the same morph. `Widget::overlay` draws the surface, `Widget::overlay_popup` draws its floating context menu, and `Widget::key(&mut self, event, act) -> bool` receives unhandled keys while it is the open surface. The Explorer is the first such module (`modules/explorer/native`); an Explorer opened from a desk folder shortcut passes that shortcut's rectangle as the morph origin, while Win+E falls back to the centred origin.

Inner popups and pane transitions live on the same timeline without owning separate animations. A widget opens one in its own drawing coordinates with `Act::open_popup(key, target, origin, origin_radius, target_radius)` (fading popup surface) or `Act::open_transition(...)` (opaque view clip), closes it with `Act::close_popup(key)`, and draws its content clipped by the pose from `View::morph(key)` (see `surface::clip_el`): the content is laid out at the full target box from the first frame and only the clip moves. The shell steps every local morph in `poll`, wakes frames while it runs, drops it when a close finishes, and drops all of a widget's local morphs when its card or overlay closes. Calling `open_popup` again with a new target retargets from the current visible box (async content growth); a closing morph reopens from its live pose; a settled view transition starts over from the newly clicked origin, and a running one turns from its live clip. A popup that is folding stays drawn inert from the widget's snapshot until its morph ends, so Escape and outside clicks close the top layer (LIFO) instead of cutting it away. `surface::project_origin` projects a trigger rectangle into the target frame when the trigger lies outside it (a sidebar row opening the main pane, a filter tab opening the chat list, a picker button opening the menu above it), so the clip starts as a full-size patch at the nearest edge. The core "+ Виджет" popover, folder context menu, VPN server picker, MP3 and Explorer context menus, all Telegram popups (accounts, chat/message menus, forward picker, confirmation, lightbox, mentions, player) and Telegram's chat-list/main-pane/settings/auth transitions use this path.

`Widget::key` runs before the shell's global Escape handling whenever no menu, rename or arrange session owns the keyboard; a focused text input consumes its own keys first. Return `true` when the widget handled the key so the shell does not also act on it.

## Waking

r[shell.wake-schedule]

The desk wakes at the earliest of what is due: each widget's own wake (`Widget::wake`, the seconds until it has something new to show), the toast's end (a toast shown before the startup snapshot or the first layout still arms its wake), the menu's slide-out, the end of the settle after arrange mode (one motion step in which the desk takes no press, `body.arrange-settling`). A widget's wake is never sooner than a frame, so a widget that asks for "now" does not spin the desk. While a morph runs the desk draws every frame and then stops. An idle desk wakes only when a widget asks: the clock once a second or once a minute by its face, a VPN panel every 3 s while it is on screen.

While the window is off screen (`App::on_visibility`: minimised, hidden, or covered whole where the system says so) no widget is woken for its timers, and high-frequency visual streams (`audio-bands`) are unsubscribed at the link and dropped before waking the UI thread; when the desk returns, the stream re-subscribes, the schedule runs at once, and each widget catches up (session 152).

r[shell.redraw-on-change]

The host is one full-screen window and Rune has no partial present, so a frame redraws all of it. A kernel event draws the desk again only when a widget asked for it (`Act::redraw` in its `on_event`; `Host::deliver_event` returns the request and the link delivers through `AppHandle::update_if`): the Glyph Bar asks when the volume it shows changed, and an event no widget listens to presents nothing. Command replies still draw (session 152: events first; the replies are the next step).

## Startup

The native window starts hidden and outside the taskbar. Explorer discovery stays on a worker under [kernel.no-blocking-main-thread](kernel.md#r-kernel.no-blocking-main-thread). The UI thread validates and parents the window as `WS_CHILD`, then Rune orders it in with `SW_SHOWNOACTIVATE`.

The first desk tree waits for the layout, disabled modules, and folders. The deadline is 750 ms from window creation. On timeout the shell uses the data already received and seeds the default layout if the kernel has supplied none. Later replies update the desk normally. Optional shortcut-target checks run independently of the first tree.

## The window region

r[shell.window-region]

The shell is one window over the whole desk; a window region (`SetWindowRgn`) decides where it takes the pointer, so a press anywhere else reaches the desktop, in any process. A region also clips what the window shows. It is the union of every `widget:` element (a card's whole box) and `hit:` element, each with at least 8 pt round it for a focus ring or an outline, and every card's painted body (`card:`), each with as much as its own shadows reach (`ElementInfo::shadow_extent`). Unclipped tile decorations (`tile_decor`) and overlay popups (`overlay_popup`) carry `card:` or `hit:` keys so the region never clips them. A shadow is never cut, and a card that morphs keeps one region from the start of the morph to its end: its box does not move, and its body, which has no shadow while it is open, stays inside it. A leaving element stays in the region until its presence opacity reaches zero, so the exit transition is painted instead of being cut with the removal commit; hit-testing already skips a leaving subtree. A press inside the region that no element takes (a shadow's reach, the part of a growing surface's box the clip has not reached) is a press on the desk; every surface takes the presses inside itself. Each rect is where the last frame drew the element, or, when a commit came after that frame (a covered desk commits without drawing), where that commit placed it: the region always describes the committed tree, so the first press after a start lands.

Every child of the shell's root and every card is keyed. Rune knows an unkeyed element by its place among its siblings, and a card that opens over the others, or the grid arrange mode puts in front, changes those places.

## The backdrop

r[shell.backdrop]

A card of either material blurs what lies under it (`backdrop-filter: blur(--theme-blur)` on `.widget-card`). The shell is a transparent child of the desktop, so what lies under a card is the wallpaper, which the window cannot read. The shell reads the wallpaper itself (the file, `WallpaperStyle`, `TileWallpaper`, the desktop colour), lays it out on the primary display as Windows does, and blurs a quarter-size copy once, on a worker, when the wallpaper or the theme's blur changes. A card draws its part of that copy under its glass or its jelly; when another card lies under it, that card is not in the blur (the page blurred what it drew, cards included).
