# Where this code comes from

The crates in this directory are a copy of part of Rune, a native GPU UI framework by Anomaly, published under the MIT licence (see `LICENSE` next to this file).

- **Repository:** `https://github.com/anomalyco/rune`
- **Branch and commit:** `dev` at `fe9b5cfd5409a32d66958d3ecad4645197ae2c75` (2026-12-23)
- **Why a copy and not a dependency:** UniDTK owns its renderer. From the import on, this is UniDTK code; upstream changes are read and taken by hand, never pulled. The completed migration plan is [the native desktop host on Rune](../../docs/history/plan-rune-host.md).

## What was taken (42 crates)

Upstream decomposed the monolithic `rune` crate into a zero-external-GUI stack (first-party direct DX12 `rune-gpu`, Win32/COM `rune-window`/`rune-win32`/`rune-win-com`, pure-Rust layout `rune-layout`, shaping `rune-text`/`rune-font`/`rune-unicode`, codecs `rune-codecs`/`rune-jpeg`/`rune-webp`/`rune-deflate`, and SVG `rune-svg`), retiring `wgpu`, `wgpu-hal`, `naga`, `winit`, `parley`, `taffy`, `resvg`, and the vendored `core/rune/vendor/wgpu-hal` fork.

| Crate | What it is |
| :--- | :--- |
| `rune` | Umbrella framework facade re-exporting elements, runtime, layout, text, renderer, host, and windows |
| `rune-alloc` | Zero-dependency `#![no_std]` core container, hashing, byte-search, and bitflags primitives |
| `rune-core` | Colour, design tokens, themes, state machines, clocks, off-UI tasks, launch marks, and live values |
| `rune-motion` | Analytic springs, retargetable tracks, presence, layout and matched-geometry animation |
| `rune-layout` | Iterative SoA retained CSS layout engine |
| `rune-el` | Element trees (`El`), transactions (`Tx`), view contexts (`Cx`), memoization, and pure POD specs |
| `rune-edit` | Single and rich text-field editing, undo history, IME composition, `InputBudget`, and key events |
| `rune-paint` | Resolved 128-byte device-pixel paint ABI and shader constants |
| `rune-shape` | Vector shapes, paths, gradients, stroke expansion, triangulation, and `LiveShape` handles |
| `rune-vector` | Retained animated vector scene graph, keyframe tracks, path morphing, and Lottie loader |
| `rune-svg` | Pure-Rust SVG parser, compiler, and analytic AA software rasterizer |
| `rune-deflate` | Pure-Rust DEFLATE / zlib / gzip with CRC-32 and Adler-32 |
| `rune-codecs` | Pure-Rust PNG / APNG and GIF codecs |
| `rune-jpeg` | Pure-Rust baseline, extended sequential, and progressive JPEG decoder |
| `rune-webp` | Pure-Rust WebP decoder (`VP8`, `VP8L`, `VP8X`, `ALPH`, `ANIM`) |
| `rune-json` | Zero-dependency RFC 8259 JSON parser and writer (used by `frame-profile`) |
| `rune-unicode` | Pure-Rust Unicode properties, normalization, and UAX #29 / UAX #14 segmentation |
| `rune-font` | Pure-Rust SFNT/TTC/TrueType/CFF/CFF2 reader, OpenType GDEF/GSUB/GPOS shaper, and COLR/CPAL reader |
| `rune-justify` | Knuth–Plass paragraph justification |
| `rune-text-types` | POD text styling, spans, direction, locale, shape-key hashing, and icon handles |
| `rune-text-fonts` | Font registration, OS discovery, fallback routing, and bundled Inter / IBM Plex Mono fonts |
| `rune-text-raster` | Dynamic row-growing glyph atlas, Windfoil outlines, and platform glyph rasterizers |
| `rune-text` | GPU-free text shaping, layout, font discovery, glyph rasterization, and icons |
| `rune-image` | Content-addressed image decoding, `file_scaled` worker downscaling, dynamic shelf atlas, and SVG/raster codecs |
| `rune-a11y` | Accessibility tree, text navigation, and native Windows UI Automation bridge |
| `rune-runtime` | Retained UI tree, commit/layout/paint/scroll/input/selection runtime |
| `rune-runtime-a11y` | Platform-free accessibility tree builder and semantic actions |
| `rune-runtime-paint` | Frame paint pass, `PaintKeep` reuse engine, leaf painters, and headless probes |
| `rune-present` | Frame-timing, pose-telemetry, and pacing state machines |
| `rune-staging` | Per-frame GPU uploads through reused staging memory |
| `rune-gpu` | Direct DX12 GPU backend, adapter selection, and precompiled DXBC archives (`uber_dx12.dxbc`, `effects_dx12.dxbc`, `builtin_flat_dx12.dxbc`) |
| `rune-render-core` | Instanced GPU renderer, partial-damage tracker, core pipelines, and GPU residency accounting |
| `rune-render-fx` | Offscreen layer compositor, backdrop blur, Gaussian layer blur, and effect-pipeline prewarming |
| `rune-media-surface` | Zero-copy native video surfaces and refcounted video frame handles |
| `rune-media-av` | Video/audio playback, color grading, thumbnails, and Windows Media Foundation backend |
| `rune-transfer` | Clipboard and drag-and-drop payload codecs |
| `rune-shell` | Desktop shell integrations (clipboard, file dialogs, native menus, shortcuts, tray) |
| `rune-win32` | Minimal Win32 FFI bindings |
| `rune-win-com` | Minimal Windows DirectX COM vtables (DXGI, D3D12, D3D11, DirectComposition) and System32 loader cache |
| `rune-window` | First-party Win32 windowing, DPI geometry, cursors, icons, and keyboard/scancode tables |
| `rune-host` | `App`, window/overlay hosts, Win32 platform backend, frame pacing, and input translation |
| `procwatch` | Process memory and CPU telemetry |

