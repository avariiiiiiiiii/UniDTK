# Plan: Liquid Glass v2 optical polish (Apple iOS 26 / macOS Tahoe parity)

This note captures the next optical iteration for UniDTK's native GPU Liquid Glass shader (`core/ui/shaders/liquid_glass.hlsl`), `GlassCompositor` (`core/ui/glass_compositor.rs`), and `surface_chrome.rs`, following the initial v1 release in Session 192 and side-by-side review against Apple's real iOS 26 / macOS Tahoe Liquid Glass material model.

All work in this plan stays strictly token-driven (`r[theme.tokens-only]`, `r[theme.per-theme-colors]`, `r[theme.contrast]`), module-agnostic (`r[kernel.core-invisible]`, `r[modules.no-module-to-module]`), and unified on `surface::Morph` (`r[shell.one-morph]`), with zero edits to `core/kernel/` or `core/rune/`.

---

## 1. Visual gaps observed in v1 (especially in light / clear glass)

Testing v1 live on bright fluted wallpaper (`#DCDCDC` with crisp vertical grooves and a saturated purple flower) — both in dark smoked mode and when inverted to light clear glass (`bgBase: #ffffff`, `fg: #000000`) — exposed five concrete optical differences from Apple's Liquid Glass:

1. **Milky gray haze & dark bottom shading inside clear glass:**
   - In light mode, linear `lerp(bg, tint_rgba.rgb, frost_a)` mutes crisp wallpaper flutes into flat gray frost, while `glass_depth` darkens the lower bevel band (`col *= 1.0 - saturate(grad.y) * rim_band * depth * 0.18`), giving the bottom of tiles and pills a muddy gray cast.
   - Real Apple Liquid Glass keeps the interior plateau nearly crystal-clear (preserving and slightly boosting wallpaper contrast/vibrancy), while the bottom inner edge glows brightly with **internal transmitted caustics** rather than grey shadow.

2. **Bezel refraction lacks true Snell convex squircle compression at the rim:**
   - v1's polynomial `slope = (1 - edge_t) * sqrt(1 - edge_t^2)` bends lines gently, so vertical flutes approach the border almost straight instead of sharply compressing and wrapping inward right along the final 8–14 px glass lip.
   - Real Liquid Glass models a **continuous-curvature squircle bezel** (`y = (1 - (1 - x)^4)^(1/4)`) with physical **Snell's Law refraction** (`IOR ≈ 1.45–1.50`): flat or subtly magnifying (~2–3%) across the interior, then steeply compressing and pulling surrounding backdrop pixels inward right along the grazing edge.

3. **Artificial pink/cyan neon tint on uniform backdrops instead of pure physical dispersion:**
   - v1 added a fixed decorative `prism` term (`cyan` top-left + `magenta` bottom-right) along the specular lip. On dark smoked glass it read as neon sheen, but on bright/white clear glass it painted visible pink/cyan patches over white wallpaper where no colour boundary existed.
   - In Apple's optical model, the specular rim itself is **pure achromatic crystal white/silver**, while rainbow chromatic aberration appears **strictly from real wavelength-dependent Snell refraction** (`IOR_R < IOR_G < IOR_B`) across genuine high-contrast edges in the underlying wallpaper or live UI.

4. **Flat hairline border over the shader softens the razor specular edge:**
   - `paint_surface` currently strokes an ordinary `1.0 pt` Rune border on top of shader surfaces, partially muting the shader's own sub-pixel Fresnel rim.
   - Apple's Liquid Glass relies on a **razor-sharp 1–1.5 px dual-diagonal specular rim** (peaking sharply at both top-left key entry and opposite bottom-right exit bounce), paired with an ultra-subtle micro-contrast hairline (`~0.08` dark edge on light glass) and a soft, airy floating drop shadow rather than a heavy side halo.

5. **Static key-light angle instead of live cursor-reactive specular lighting:**
   - On macOS Tahoe, the specular highlight smoothly slides along the rounded bevel as the pointer moves across or near a glass control, plus adds a subtle hover bloom — immediately turning a static glass slab into "liquid" glass.

---

## 2. Concrete engineering steps for v2

### Step 1 — True Snell Convex Squircle Physics in `liquid_glass.hlsl`
- Upgrade `sd_rounded_box` / bevel normal calculation to approximate continuous squircle curvature (eliminating `G1` corner seam kinks in the specular highlight).
- Replace the ad-hoc displacement curve with a convex squircle heightfield `h(t) = (1 - (1 - t)^4)^(1/4)` and true 3D surface normal `N = normalize(float3(grad * dh_dt, 1.0))` feeding `refract(float3(0, 0, -1), N, 1.0 / ior)` for three optical wavelengths:
  - `ior_r = 1.48 - disp * 0.045`, `ior_g = 1.48`, `ior_b = 1.48 + disp * 0.045` (scaled by `glassRefraction` and `glassDispersion`).
