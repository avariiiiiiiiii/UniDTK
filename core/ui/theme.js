/**
 * UniDTK — Core Theme & Style Engine (theme.js)
 *
 * Single source of truth for runtime appearance tokens: the versioned theme
 * schema, the Nothing Classic + Sea Glass built-in presets, user-custom
 * presets, GPU-safe live preview throttling, and zero-FOUC persistence.
 *
 * Schema v5 — elementary orthogonal properties (replaces monolithic `material`):
 *   accent           hex    accent color of the interface
 *   bgBase           rgb    card / glass panel base color ("r, g, b")
 *   fgRgb            rgb    text / icon / stroke channel (single coloring mode)
 *   bgElevRgb        rgb    elevated tint channel (fills, hairlines on glass)
 *   scrimRgb         rgb    dark overlay channel (scrims, shadows)
 *   surfaceRgb       rgb    solid panel surface color
 *   surfaceDeepRgb   rgb    deep solid surface color (gradients, wells)
 *   statusOk/Warn/Error/Info  hex   semantic status colors
 *   cardColorMode    enum   "single" (uniform bgBase + fgRgb) | "palette" (per-widget palette + auto OKLCH ink)
 *   borderOpacity    num    card hairline border opacity (0..0.4)
 *   glassOpacity, blur, radiusCard, radiusSurface, motionScale, motionProfile
 *   fontDisplay      css    display typeface stack (clock digits, headers)
 *   fontBody         css    body typeface stack (readable text)
 *   fontMono         css    monospace stack (code, paths, debug values)
 *   sizes            map    default widget geometry {id: {w, h}};
 *                    "folder" key = default for all user folder widgets.
 *                    Sizes are DEFAULTS, not layout: a user-resized widget
 *                    always wins on preset switch (migrateSizesToPreset);
 *                    positions (x/y) are never touched by themes.
 *   palette          map    {slot: hex} pastel/color slots (PALETTE_SLOTS)
 *   tintMap          map    {target: slot} — which slot tints which surface
 *                    (targets are declared by modules, see registerThemeContracts)
 *   glassGrain, glassDepth, glassSheen, glassRim, glassShadow, shadowOffset,
 *   inkDepth, radiusStrip, surfaceTint — unified surface optics active in every theme.
 *   mgLayout         enum   "bare" | "panel" | "pills" (micrographics backdrop)
 *   avatarColor      bool   colored Telegram avatars (false = grayscale)
 *
 * Migration:
 *   - Built-ins persisted under schema v3 or earlier take the current built-in
 *     style (only `sizes` survive).
 *   - Schema v4 records (built-in or custom) keep ALL user tweaks and translate
 *     legacy `material` ("flat" | "jelly") into `cardColorMode`, `borderOpacity`,
 *     `surfaceTint`, and `mgLayout`.
 *
 * Invariants:
 *   - Every persisted theme (localStorage, redb, legacy Shell) is normalized
 *     onto the full schema with the built-in defaults as base — partial or
 *     legacy records can never inherit fields of a previously active theme.
 *   - theme.js writes ONLY primitive custom properties to :root. All derived
 *     values (glow, glass panels, borders) are computed aliases in styles.css.
 *   - The static :root fallbacks in styles.css MUST equal the Nothing Classic
 *     preset (FOUC invariant for the first paint before JS runs).
 *   - --dur-* / --ease-* ownership stays with motion.js; theme.js only calls
 *     setMotionScale / setMotionProfile.
 */

import { saveWidgetConfig } from "./widgets-api.js";
import { setMotionScale, setMotionProfile } from "./motion.js";
import { copyWidgetVariantBindings, takeWidgetVariantBindings } from "./widget-variants.js";

export const SCHEMA_VERSION = 5;

// Validated geometry defaults shared by the built-in presets (live-verified
// against the 2026-10-20 reference desktop). Sizes only — positions (x/y)
// are user data and never live in presets.
const PRESET_GEOMETRY = {
  clock: { w: 207, h: 187 },
  "mp3-player": { w: 250, h: 250 },
  telegram: { w: 55, h: 593 },
  "glyph-bar": { w: 14, h: 167 },
  folder: { w: 67, h: 67 },
};

const FONT_DISPLAY_OPTIONS = new Set([
  "'Ndot', monospace",
  "'Geist', sans-serif",
  "'Segoe UI', 'Geist', sans-serif",
  "system-ui, sans-serif",
]);

const FONT_BODY_OPTIONS = new Set([
  "'Geist', sans-serif",
  "'Segoe UI', 'Geist', sans-serif",
  "system-ui, sans-serif",
  "'Ndot', monospace",
]);

const FONT_MONO_OPTIONS = new Set([
  "'Consolas', 'Courier New', monospace",
  "'Cascadia Code', 'Consolas', monospace",
  "ui-monospace, monospace",
]);

export const PALETTE_SLOTS = ["neutral", "blue", "aqua", "mint", "lilac", "peach", "magenta", "coral"];

// What can be tinted. The core owns its own surfaces; each module declares the
// rest in metadata.json (`tints`), so this file never names a module. `role`
// groups targets that share one color when colors are shuffled.
const tintRegistry = new Map([
  ["panel", { label: "Панели", default: "lilac", role: "calm" }],
  ["folder", { label: "Папки", default: "mint", role: "folder" }],
]);
// Settings that belong to a module but live in the theme (`lookOptions`).
let lookOptions = [];

const TINT_KEY_RE = /^[\w.:-]{1,64}$/;

// Equal lightness/chroma pastels (sea glass pebbles); ink is derived in CSS.
const SEA_PALETTE = {
  neutral: "#f2f4f7",
  blue: "#a9c2f5",
  aqua: "#9ee3e0",
  mint: "#b5e8b0",
  lilac: "#c9b8f2",
  peach: "#ffd49a",
  magenta: "#f2a6d8",
  coral: "#f7a38c",
};

const SEA_TINTS = { panel: "lilac", folder: "mint" };

function freezePreset(p) {
  for (const key of ["sizes", "palette", "tintMap"]) Object.freeze(p[key]);
  return Object.freeze(p);
}

export const BUILTIN_PRESETS = Object.freeze([
  freezePreset({
    id: "nothing-dark",
    name: "Nothing Classic",
    isBuiltin: true,
    schemaVersion: SCHEMA_VERSION,
    cardColorMode: "single",
    borderOpacity: 0.12,
    accent: "#d71921",
    bgBase: "15, 18, 30",
    fgRgb: "255, 255, 255",
    onAccentRgb: "255, 255, 255",
    bgElevRgb: "255, 255, 255",
    scrimRgb: "0, 0, 0",
    surfaceRgb: "18, 18, 24",
    surfaceDeepRgb: "12, 12, 16",
    statusOk: "#34c759",
    statusWarn: "#ffd60a",
    statusError: "#ff3b30",
    statusInfo: "#0a84ff",
    glassOpacity: 0.78,
    glassRim: 0,
    glassSheen: 0,
    glassShadow: 0,
    blur: 16,
    radiusCard: 16,
    radiusSurface: 24,
    motionScale: 1.0,
    motionProfile: "balanced",
    fontDisplay: "'Ndot', monospace",
    fontBody: "'Geist', sans-serif",
    fontMono: "'Consolas', 'Courier New', monospace",
    sizes: { ...PRESET_GEOMETRY },
    palette: { ...SEA_PALETTE },
    tintMap: { ...SEA_TINTS },
    glassGrain: 0,
    glassDepth: 0,
    inkDepth: 0.3,
    shadowOffset: 0,
    radiusStrip: 24,
    surfaceTint: 0,
    mgLayout: "bare",
    avatarColor: false,
  }),
  freezePreset({
    id: "sea-glass",
    name: "Sea Glass",
    isBuiltin: true,
    schemaVersion: SCHEMA_VERSION,
    cardColorMode: "palette",
    borderOpacity: 0,
    accent: "#4a5fc1",
    bgBase: "242, 244, 247",
    fgRgb: "30, 34, 48",
    onAccentRgb: "255, 255, 255",
    bgElevRgb: "255, 255, 255",
    scrimRgb: "40, 48, 70",
    surfaceRgb: "242, 244, 247",
    surfaceDeepRgb: "226, 230, 238",
    statusOk: "#1a7f37",
    statusWarn: "#9a6700",
    statusError: "#c4402a",
    statusInfo: "#0969da",
    glassOpacity: 0.9,
    glassRim: 0.85,
    glassSheen: 0.6,
    glassShadow: 0.6,
    blur: 0,
    radiusCard: 20,
    radiusSurface: 30,
    motionScale: 1.0,
    motionProfile: "balanced",
    fontDisplay: "'Ndot', monospace",
    fontBody: "'Segoe UI', 'Geist', sans-serif",
    fontMono: "'Consolas', 'Courier New', monospace",
    sizes: { ...PRESET_GEOMETRY },
    palette: { ...SEA_PALETTE },
    tintMap: { ...SEA_TINTS },
    glassGrain: 0.22,
    glassDepth: 0.6,
    inkDepth: 0.3,
    shadowOffset: 10,
    radiusStrip: 999,
    surfaceTint: 0.35,
    mgLayout: "pills",
    avatarColor: true,
  }),
]);