Not taken (removed or omitted): `rune-fx`, `rune-light`, `rune-notify`, `rune-i18n`, `rune-perf`, `rune-kit`, `rune-mermaid`, `rune-highlights`, `rune-luau`, `rune-knobs`, `rune-mac`, `rune-ref`, `rune-register`, `rune-web`, `rune-wasm`, themes, examples, benches, site, and research notes.

## Upstream-native replacements for retired UniDTK patches

Several local patches carried on the older `2b7dbf2` import were retired because upstream `fe9b5cf` now provides them natively:

- **Direct DX12 cold boot & lazy shader load:** `core/rune/vendor/wgpu-hal` and `[patch.crates-io]` were deleted. Upstream `rune-gpu` talks directly to D3D12/DXGI with precompiled `.dxbc` archives (`uber_dx12.dxbc`, `effects_dx12.dxbc`, `builtin_flat_dx12.dxbc`), zero `d3dcompiler_47.dll` or WARP initialization on cold boot, `MAX_VIEWS = 32_768`, and `rune::warm_gpu(Features::empty())`.
- **Transparent child windows & taskbar exclusion:** `WindowOptions::transparent(true)` automatically enables `WS_EX_NOREDIRECTIONBITMAP` for DXGI composition surfaces, and `WindowsWindowOptions::skip_taskbar(true)` is native.
- **GPU residency & idle trimming:** `WindowHandle::{residency_sample, set_residency_detail, gpu_resource_usage}` replace custom `GpuMemory` / `wgpu` counters; dynamic row-growing text/image atlases, 2-drawable launch swapchains (`launch_drawables`), `rest()` / `trim_unused()`, and DX12 idle pool trimming are native.
- **Input & styling:** `El::on_focus_lost`, `El::hover_fill`, `El::hover_border`, `TextEdit::with_input_budget(InputBudget::chars(n).user_input_only())`, `ImageCache::file_scaled`, `ElementInfo::shadow_extent`, and post-input follow-up `poll` are native upstream APIs.

## Changes made to the copy