- Add subtle central lens magnification (`~1.02–1.04x` toward box center inside the plateau, tapering cleanly to zero on large text panels via `refraction_scale` so dense text never wobbles).

### Step 2 — Light & Dark Clear Glass Transmission + Luminous Lower Caustic
- **Light / Clear mode (`is_light == true`):**
  - Keep interior crystal-clear at low `glassOpacity` (high transmission + vibrancy boost, zero gray muddiness).
  - Replace bottom gray darkening with an **internal transmitted caustic glow** on the opposite inner edge + delicate top-edge highlight.
  - Ensure WCAG AA contrast (`r[theme.contrast]`) via adaptive subtle scrim only when dark ink crosses dark wallpaper regions, never fogging light regions.
- **Dark / Smoked mode (`is_light == false`):**
  - Retain Beer-Lambert multiplicative smoked absorption from v1, refined so high-contrast details shine cleanly through while keeping `>= 6.5:1` contrast for white/cyan text on bright wallpapers.
- Consider shipping an optional second built-in glass preset (`Liquid Glass Light` / `Clear`) or ensuring single-click light/dark inversion in Look yields Apple-grade clear glass automatically through tokens alone (zero theme-ID checks).

### Step 3 — Achromatic Razor Specular Rim & Shadow Refinement
- Remove the hardcoded synthetic pink/cyan `prism` additive wash from `glass_ps` (or gate any subtle pearlescence strictly to `0` by default / real luminance gradient `length(bg_r - bg_b)` so flat white areas stay 100% pure crystal white).
- Sharpen the Fresnel lip to a crisp `1.0–1.5 px` dual-diagonal specular reflection (`key_catch` + opposite `exit_caustic`) with higher-order Schlick falloff.
- In `core/ui/surface_chrome.rs`: remove or reduce the redundant flat Rune `.border(...)` over shader surfaces (letting the shader's own sub-pixel SDF rim define the edge cleanly, keeping an explicit border only in `editing` / Arrange mode), and tune the floating shadow to airy bottom-biased elevation.

### Step 4 — Cursor-Reactive Specular Lighting (Zero Idle Cost)
- Pass optional cursor position in device pixels `[cursor_x, cursor_y, active, 0]` into `GlassUniforms` (reusing unused lanes in `blur_params` during the glass draw pass — keeping the exact 144-byte UBO ABI unchanged!).
- Update light direction `light_dir` per surface smoothly toward the cursor when moving over/near widgets; return cleanly to idle resting angle when the pointer leaves or stops so **resting CPU/GPU usage remains strictly `0%`** (`r[shell.wake-schedule]`, `r[shell.redraw-on-change]`).
- On Android, optionally feed a gentle scroll/touch-position light shift on active gestures only.

### Step 5 — Secondary Glass Control Parity
- Audit remaining secondary pills visible on light/clear glass:
  - Telegram dock search circle (`Q`) in `modules/telegram/ui/view.rs`: use theme-aware translucent inset fill instead of opaque mid-gray.
  - MP3 disc title pill (`card:mp3-title`) in `modules/mp3-player/ui/card.rs`: unify light & dark shader branches onto `v.surface_tile(...)` so light clear glass also refracts the wallpaper instead of drawing an opaque white gradient capsule.
  - Clock & MP3 progress arcs: ensure crisp contrast and soft luminous tinting on both light and dark clear glass.

---

## 3. Verification plan when implementing v2

1. Recompile `core/ui/shaders/liquid_glass.{dxbc,spv}` via `toolchain/compile-shaders.ps1` (zero `fxc` / `glslc` warnings).
2. Run `udtk doctor -test -forge -j 2` (including `dx12_glass_pipelines_and_draw_produce_visible_pixels`), `udtk doc --check`, `udtk build -windows -forge -j 2`, and `udtk build -android -j 2`.
3. Visual QA via `udtk shot` on both **light** and **dark** wallpapers (fluted light, solid dark, colourful gradient) across desk tiles, circular MP3 disc, side menu, Telegram, Explorer, Clock/VPN, and floating popups, verifying `0` ERROR logs, `< 3 ms` p50 `encode_ms`, and `0` idle wakes.