/** Clean neutral base for a newly created custom theme ("+" card), independent of the active theme. */
export function blankTheme(id, name) {
  return normalizeTheme({
    id,
    name,
    schemaVersion: SCHEMA_VERSION,
    cardColorMode: "single",
    borderOpacity: 0.12,
    accent: "#4a8cff",
    bgBase: "20, 22, 30",
    fgRgb: "245, 246, 250",
    onAccentRgb: "255, 255, 255",
    bgElevRgb: "255, 255, 255",
    scrimRgb: "0, 0, 0",
    surfaceRgb: "22, 24, 32",
    surfaceDeepRgb: "14, 16, 22",
    statusOk: "#34c759",
    statusWarn: "#ffd60a",
    statusError: "#ff3b30",
    statusInfo: "#0a84ff",
    glassOpacity: 0.82,
    glassRim: 0,
    glassSheen: 0,
    glassShadow: 0,
    blur: 16,
    radiusCard: 16,
    radiusSurface: 24,
    radiusStrip: 24,
    motionScale: 1.0,
    motionProfile: "balanced",
    fontDisplay: "'Geist', sans-serif",
    fontBody: "'Geist', sans-serif",
    fontMono: "'Consolas', 'Courier New', monospace",
    glassGrain: 0,
    glassDepth: 0,
    inkDepth: 0.3,
    shadowOffset: 0,
    surfaceTint: 0,
    mgLayout: "bare",
    avatarColor: true,
  });
}

/** Next unused "Тема N" label among `existing` presets. */
export function nextCustomThemeName(existing = customPresets) {
  const taken = new Set((existing || []).map((p) => String(p?.name || "").trim()));
  for (let n = 1; ; n++) {
    const candidate = `Тема ${n}`;
    if (!taken.has(candidate)) return candidate;
  }
}

const BUILTIN_BY_ID = new Map(BUILTIN_PRESETS.map((p) => [p.id, p]));

// Presets retired in favor of the single Nothing Classic baseline.
// Persisted themes referencing them silently fall back to the default preset.
const RETIRED_PRESET_IDS = new Set([
  "pure-oled",
  "cyber-amber",
  "frost-glass",
  "monochrome-slate",
]);

function isRetiredTheme(theme) {
  return Boolean(theme && RETIRED_PRESET_IDS.has(theme.id));
}

const STORAGE_KEY = "unidtk_theme_state";

// ── Schema validation ───────────────────────────────────────────────────────

const HEX_RE = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/;
const MOTION_PROFILE_IDS = new Set(["responsive", "balanced", "fluid"]);
const ID_RE = /^[\w.-]{1,64}$/;

const HEX_FIELDS = ["accent", "statusOk", "statusWarn", "statusError", "statusInfo"];
const RGB_FIELDS = ["bgBase", "fgRgb", "onAccentRgb", "bgElevRgb", "scrimRgb", "surfaceRgb", "surfaceDeepRgb"];
// Every color a user can edit, besides the palette and tint maps.
const COLOR_FIELDS = [...HEX_FIELDS, ...RGB_FIELDS, "inkDepth"];
const NUM_FIELDS = {
  glassOpacity: [0, 1, false],
  glassRim: [0, 1, false],
  glassSheen: [0, 1, false],
  glassShadow: [0, 1, false],
  blur: [0, 48, true],
  radiusCard: [0, 32, true],
  radiusSurface: [0, 48, true],
  motionScale: [0, 3, false],
  glassGrain: [0, 1, false],
  glassDepth: [0, 1, false],
  // Ceiling keeps ink >= 7:1 on every pastel (0.45 would drop to ~4.8:1).
  inkDepth: [0.15, 0.38, false],
  surfaceTint: [0, 1, false],
  shadowOffset: [0, 24, true],
  radiusStrip: [0, 999, true],
  borderOpacity: [0, 0.4, false],
};

const ENUM_FIELDS = {
  cardColorMode: new Set(["single", "palette"]),
  mgLayout: new Set(["bare", "panel", "pills"]),
};

const OVERRIDE_SCALAR_FIELDS = [
  ...HEX_FIELDS,
  ...RGB_FIELDS,
  ...Object.keys(NUM_FIELDS),
  "motionProfile",
  "fontDisplay",
  "fontBody",
  "fontMono",
  "cardColorMode",
  "mgLayout",
  "avatarColor",
];

const FONT_OPTIONS = {
  fontDisplay: FONT_DISPLAY_OPTIONS,
  fontBody: FONT_BODY_OPTIONS,
  fontMono: FONT_MONO_OPTIONS,
};

/**
 * Validate a sizes map ({id: {w, h}}) — clamps to sane card bounds.
 * Returns a fresh object; unknown/malformed entries are dropped.
 */
function normalizeSizes(rawSizes, fallback) {
  const out = {};
  if (rawSizes && typeof rawSizes === "object") {
    for (const [id, s] of Object.entries(rawSizes)) {
      if (typeof id !== "string" || id.length === 0 || id.length > 64) continue;
      if (!s || typeof s !== "object") continue;
      const w = clampNumber(s.w, 8, 2000);
      const h = clampNumber(s.h, 8, 2000);
      if (w === null || h === null) continue;
      out[id] = { w: Math.round(w), h: Math.round(h) };
    }
  }
  return { ...fallback, ...out };
}

/**
 * Validate a {key: value} map against allowed keys; invalid entries keep
 * the fallback's value. Returns a fresh object (never the fallback itself).
 */
// Targets are registered after boot, so a stored key cannot be checked against
// them here: anything well-formed is kept.
function normalizeTintMap(raw, fallback) {
  const out = { ...fallback };
  if (raw && typeof raw === "object") {
    for (const [key, slot] of Object.entries(raw)) {
      if (TINT_KEY_RE.test(key) && PALETTE_SLOTS.includes(slot)) out[key] = slot;
    }
  }
  return out;
}

function normalizeMap(raw, fallback, keys, valueOk) {
  const out = { ...fallback };
  if (raw && typeof raw === "object") {
    for (const key of keys) {
      if (valueOk(raw[key])) out[key] = raw[key];
    }
  }
  return out;
}

/** Deep copy of a theme record (nested maps included). */
function cloneTheme(t) {
  return { ...t, sizes: { ...(t.sizes || {}) }, palette: { ...(t.palette || {}) }, tintMap: { ...(t.tintMap || {}) } };
}

/**
 * Convert hex color (#rgb or #rrggbb) to "r, g, b" string.
 */
export function hexToRgb(hex) {
  if (!hex || typeof hex !== "string") return "255, 255, 255";
  let clean = hex.replace("#", "").trim();
  if (clean.length === 3) clean = clean.split("").map((c) => c + c).join("");
  if (clean.length >= 6) {
    const r = parseInt(clean.substring(0, 2), 16) || 0;
    const g = parseInt(clean.substring(2, 4), 16) || 0;
    const b = parseInt(clean.substring(4, 6), 16) || 0;
    return `${r}, ${g}, ${b}`;
  }
  return "255, 255, 255";
}