1. **Import & test stripping.** Each crate's `Cargo.toml`, `src/`, and Windows assets were copied without `tests/`, `examples/`, or `benches/`. Dev-dependencies and `[[test]]` / `[[example]]` / `[[bench]]` sections were stripped, and every crate sets `[lib] test = false, doctest = false` so workspace test runs build only UniDTK's own test suites. Non-Windows platform dependencies were omitted where unused, `core/rune/rune/src/tooling.rs` stubs unused `tooling` hooks when that feature is off, and all text files in `core/rune/**` keep LF line ends per `.gitattributes` (`core/rune/** -text`).
2. **Presence CSS curves (`Transition::curves`).** `rune-motion/src/{transition.rs, scene/presence.rs, scene/intern.rs}` and `rune-el/src/el/rare/cold.rs`: `Transition::curves(enter, exit)` lets presence enter/exit run on explicit CSS duration/easing curves with bit-exact interning (`CurveKey`/`AnimKey`) and equality (`transition_eq_bits`), cleared by `Transition::springs`.
3. **Font-metrics line height (`TextStyle::lh_normal`).** `rune-core/src/tok.rs`, `rune-text-types/src/spec.rs`, `rune-text/src/{layout/shape.rs, layout/line_metrics.rs, paragraphs/layout.rs}`: `TextStyle::lh_normal()` / `is_normal_lh()` stores CSS `line-height: normal` as a negative sentinel mapped to `LineHeightMode::FontMetrics`.
4. **Paint-only hover lift (`El::hover_lift`).** `rune-el/src/el/{visual.rs, visual/cold.rs, visual/cold/clone.rs, visual/cold/inspect.rs, visuals/interaction.rs}`, `rune-el/src/memo/verify/diff/visuals.rs`, `rune-runtime/src/runtime/commit/memo_reuse/same.rs`, `rune-runtime-paint/src/runtime/paint/build.rs`: CSS `:hover` translate offset mixed on the element's hover track without affecting layout or hit-testing, tracked in memo diffing.
5. **`.tgs` SVGZ guard.** `rune-image/src/{decode.rs, image.rs}`: gzip payloads are only treated as SVGZ when decompressed content starts with SVG/XML markup (`is_svg_markup`), preventing Telegram `.tgs` Lottie stickers from being decoded as SVGs.
6. **Live `WS_CHILD` DPI (`Win32Window::scale_factor`).** `rune-window/src/win32/window.rs`: queries `GetDpiForWindow(self.hwnd())` directly when live so reparented `WS_CHILD` desktop hosts pick up live display/DPI changes across all `scale_factor()` callers even when `WM_DPICHANGED` is not delivered to child windows.
7. **Desktop child-window occlusion, show-without-activation, and telemetry.**
   - `rune-win32`: added `CreateRectRgnIndirect`, `OffsetRgn`, `NULLREGION`, `RGN_AND`, `RGN_COPY`, `GetShellWindow`.
   - `rune-host/src/platform/win32.rs` + `window/surface/win/presentation.rs`: `show_child_without_activation` (`SW_SHOWNOACTIVATE` for `WS_CHILD` hosts) and `live_scale`.
   - `rune-host/src/platform/win32/occlusion.rs`: root-aware Z-order tracking (`GA_ROOT`) for `WS_CHILD` hosts excluding Explorer desktop shell layers (`Progman`/`WorkerW`/`SHELLDLL_DefView`/`SysListView32` owned by `GetShellWindow()`'s PID), child-rect and `GetWindowRgn` intersection clipped to root monitor bounds, lock/UAC `OpenInputDesktop() == NULL` -> `Covered`, `recheck()` helper, and public `win32_occlusion` test/telemetry exports.
   - `rune-present/src/timing/surface_stats.rs` + `rune-host/src/{frame/surface_stats.rs, window/host/any_host/turn.rs}`: `SurfaceCounts::wait_cancelled` tracking wait cancellations separately from timer wakes.
8. **Covered-boot commit hook, runtime inspection, and region queries.**
   - `rune-runtime` + `rune-runtime-paint`: `PaintState::drawn_commit`, `Runtime::{keyed_regions, focus_takes_keys, has_committed, commit_seq, allow_injected_keys, blur_on_focus_lost, presses}`, and single-step cold covered-boot commit in `covered_wake`.
   - `rune-host`: `App::on_tree_committed`, `WindowSpec::on_tree_committed`, `check_commit_transition`, `AppHandle::inspect` (quiet UI-thread runtime read without requesting a frame), and `win32_telemetry` exports.
9. **Host inspector controls, offscreen RGBA capture, and input injection.**
   - `rune-host/src/{window/keys.rs, render/offscreen.rs, window/wake.rs, window/handler.rs, window/handle.rs, window/host.rs, window/host/init.rs, window/win32/look.rs, window/host/lifecycle.rs, window/host/events/user.rs}` + `rune/src/lib.rs`: `InjectedKey`, `WindowHandle::{recheck_occlusion, set_ignore_cover, inject_key, inject_focus_lost, sync_viewport, capture_rgba}`, `Renderer::capture_runtime_core_async`, `readback_staging_layout` (`> 4 MiB` dedicated readback threshold), `unpremultiply_to_straight_rgba`, and `modifiers_state_from_mods`.
10. **Explicit hook bootstrap instead of Windows `.CRT$XCU` static constructors.**
   - Removed the `#[used] #[unsafe(link_section = ".CRT$XCU")]` constructors in `rune/src/runtime/host_hooks_bootstrap.rs` (`REGISTER_HOST_HOOK_BOOTSTRAPS`) and `rune-shell/src/open_url/instance.rs` (`REGISTER_WINDOW_SHELL_HOOKS_BOOTSTRAP`), which otherwise pinned DX12, shaders, media-av, paint, a11y, and shell into every test binary linking `rune` (bloating 0.8 MB unit-test crates to 35 MB ThinLTO targets). Added `rune::ensure_headless_hooks()` alongside `rune::ensure_el_hooks()` in `rune/src/lib.rs`; desktop host entrypoints call `rune::ensure_el_hooks()` and headless unit tests call `rune::ensure_headless_hooks()`, restoring ThinLTO / `lld` dead-stripping.