// ── Ink derivation (OKLCH) ──────────────────────────────────────────────────
// Ink = the tint's own hue at lightness `inkDepth`, chroma boosted so text
// reads as deep indigo on blue / plum on magenta rather than grey. Computed
// here (not via CSS relative color) so it can feed the "r, g, b" --fg-rgb
// channel every widget already paints with.

function srgbToLinear(v) {
  v /= 255;
  return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
}

function linearToSrgb(v) {
  const s = v <= 0.0031308 ? v * 12.92 : 1.055 * v ** (1 / 2.4) - 0.055;
  return Math.round(Math.max(0, Math.min(1, s)) * 255);
}

function rgbToOklch(rgb) {
  const [r, g, b] = String(rgb || "255, 255, 255").split(",").map((x) => srgbToLinear(Number(x)));
  const l = Math.cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b);
  const m = Math.cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b);
  const s = Math.cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b);
  const L = 0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s;
  const A = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
  const B = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;
  return [L, Math.hypot(A, B), Math.atan2(B, A)];
}

function hexToOklch(hex) {
  return rgbToOklch(hexToRgb(hex));
}

function oklchToLinear(L, C, H) {
  const A = C * Math.cos(H), B = C * Math.sin(H);
  const l = (L + 0.3963377774 * A + 0.2158037573 * B) ** 3;
  const m = (L - 0.1055613458 * A - 0.0638541728 * B) ** 3;
  const s = (L - 0.0894841775 * A - 1.291485548 * B) ** 3;
  return [
    4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
    -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
    -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
  ];
}

function mixOklchRgb(aRgb, ratio, bRgb) {
  const [la, ca, ha] = rgbToOklch(aRgb);
  const [lb, cb, hb] = rgbToOklch(bRgb);
  const t = Math.max(0, Math.min(1, Number(ratio) || 0));
  const aa = ca * Math.cos(ha), ba = ca * Math.sin(ha);
  const ab = cb * Math.cos(hb), bb = cb * Math.sin(hb);
  const L = la * t + lb * (1 - t);
  const A = aa * t + ab * (1 - t);
  const B = ba * t + bb * (1 - t);
  let C = Math.hypot(A, B);
  const H = Math.atan2(B, A);
  let rgb = oklchToLinear(L, C, H);
  while (rgb.some((v) => v < 0 || v > 1) && C > 0.005) {
    C *= 0.92;
    rgb = oklchToLinear(L, C, H);
  }
  return rgb.map(linearToSrgb).join(", ");
}

/**
 * Automatic light/dark polarity of the theme's panel surface (OKLCH L >= 0.58),
 * matching `Theme::is_light_surface()` in the native Rune host.
 */
export function isLightSurface(theme) {
  const baseRgb = theme.cardColorMode === "palette"
    ? hexToRgb(theme.palette?.[tintSlot(theme, "panel")] || theme.palette?.lilac || "#c9b8f2")
    : theme.bgBase;
  const surface = Number(theme.surfaceTint) > 0
    ? mixOklchRgb(baseRgb, theme.surfaceTint, theme.surfaceRgb)
    : theme.surfaceRgb;
  return rgbToOklch(surface)[0] >= 0.58;
}

/**
 * Same-hue readable ink for a card fill, as "r, g, b":
 * - light cards (OKLCH L >= 0.55) get deep ink at `depth`
 * - dark cards (OKLCH L < 0.55) get luminous light ink tinted with the same hue
 */
export function inkFor(hex, depth) {
  const [L, c, h] = hexToOklch(hex);
  const lightSurface = L >= 0.55;
  const targetL = lightSurface
    ? depth
    : Math.max(0.88, Math.min(0.96, 1.0 - (depth - 0.15) * 0.35));
  let chroma = lightSurface
    ? Math.min(0.16, c * 2 + 0.05)
    : Math.min(0.06, c * 0.4 + 0.01);
  let rgb = oklchToLinear(targetL, chroma, h);
  while (rgb.some((v) => v < 0 || v > 1) && chroma > 0.005) {
    chroma *= 0.92;
    rgb = oklchToLinear(targetL, chroma, h);
  }
  return rgb.map(linearToSrgb).join(", ");
}

function linearToHex(rgb) {
  return `#${rgb.map((v) => linearToSrgb(v).toString(16).padStart(2, "0")).join("")}`;
}

const inGamut = (rgb) => rgb.every((v) => v >= -1e-4 && v <= 1 + 1e-4);

// ── Per-user colors ─────────────────────────────────────────────────────────
// Every user gets their own Sea Glass coloring: seven pastels of equal OKLCH
// lightness at random, well separated hues (olive band excluded — it reads as
// dirty at pastel lightness), dealt as a permutation over the seven colored
// roles. Coral keeps its hue: it doubles as the warm accent (mute, pins). Chroma is capped to the sRGB gamut per hue so no hue shifts on
// clipping. rollColors is pure; the random seed comes from newColorSeed().

const ROLL_L = 0.86;
const ROLL_C = 0.08;
const ROLL_MIN_GAP = 35;
const OLIVE_BAND = [90, 125];
const CHROMA_SLOTS = PALETTE_SLOTS.filter((s) => s !== "neutral");

// Seven colored roles; targets name theirs in `tintRegistry`.
const ROLL_ROLES = ["folder", "calm", "social", "player", "calendar", "weather", "sky"];

function mulberry32(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function pastelHex(hueDeg) {
  const h = (hueDeg * Math.PI) / 180;
  let lo = 0, hi = ROLL_C;
  if (!inGamut(oklchToLinear(ROLL_L, hi, h))) {
    for (let i = 0; i < 20; i++) {
      const mid = (lo + hi) / 2;
      if (inGamut(oklchToLinear(ROLL_L, mid, h))) lo = mid; else hi = mid;
    }
    hi = lo;
  }
  return linearToHex(oklchToLinear(ROLL_L, hi, h));
}

function circularGap(a, b) {
  const d = Math.abs(a - b) % 360;
  return Math.min(d, 360 - d);
}

/** Pure: seed -> {palette, tintMap} (fresh objects). */
export function rollColors(seed) {
  const rand = mulberry32(seed);
  const span = 360 - (OLIVE_BAND[1] - OLIVE_BAND[0]);
  const coralHue = (hexToOklch(SEA_PALETTE.coral)[2] * 180) / Math.PI;
  const hues = [];
  while (hues.length < CHROMA_SLOTS.length - 1) {
    let h = rand() * span;
    if (h >= OLIVE_BAND[0]) h += OLIVE_BAND[1] - OLIVE_BAND[0];
    if ([coralHue, ...hues].every((x) => circularGap(x, h) >= ROLL_MIN_GAP)) hues.push(h);
    else if (hues.length && rand() < 0.02) hues.length = 0; // dead end: restart
  }
  const palette = { neutral: SEA_PALETTE.neutral, coral: pastelHex(coralHue) };
  CHROMA_SLOTS.filter((s) => s !== "coral").forEach((slot, i) => { palette[slot] = pastelHex(hues[i]); });
  // Fisher-Yates deal of the colored slots over the roles.
  const deck = [...CHROMA_SLOTS];
  for (let i = deck.length - 1; i > 0; i--) {
    const j = Math.floor(rand() * (i + 1));
    [deck[i], deck[j]] = [deck[j], deck[i]];
  }
  // Roles are stored too: a target registered later still finds its color.
  const tintMap = {};
  ROLL_ROLES.forEach((role, i) => { tintMap[`role:${role}`] = deck[i]; });
  for (const [target, spec] of tintRegistry) {
    if (tintMap[`role:${spec.role}`]) tintMap[target] = tintMap[`role:${spec.role}`];
  }
  return { palette, tintMap };
}

/** The palette slot a target wears in this theme. */
export function tintSlot(theme, target) {
  const spec = tintRegistry.get(target);
  return theme.tintMap[target] || (spec && theme.tintMap[`role:${spec.role}`]) || spec?.default || "neutral";
}

/** CSS variable suffix of a tint target (`--tint-<key>`, `--ink-tint-<key>`). */
export function tintVarKey(target) {
  return target.replace(".", "-");
}

export function getTintTargets() {
  return [...tintRegistry].map(([id, spec]) => ({ id, label: spec.label }));
}

export function getLookOptions() {
  return lookOptions.map((option) => ({ ...option }));
}

/**
 * Take the module side of the theme contract from `metadata.json`. Metadata
 * arrives after the theme is live, so new targets are painted here.
 */
export function registerThemeContracts(modules) {
  let added = false;
  const options = [];
  for (const module of modules) {
    for (const tint of module.tints || []) {
      if (!TINT_KEY_RE.test(tint.id || "") || !PALETTE_SLOTS.includes(tint.default)) continue;
      if (!tintRegistry.has(tint.id)) added = true;
      tintRegistry.set(tint.id, { label: tint.label || tint.id, default: tint.default, role: tint.role });
    }
    options.push(...(module.lookOptions || []));
  }
  lookOptions = options;
  if (!added) return;
  writeVars(computeThemeVars(committedTheme));
  writeStorage();
}

const relativeLuminance = (rgb) => {
  const [r, g, b] = rgb.split(",").map((part) => {
    const v = Number(part) / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};

/** WCAG contrast ratio of two "r, g, b" colors. */
export function contrastRatio(a, b) {
  const [hi, lo] = [relativeLuminance(a), relativeLuminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

const MIN_TEXT_CONTRAST = 4.5;

/**
 * The contrast contract: a theme declares the text color it wants on a colored
 * surface, and gets it while it stays readable (WCAG AA). When the surface
 * makes it unreadable, as a user-picked accent can, the better of white and
 * near-black wins.
 */
export function readableOn(surfaceHex, preferredRgb) {
  const surface = hexToRgb(surfaceHex);
  if (contrastRatio(surface, preferredRgb) >= MIN_TEXT_CONTRAST) return preferredRgb;
  return ["255, 255, 255", "16, 16, 20"].sort((a, b) => contrastRatio(surface, b) - contrastRatio(surface, a))[0];
}

export function newColorSeed() {
  return crypto.getRandomValues(new Uint32Array(1))[0];
}

// Sea Glass is the preset that wears the user's personal colors.
const USER_COLOR_PRESET = "sea-glass";

/** The editable style part of a built-in theme: remembered in `themeOverrides[id]`. */
export function overridesOf(theme) {
  const out = { palette: { ...theme.palette }, tintMap: { ...theme.tintMap } };
  for (const field of OVERRIDE_SCALAR_FIELDS) {
    if (theme[field] !== undefined) out[field] = theme[field];
  }
  return out;
}

/** The preset record with full `themeOverrides` (falling back to legacy `colorOverrides`). */
export function withThemeOverrides(preset, overrides, legacyColorOverrides = null) {
  const own = overrides && overrides[preset.id];
  if (own && typeof own === "object") {
    const merged = cloneTheme(preset);
    for (const field of OVERRIDE_SCALAR_FIELDS) {
      if (own[field] !== undefined) merged[field] = own[field];
    }
    if (own.palette && typeof own.palette === "object") merged.palette = { ...merged.palette, ...own.palette };
    if (own.tintMap && typeof own.tintMap === "object") merged.tintMap = { ...merged.tintMap, ...own.tintMap };
    return normalizeTheme(merged);
  }
  return withColorOverrides(preset, legacyColorOverrides);
}

/** Validate stored `themeOverrides` map. */
export function loadThemeOverrides(source) {
  const raw = source && typeof source === "object" ? source.themeOverrides : null;
  const out = {};
  if (!raw || typeof raw !== "object") return out;
  for (const [id, own] of Object.entries(raw)) {
    if (!ID_RE.test(id) || !own || typeof own !== "object") continue;
    const base = BUILTIN_BY_ID.get(id) || BUILTIN_PRESETS[0];
    out[id] = overridesOf(normalizeTheme({ ...base, ...own, id, schemaVersion: own.schemaVersion || SCHEMA_VERSION }));
  }
  return out;
}

/** The preset record with the user's colors applied (pure, never mutates). */
export function withColorOverrides(preset, overrides) {
  const theme = cloneTheme(preset);
  const own = overrides && overrides[preset.id];
  if (!own) return theme;
  for (const field of COLOR_FIELDS) {
    if (own[field] !== undefined) theme[field] = own[field];
  }
  theme.palette = { ...theme.palette, ...own.palette };
  theme.tintMap = { ...theme.tintMap, ...own.tintMap };
  return theme;
}

/** The color part of a theme: what is remembered per theme id. */
function colorsOf(theme) {
  const colors = { palette: { ...theme.palette }, tintMap: { ...theme.tintMap } };
  for (const field of COLOR_FIELDS) colors[field] = theme[field];
  return colors;
}

/**
 * Validate stored overrides. A record written before per-theme overrides holds
 * `userColors` (Sea Glass palette and tints) instead: it becomes that theme's entry.
 */
export function loadColorOverrides(source) {
  const raw = source && typeof source === "object"
    ? source.colorOverrides || (source.userColors ? { [USER_COLOR_PRESET]: source.userColors } : null)
    : null;
  const overrides = {};
  if (!raw || typeof raw !== "object") return overrides;
  for (const [id, own] of Object.entries(raw)) {
    if (!ID_RE.test(id) || !own || typeof own !== "object") continue;
    overrides[id] = colorsOf(normalizeTheme({ ...(BUILTIN_BY_ID.get(id) || BUILTIN_PRESETS[0]), ...own, id, schemaVersion: SCHEMA_VERSION }));
  }
  return overrides;
}

function normalizeHex(value) {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  if (!HEX_RE.test(trimmed)) return null;
  let h = trimmed.slice(1);
  if (h.length === 3) h = h.split("").map((c) => c + c).join("");
  return `#${h.toLowerCase()}`;
}

function isRgbString(value) {
  if (typeof value !== "string") return false;
  const m = value.match(/^(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*(\d{1,3})$/);
  return Boolean(m) && Number(m[1]) <= 255 && Number(m[2]) <= 255 && Number(m[3]) <= 255;
}

function clampNumber(value, min, max) {
  const n = Number(value);
  if (!Number.isFinite(n)) return null;
  return Math.max(min, Math.min(max, n));
}

/**
 * Normalize any theme record onto the full schema v5. The base is the
 * built-in preset with the same id (else Nothing Classic).
 * - Built-ins persisted under schema v3 or earlier take the current built-in
 *   style and keep only their sizes (`migrated: true`).
 * - Schema v4 records keep ALL user tweaks and translate legacy `material`
 *   ("flat" | "jelly") into elementary properties (`cardColorMode`,
 *   `borderOpacity`, `surfaceTint`, `mgLayout`).
 * Unknown / malformed fields are dropped — the result is always complete and valid.
 */
export function normalizeTheme(raw) {
  const isObject = Boolean(raw) && typeof raw === "object";
  const builtin = isObject ? BUILTIN_BY_ID.get(raw.id) : null;
  const base = builtin || BUILTIN_PRESETS[0];
  const theme = cloneTheme(base);
  const ver = isObject ? (Number(raw.schemaVersion) || 0) : 0;
  const legacyV3Builtin = Boolean(builtin) && raw !== builtin && ver < 4;
  const isV4OrOlder = isObject && raw !== builtin && ver < SCHEMA_VERSION;
  if (isObject && !legacyV3Builtin) {
    for (const field of HEX_FIELDS) {
      const hex = normalizeHex(raw[field]);
      if (hex) theme[field] = hex;
    }
    for (const field of RGB_FIELDS) {
      if (isRgbString(raw[field])) {
        theme[field] = raw[field].split(",").map((part) => part.trim()).join(", ");
      }
    }
    for (const [field, [min, max, asInt]] of Object.entries(NUM_FIELDS)) {
      const n = clampNumber(raw[field], min, max);
      if (n !== null) theme[field] = asInt ? Math.round(n) : n;
    }
    for (const [field, allow] of Object.entries(FONT_OPTIONS)) {
      if (typeof raw[field] === "string" && allow.has(raw[field])) {
        theme[field] = raw[field];
      }
    }
    for (const [field, allow] of Object.entries(ENUM_FIELDS)) {
      if (allow.has(raw[field])) theme[field] = raw[field];
    }
    if (typeof raw.avatarColor === "boolean") theme.avatarColor = raw.avatarColor;
    if (isV4OrOlder) {
      const legacyMat = raw.material;
      if (raw.cardColorMode === undefined) {
        if (legacyMat === "jelly") theme.cardColorMode = "palette";
        else if (legacyMat === "flat") theme.cardColorMode = "single";
      }
      if (raw.borderOpacity === undefined) {
        if (legacyMat === "jelly") theme.borderOpacity = 0;
        else if (legacyMat === "flat") theme.borderOpacity = 0.12;
      }
      if (legacyMat === "flat") {
        // In v4 flat themes `surfaceTint: 0.35` and `mgLayout: "panel"` were inert Classic defaults.
        if (Math.abs(Number(raw.surfaceTint) - 0.35) < 1e-4) theme.surfaceTint = 0;
        if (raw.mgLayout === "panel") theme.mgLayout = "bare";
      }
    }
    theme.palette = normalizeMap(raw.palette, base.palette, PALETTE_SLOTS, (v) => normalizeHex(v) !== null);
    for (const slot of PALETTE_SLOTS) theme.palette[slot] = normalizeHex(theme.palette[slot]);
    theme.tintMap = normalizeTintMap(raw.tintMap, base.tintMap);
    if (MOTION_PROFILE_IDS.has(raw.motionProfile)) theme.motionProfile = raw.motionProfile;
    if (typeof raw.id === "string" && ID_RE.test(raw.id)) theme.id = raw.id;
    if (typeof raw.name === "string" && raw.name.trim()) {
      theme.name = raw.name.trim().slice(0, 32);
    }
  }
  if (isObject) theme.sizes = normalizeSizes(raw.sizes, base.sizes);
  theme.accentRgb = hexToRgb(theme.accent);
  theme.isBuiltin = BUILTIN_BY_ID.has(theme.id);
  theme.schemaVersion = SCHEMA_VERSION;
  if (legacyV3Builtin) theme.migrated = true;
  else delete theme.migrated;
  return theme;
}

// ── Declarative token map ───────────────────────────────────────────────────
/**
 * The single authority for how theme fields become CSS custom properties.
 * Used by BOTH write paths — applyTheme (commit) and the rAF live-preview
 * flush — so primitives can never drift apart. Derived values (glow, glass
 * panels, borders) are NOT written here: they are computed aliases in
 * styles.css that reference these primitives.
 */
const TOKEN_DEFS = [
  {
    fields: ["accent", "onAccentRgb"],
    vars: (t) => ({
      "--theme-accent": t.accent,
      "--theme-accent-rgb": t.accentRgb,
      "--on-accent-rgb": readableOn(t.accent, t.onAccentRgb),
    }),
  },
  {
    fields: ["bgBase"],
    vars: (t) => ({ "--theme-bg-base": t.bgBase }),
  },
  {
    fields: ["glassOpacity"],
    vars: (t) => ({ "--theme-glass-opacity": String(t.glassOpacity) }),
  },
  {
    fields: ["glassRim", "glassSheen", "glassShadow"],
    vars: (t) => ({
      "--theme-glass-rim": String(t.glassRim ?? 0),
      "--theme-glass-sheen": String(t.glassSheen ?? 0),
      "--theme-glass-shadow": String(t.glassShadow ?? 0),
      "--theme-card-shadow": (Number(t.glassShadow) > 0 || Number(t.glassRim) > 0)
        ? "var(--theme-glass-computed-shadow)"
        : "none",
      "--theme-card-sheen-image": (Number(t.glassSheen) > 0)
        ? "var(--theme-glass-computed-gradient)"
        : "none",
      "--theme-surface-shadow": (Number(t.glassShadow) > 0)
        ? "var(--theme-glass-computed-surface-shadow)"
        : "0 28px 90px rgba(0, 0, 0, 0.8), inset 0 1px 0 rgba(var(--bg-elev-rgb), 0.08)",
    }),
  },
  {
    fields: ["fgRgb"],
    vars: (t) => ({ "--fg-rgb": t.fgRgb }),
  },
  {
    fields: ["bgElevRgb"],
    vars: (t) => ({ "--bg-elev-rgb": t.bgElevRgb }),
  },
  {
    fields: ["scrimRgb"],
    vars: (t) => ({ "--scrim-rgb": t.scrimRgb }),
  },
  {
    fields: ["surfaceRgb"],
    vars: (t) => ({ "--bg-surface-rgb": t.surfaceRgb }),
  },
  {
    fields: ["surfaceDeepRgb"],
    vars: (t) => ({ "--bg-surface-deep-rgb": t.surfaceDeepRgb }),
  },
  {
    fields: ["statusOk"],
    vars: (t) => ({ "--status-ok": t.statusOk, "--status-ok-rgb": hexToRgb(t.statusOk) }),
  },
  {
    fields: ["statusWarn"],
    vars: (t) => ({ "--status-warn": t.statusWarn, "--status-warn-rgb": hexToRgb(t.statusWarn) }),
  },
  {
    fields: ["statusError"],
    vars: (t) => ({ "--status-error": t.statusError, "--status-error-rgb": hexToRgb(t.statusError) }),
  },
  {
    fields: ["statusInfo"],
    vars: (t) => ({ "--status-info": t.statusInfo, "--status-info-rgb": hexToRgb(t.statusInfo) }),
  },
  {
    fields: ["blur"],
    vars: (t) => ({
      "--theme-blur-strength": `${t.blur}px`,
      // No blur = no backdrop pass at all (a 0px filter still costs a surface).
      "--theme-backdrop": t.blur > 0 ? `blur(${t.blur}px)` : "none",
    }),
  },
  {
    fields: ["palette", "tintMap", "inkDepth"],
    vars: (t) => {
      const out = {};
      const ink = {};
      for (const slot of PALETTE_SLOTS) {
        ink[slot] = inkFor(t.palette[slot], t.inkDepth);
        out[`--palette-${slot}`] = t.palette[slot];
        out[`--ink-${slot}`] = ink[slot];
      }
      const stored = Object.keys(t.tintMap).filter((key) => !key.startsWith("role:"));
      for (const target of new Set([...tintRegistry.keys(), ...stored])) {
        const key = tintVarKey(target);
        const slot = tintSlot(t, target);
        out[`--tint-${key}`] = t.palette[slot];
        out[`--ink-tint-${key}`] = ink[slot];
      }
      return out;
    },
  },
  {
    fields: ["glassGrain", "glassDepth", "shadowOffset", "radiusStrip", "surfaceTint", "borderOpacity"],
    vars: (t) => ({
      "--theme-surface-tint": String(t.surfaceTint),
      "--theme-glass-grain": String(t.glassGrain),
      "--theme-glass-depth": String(t.glassDepth),
      "--theme-shadow-offset": `${t.shadowOffset}px`,
      "--theme-radius-strip": `${t.radiusStrip}px`,
      "--theme-border-opacity": String(t.borderOpacity),
    }),
  },
  {
    fields: ["radiusCard"],
    vars: (t) => ({ "--theme-radius-card": `${t.radiusCard}px` }),
  },
  {
    fields: ["radiusSurface"],
    vars: (t) => ({ "--theme-radius-surface": `${t.radiusSurface}px` }),
  },
  // Motion tokens are owned by motion.js — theme fields only drive it.
  { fields: ["motionScale"], motion: (t) => setMotionScale(t.motionScale) },
  { fields: ["motionProfile"], motion: (t) => setMotionProfile(t.motionProfile) },
  {
    fields: ["fontDisplay"],
    vars: (t) => ({ "--font-accent": t.fontDisplay }),
  },
  {
    fields: ["fontBody"],
    vars: (t) => ({ "--font-base": t.fontBody }),
  },
  {
    fields: ["fontMono"],
    vars: (t) => ({ "--font-mono": t.fontMono }),
  },
];

export function computeThemeVars(theme) {
  const vars = {};
  for (const def of TOKEN_DEFS) {
    if (def.vars) Object.assign(vars, def.vars(theme));
  }
  return vars;
}

// Fields CSS branches on as <html data-*> attributes (structure, not values).
const ATTR_FIELDS = ["cardColorMode", "bgBase", "surfaceRgb", "palette", "tintMap", "surfaceTint", "glassGrain", "mgLayout", "avatarColor"];

export function computeThemeAttrs(theme) {
  return {
    theme: theme.id,
    cardColoring: theme.cardColorMode,
    surfaceTone: isLightSurface(theme) ? "light" : "dark",
    grain: String(Number(theme.glassGrain) > 0),
    mgLayout: theme.mgLayout,
    avatarColor: String(Boolean(theme.avatarColor)),
  };
}

// ── State ───────────────────────────────────────────────────────────────────

let currentTheme = normalizeTheme(BUILTIN_PRESETS[0]);
// The last applied theme: `currentTheme` also carries uncommitted drag values,
// and those must never reach storage through an unrelated config save.
let committedTheme = cloneTheme(currentTheme);
let customPresets = [];
let rafId = null;
let pendingFields = new Set();
let configRef = null;
let lastApplied = {};
let lastAttrs = {};
let lastStorageJson = "";
// Full style overrides per built-in theme id (`themeOverrides`) and legacy
// `colorOverrides` kept in sync for older readers, plus one-step shuffle undo.
let themeOverrides = {};
let colorOverrides = {};
let previousColors = null;

/**
 * Get the currently active theme configuration object (normalized, full schema).
 */
export function getActiveTheme() {
  return cloneTheme(currentTheme);
}

/**
 * Get all available presets (the built-ins + user created), all normalized.
 */
export function getAllPresets() {
  return [...BUILTIN_PRESETS, ...customPresets].map(cloneTheme);
}

/**
 * Resolve a preset with its saved overrides (or active state if currently selected),
 * for previewing cards in the theme strip.
 */
export function getEffectivePreset(presetId) {
  if (presetId === currentTheme.id) return cloneTheme(currentTheme);
  const builtin = BUILTIN_BY_ID.get(presetId);
  if (builtin) return withThemeOverrides(builtin, themeOverrides, colorOverrides);
  const custom = customPresets.find((p) => p.id === presetId);
  return custom ? cloneTheme(custom) : cloneTheme(BUILTIN_PRESETS[0]);
}

/** True when a built-in theme has saved edits that differ from its stock values. */
export function isBuiltinModified(presetId) {
  const builtin = BUILTIN_BY_ID.get(presetId);
  if (!builtin) return false;
  const effective = getEffectivePreset(presetId);
  return JSON.stringify(overridesOf(effective)) !== JSON.stringify(overridesOf(builtin));
}

/**
 * Computed theme tokens (CSS custom property map) for canvas-drawing widgets.
 * Read once at mount / on the `unidtk-theme-changed` event — never per frame.
 */
export function getThemeTokens() {
  return { ...computeThemeVars(currentTheme) };
}

function writeVars(vars) {
  const style = document.documentElement.style;
  let changed = false;
  for (const [name, value] of Object.entries(vars)) {
    if (lastApplied[name] !== value) {
      style.setProperty(name, value);
      lastApplied[name] = value;
      changed = true;
    }
  }
  return changed;
}

function writeAttrs(attrs) {
  const ds = document.documentElement.dataset;
  let changed = false;
  for (const [name, value] of Object.entries(attrs)) {
    if (lastAttrs[name] !== value) {
      ds[name] = value;
      lastAttrs[name] = value;
      changed = true;
    }
  }
  return changed;
}

function writeStorage() {
  try {
    // `paint` is applied verbatim by the pre-paint script in index.html
    // before first paint — the token map itself, never a hand mirror of it.
    const json = JSON.stringify({
      schemaVersion: SCHEMA_VERSION,
      activeTheme: committedTheme,
      customPresets,
      themeOverrides,
      colorOverrides,
      paint: { vars: computeThemeVars(committedTheme), attrs: computeThemeAttrs(committedTheme) },
    });
    if (json === lastStorageJson) return;
    localStorage.setItem(STORAGE_KEY, json);
    lastStorageJson = json;
  } catch {}
}

/**
 * Apply a theme (replace semantics: the record is normalized onto the
 * built-in defaults, NOT merged onto the previously active theme).
 * @param {Object} theme - theme record (full or partial/legacy)
 * @param {Object} opts - { persist: boolean, skipStorage: boolean }
 */
export function applyTheme(theme, opts = {}) {
  // Cancel any pending live-preview flush so a stale drag frame can never
  // overwrite committed values (race: queued rAF vs commit).
  if (rafId) {
    cancelAnimationFrame(rafId);
    rafId = null;
  }
  pendingFields.clear();

  currentTheme = normalizeTheme(theme);
  // An older-schema built-in was just upgraded: heal storage once.
  const healed = Boolean(currentTheme.migrated);
  delete currentTheme.migrated;
  committedTheme = cloneTheme(currentTheme);

  let changed = writeVars(computeThemeVars(currentTheme));
  // Structural switches (material, micrographics layout) are attributes:
  // CSS branches on them, so Classic rules are never touched.
  try {
    changed = writeAttrs(computeThemeAttrs(currentTheme)) || changed;
  } catch {}
  setMotionScale(currentTheme.motionScale);
  setMotionProfile(currentTheme.motionProfile);

  // Update the localStorage cache for instant zero-FOUC cold starts.
  if (!opts.skipStorage) {
    writeStorage();
  }

  // Notify drawing widgets (canvas visualizer, inline-colored widgets) — only
  // when tokens actually changed, so boot re-applies stay silent.
  if (changed) {
    try {
      window.dispatchEvent(new CustomEvent("unidtk-theme-changed", {
        detail: cloneTheme(currentTheme),
      }));
    } catch {}
  }

  if (opts.persist || healed) {
    if (healed && opts.skipStorage) writeStorage();
    persistTheme();
  }
}

/**
 * Set a single theme token dynamically during live slider drag (rAF batched).
 * Only primitives are written; derived CSS aliases update automatically.
 * Event dispatch and persistence are commit-only (see commitLiveChange).
 */
export function setLiveToken(field, value) {
  if (!(field in currentTheme)) return;
  currentTheme[field] = value;
  if (field === "accent") currentTheme.accentRgb = hexToRgb(value);
  pendingFields.add(field);

  if (!rafId) {
    rafId = requestAnimationFrame(() => {
      rafId = null;
      const fields = pendingFields;
      pendingFields = new Set();
      const vars = {};
      for (const def of TOKEN_DEFS) {
        if (def.fields.some((f) => fields.has(f))) {
          if (def.vars) Object.assign(vars, def.vars(currentTheme));
          if (def.motion) def.motion(currentTheme);
        }
      }
      writeVars(vars);
      if (ATTR_FIELDS.some((f) => fields.has(f))) writeAttrs(computeThemeAttrs(currentTheme));
    });
  }
}

/** Persist all fields of a normalized theme back into its owning store (auto-save). */
function recordOwningStore(normalized) {
  if (normalized.isBuiltin) {
    themeOverrides[normalized.id] = overridesOf(normalized);
    colorOverrides[normalized.id] = colorsOf(normalized);
  } else {
    const idx = customPresets.findIndex((p) => p.id === normalized.id);
    if (idx >= 0) customPresets[idx] = cloneTheme(normalized);
    else customPresets.push(cloneTheme(normalized));
    colorOverrides[normalized.id] = colorsOf(normalized);
  }
}

/**
 * Called when a slider drag completes (change / pointerup) to commit and
 * persist. Re-normalizes the live-mutated state and auto-saves directly into
 * `customPresets` (for user themes) or `themeOverrides` (for built-ins).
 */
export function commitLiveChange() {
  const normalized = normalizeTheme(currentTheme);
  // Before applyTheme: its single redb write must already carry the updated preset/overrides.
  recordOwningStore(normalized);
  applyTheme(normalized, { persist: true });
}

/** Replace the active theme's colors and persist at once (no debounce). */
function applyColors(colors) {
  const next = normalizeTheme({ ...cloneTheme(currentTheme), palette: { ...colors.palette }, tintMap: { ...colors.tintMap } });
  recordOwningStore(next);
  applyTheme(next, { persist: true });
}

/** "Shuffle colours": a new random coloring; the old one stays restorable. */
export function shuffleColors() {
  previousColors = { palette: { ...currentTheme.palette }, tintMap: { ...currentTheme.tintMap } };
  applyColors(rollColors(newColorSeed()));
}

/** Undo the last shuffle. Returns false when there is nothing to restore. */
export function restorePreviousColors() {
  if (!previousColors) return false;
  const back = previousColors;
  previousColors = { palette: { ...currentTheme.palette }, tintMap: { ...currentTheme.tintMap } };
  applyColors(back);
  return true;
}

export function hasPreviousColors() {
  return Boolean(previousColors);
}

/**
 * Select a preset by ID and apply it immediately (replace semantics).
 * Widget SIZES follow only when they still equal the previously active
 * preset's defaults (i.e. the user never resized them); positions (x/y)
 * are never touched by themes. See migrateSizesToPreset.
 */
export function selectPreset(presetId) {
  const all = getAllPresets();
  const target = all.find((p) => p.id === presetId) || BUILTIN_PRESETS[0];
  const found = target.isBuiltin
    ? withThemeOverrides(target, themeOverrides, colorOverrides)
    : cloneTheme(target);
  const oldTheme = cloneTheme(currentTheme);
  applyTheme(found, { persist: true });
  migrateSizesToPreset(found, oldTheme);
  return found;
}

// Widget ids whose geometry presets must never manage:
// - micrographics positions itself (card forced 0x0 by the core);
// - vpn is hidden by default; orphans below are fossils, not widgets.
const SIZE_SKIP_IDS = new Set(["micrographics", "vpn", "glyph", "audio-circle"]);

function isSimulationId(id) {
  return typeof id === "string" && id.startsWith("simulation");
}

/**
 * Resolve the active preset's default size for a widget.
 * Folder widgets share the "folder" default. Returns null when the
 * preset has no opinion — then the core fallback applies.
 */
export function resolvePresetSize(widgetId, isFolder = false) {
  const sizes = (currentTheme && currentTheme.sizes) || {};
  if (widgetId && sizes[widgetId]) return { ...sizes[widgetId] };
  if (isFolder && sizes.folder) return { ...sizes.folder };
  return null;
}

/**
 * Push the configured sizes of the given preset into live cards
 * (no reload): mirrors the core's placement pass + glyph re-layout.
 */
function applySizesLive() {
  try {
    const positions = (configRef && configRef.positions) || {};
    document.querySelectorAll(".widget-card").forEach((card) => {
      const id = card.dataset.id || card.dataset.widgetType;
      if (!id) return;
      const pos = positions[id];
      if (!pos) return;
      if (pos.w) card.style.width = `${pos.w}px`;
      if (pos.h) card.style.height = `${pos.h}px`;
      if (card._glyphBarGeometry && typeof card._glyphBarGeometry.layout === "function") {
        try {
          card._glyphBarGeometry.layout();
        } catch {}
      }
    });
  } catch {}
}

/**
 * Bring widget sizes in configRef.positions onto newPreset's defaults —
 * but ONLY where they still equal oldPreset's defaults (or are missing).
 * Anything the user resized (differs from the old default) is preserved.
 * Positions (x/y) are never modified here.
 */
function migrateSizesToPreset(newPreset, oldTheme) {
  if (!configRef || !configRef.positions) return;
  const newSizes = (newPreset && newPreset.sizes) || {};
  const oldSizes = (oldTheme && oldTheme.sizes) || {};
  if (!Object.keys(newSizes).length) return;
  const positions = configRef.positions;
  let changed = false;
  const applyId = (posId, sizeKey) => {
    const next = newSizes[sizeKey];
    if (!next) return;
    const cur = positions[posId];
    if (!cur) return;
    if (!cur.w || !cur.h) {
      positions[posId] = { ...cur, w: next.w, h: next.h };
      changed = true;
      return;
    }
    const old = oldSizes[sizeKey];
    if (old && cur.w === old.w && cur.h === old.h && (cur.w !== next.w || cur.h !== next.h)) {
      positions[posId] = { ...cur, w: next.w, h: next.h };
      changed = true;
    }
  };
  for (const key of Object.keys(newSizes)) {
    if (key === "folder" || SIZE_SKIP_IDS.has(key) || isSimulationId(key)) continue;
    if (positions[key]) applyId(key, key);
  }
  // Folder widgets: every id that is not a known size key or skipped.
  if (newSizes.folder) {
    for (const id of Object.keys(positions)) {
      if (newSizes[id] || SIZE_SKIP_IDS.has(id) || isSimulationId(id)) continue;
      applyId(id, "folder");
    }
  }
  if (changed) {
    applySizesLive();
    persistTheme();
  }
}

/**
 * Reset all known widget sizes to the ACTIVE preset's defaults
 * (positions x/y are preserved). Returns the number of widgets reset.
 * Menu door: "Reset sizes to preset".
 */
export function resetSizesToPreset() {
  if (!configRef || !configRef.positions) return 0;
  const sizes = (currentTheme && currentTheme.sizes) || {};
  if (!Object.keys(sizes).length) return 0;
  const positions = configRef.positions;
  let n = 0;
  const setId = (posId, sizeKey) => {
    const next = sizes[sizeKey];
    if (!next || !positions[posId]) return;
    positions[posId] = { ...positions[posId], w: next.w, h: next.h };
    n++;
  };
  for (const key of Object.keys(sizes)) {
    if (key === "folder" || SIZE_SKIP_IDS.has(key) || isSimulationId(key)) continue;
    setId(key, key);
  }
  if (sizes.folder) {
    for (const id of Object.keys(positions)) {
      if (sizes[id] || SIZE_SKIP_IDS.has(id) || isSimulationId(id)) continue;
      setId(id, "folder");
    }
  }
  if (n) {
    applySizesLive();
    persistTheme();
  }
  return n;
}

function uniqueCustomId() {
  const taken = new Set(customPresets.map((p) => p.id));
  const base = `custom-${Date.now()}`;
  if (!taken.has(base)) return base;
  for (let i = 1; ; i++) {
    const candidate = `${base}-${i}`;
    if (!taken.has(candidate)) return candidate;
  }
}

/**
 * Create a brand-new custom theme from the clean neutral baseline ("+" card),
 * independent of the active theme and without copying active widget variants.
 */
export function createBlankCustomPreset() {
  const previousId = currentTheme.id;
  const id = uniqueCustomId();
  const name = nextCustomThemeName(customPresets);
  const preset = blankTheme(id, name);
  customPresets.push(preset);
  applyTheme(preset, { persist: true });
  return { preset: cloneTheme(preset), previousId };
}

/**
 * Rename a custom user preset in place (trimmed, max 32 chars).
 * Returns the sanitized name on success, or null if invalid / built-in.
 */
export function renameCustomPreset(presetId, newName) {
  const idx = customPresets.findIndex((p) => p.id === presetId);
  if (idx === -1) return null;
  const safe = String(newName || "").trim().slice(0, 32);
  if (!safe) return null;
  customPresets[idx] = { ...customPresets[idx], name: safe };
  if (currentTheme.id === presetId) {
    currentTheme = { ...currentTheme, name: safe };
    committedTheme = { ...committedTheme, name: safe };
    applyTheme(currentTheme, { persist: true });
  } else {
    flushPersistence();
  }
  return safe;
}

/**
 * Save current settings as a new custom user preset (kept for API compatibility).
 */
export function saveCustomPreset(name, overrides = {}) {
  const safeName = (name || "").trim() || nextCustomThemeName(customPresets);
  const newPreset = normalizeTheme({
    ...currentTheme,
    ...overrides,
    id: uniqueCustomId(),
    name: safeName,
  });
  customPresets.push(newPreset);
  copyWidgetVariantBindings(currentTheme.id, newPreset.id);
  applyTheme(newPreset, { persist: true });
  return newPreset;
}

/**
 * Delete a user-created preset. Returns an undo snapshot ({ preset, index,
 * wasActive, variants }) on success, or null if not found.
 */
export function deleteCustomPreset(presetId) {
  const idx = customPresets.findIndex((p) => p.id === presetId);
  if (idx === -1) return null;

  const preset = cloneTheme(customPresets[idx]);
  const wasActive = currentTheme.id === presetId;
  customPresets.splice(idx, 1);
  delete themeOverrides[presetId];
  delete colorOverrides[presetId];
  const variants = takeWidgetVariantBindings(presetId);

  // If the deleted preset was active, fall back to Nothing Classic with its overrides.
  if (wasActive) {
    const fallback = withThemeOverrides(BUILTIN_PRESETS[0], themeOverrides, colorOverrides);
    applyTheme(fallback, { persist: true });
  } else {
    flushPersistence();
  }
  return { preset, index: idx, wasActive, variants };
}

/**
 * Restore a deleted custom preset with its exact original id and strip position.
 */
export function restoreCustomPreset(preset, index = customPresets.length, { activate = true } = {}) {
  if (!preset || typeof preset !== "object" || BUILTIN_BY_ID.has(preset.id)) return null;
  const restored = normalizeTheme(preset);
  const existingIdx = customPresets.findIndex((p) => p.id === restored.id);
  if (existingIdx >= 0) {
    customPresets[existingIdx] = restored;
  } else {
    const at = Math.max(0, Math.min(Number(index) || 0, customPresets.length));
    customPresets.splice(at, 0, restored);
  }
  if (activate) {
    applyTheme(restored, { persist: true });
  } else {
    flushPersistence();
  }
  return cloneTheme(restored);
}

/**
 * Reset a built-in theme to its stock defaults. Returns an undo snapshot
 * ({ themeOverride, colorOverride, wasActive }) or null if not a built-in.
 */
export function resetBuiltinPreset(presetId) {
  const builtin = BUILTIN_BY_ID.get(presetId);
  if (!builtin) return null;
  const snapshot = {
    themeOverride: themeOverrides[presetId] ? JSON.parse(JSON.stringify(themeOverrides[presetId])) : null,
    colorOverride: colorOverrides[presetId] ? JSON.parse(JSON.stringify(colorOverrides[presetId])) : null,
    wasActive: currentTheme.id === presetId,
  };
  delete themeOverrides[presetId];
  delete colorOverrides[presetId];
  if (snapshot.wasActive) {
    applyTheme(builtin, { persist: true });
  } else {
    flushPersistence();
  }
  return snapshot;
}

/** Restore a built-in theme's overrides from a `resetBuiltinPreset` undo snapshot. */
export function restoreBuiltinOverrides(presetId, snapshot) {
  const builtin = BUILTIN_BY_ID.get(presetId);
  if (!builtin || !snapshot) return false;
  if (snapshot.themeOverride) themeOverrides[presetId] = JSON.parse(JSON.stringify(snapshot.themeOverride));
  else delete themeOverrides[presetId];
  if (snapshot.colorOverride) colorOverrides[presetId] = JSON.parse(JSON.stringify(snapshot.colorOverride));
  else delete colorOverrides[presetId];
  if (currentTheme.id === presetId || snapshot.wasActive) {
    applyTheme(withThemeOverrides(builtin, themeOverrides, colorOverrides), { persist: true });
  } else {
    flushPersistence();
  }
  return true;
}

/**
 * Synchronously mirror the active theme into the shared config object.
 * Called by the core's saveConfig() so widget-layout writes can never
 * serialize a stale theme payload — both redb write paths share one object.
 */
export function syncThemeIntoConfig() {
  if (!configRef) return;
  configRef.theme = cloneTheme(committedTheme);
  configRef.customPresets = customPresets.map(cloneTheme);
  configRef.themeOverrides = JSON.parse(JSON.stringify(themeOverrides));
  configRef.colorOverrides = JSON.parse(JSON.stringify(colorOverrides));
  delete configRef.userColors;
}

/**
 * Persist the theme into redb now. Commits are discrete (change, not input
 * events), and widgets-api serializes and coalesces every config write, so
 * no debounce: a debounce window was lost whenever the app quit inside it.
 */
function persistTheme() {
  syncThemeIntoConfig();
  if (!configRef) return;
  saveWidgetConfig(configRef).then((ok) => {
    if (!ok) console.error("[theme] failed to persist theme to redb");
  });
}

/** Persistence for state that must never be lost, including the local cache. */
function flushPersistence() {
  writeStorage();
  persistTheme();
}

/**
 * Initialize theme engine:
 * 1. Synchronously reads the cached theme from localStorage to eliminate FOUC
 *    before DOM paint (the cache is never rewritten on this path — it must
 *    survive a crash between boot and the redb reconcile).
 * 2. Wires the reference to the global config and reconciles with redb:
 *    persisted custom presets and legacy partial themes are normalized to the
 *    full schema; retired preset records are healed in place (rewritten once).
 */
export function initThemeSystem(globalConfig = null) {
  if (globalConfig) {
    configRef = globalConfig;
  }

  // 1. Fast path: restore from localStorage without rewriting it.
  let restored = false;
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (raw) {
      lastStorageJson = raw;
      const parsed = JSON.parse(raw);
      themeOverrides = loadThemeOverrides(parsed);
      colorOverrides = loadColorOverrides(parsed);
      if (Array.isArray(parsed.customPresets)) {
        customPresets = parsed.customPresets
          .map((p) => normalizeTheme(p))
          .filter((p) => !isRetiredTheme(p));
      }
      if (parsed.activeTheme && typeof parsed.activeTheme === "object" && !isRetiredTheme(parsed.activeTheme)) {
        applyTheme(parsed.activeTheme, { skipStorage: true });
        restored = true;
      }
    }
  } catch (err) {
    console.warn("[theme] error reading localStorage theme cache:", err);
    lastStorageJson = "";
  }

  // 2. Slow path: reconcile with the redb config if provided.
  if (globalConfig) {
    // redb is authoritative for the user's overrides; the cache only bridges boot.
    themeOverrides = { ...themeOverrides, ...loadThemeOverrides(globalConfig) };
    colorOverrides = { ...colorOverrides, ...loadColorOverrides(globalConfig) };
    if (Array.isArray(globalConfig.customPresets)) {
      customPresets = globalConfig.customPresets
        .map((p) => normalizeTheme(p))
        .filter((p) => !isRetiredTheme(p));
    }
    if (globalConfig.theme && typeof globalConfig.theme === "object") {
      if (isRetiredTheme(globalConfig.theme)) {
        // Retired preset in redb: heal the record once with the effective theme.
        applyTheme(currentTheme, { persist: true });
      } else {
        applyTheme(globalConfig.theme, { persist: false });
      }
    } else if (!restored) {
      // First boot: apply default Nothing Classic.
      applyTheme(currentTheme, { persist: false });
    }
  } else if (!restored) {
    // Boot call without config: apply defaults without destroying the cache.
    applyTheme(currentTheme, { skipStorage: true });
  }

  // 3. First run for this user (after the redb reconcile, so a stored coloring
  // always wins): deal their personal Sea Glass colors once and persist now.
  if (globalConfig && !themeOverrides[USER_COLOR_PRESET] && !colorOverrides[USER_COLOR_PRESET]) {
    const rolled = rollColors(newColorSeed());
    if (currentTheme.id === USER_COLOR_PRESET) {
      applyColors(rolled);
    } else {
      const sea = normalizeTheme({ ...BUILTIN_BY_ID.get(USER_COLOR_PRESET), ...rolled });
      themeOverrides[USER_COLOR_PRESET] = overridesOf(sea);
      colorOverrides[USER_COLOR_PRESET] = colorsOf(sea);
      flushPersistence();
    }
  }

  // 4. The active theme's record is the truth for its overrides: this also heals
  // overrides that an older build left behind the theme it saved, without marking
  // a stock built-in as modified when it matches defaults.
  if (globalConfig) {
    if (currentTheme.isBuiltin) {
      const stock = BUILTIN_BY_ID.get(currentTheme.id);
      if (stock && JSON.stringify(overridesOf(currentTheme)) !== JSON.stringify(overridesOf(stock))) {
        themeOverrides[currentTheme.id] = overridesOf(currentTheme);
        colorOverrides[currentTheme.id] = colorsOf(currentTheme);
      }
    } else {
      const idx = customPresets.findIndex((p) => p.id === currentTheme.id);
      if (idx >= 0) customPresets[idx] = cloneTheme(currentTheme);
      colorOverrides[currentTheme.id] = colorsOf(currentTheme);
    }
  }
}
