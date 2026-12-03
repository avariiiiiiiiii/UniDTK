/** Theme-to-widget appearance bindings. Modules declare the available variants.
 * See r[theme.widget-variants]. This API never names a module or a theme.
 */

import { invoke, listen } from "@unidtk/bridge";

const ID = /^[\w.-]{1,64}$/;
const unsafeKey = (key) => ["__proto__", "constructor", "prototype"].includes(key);
const validId = (key) => typeof key === "string" && ID.test(key) && !unsafeKey(key);
const own = (object, key) => Object.prototype.hasOwnProperty.call(object || {}, key);
const registry = new Map();
let config = null;
let save = () => Promise.resolve(false);
let themes = () => [];
let activeTheme = () => null;

listen("desk-layout-changed", (event) => {
  const bindings = event.payload?.config?.widgetVariants;
  if (!config || !bindings || typeof bindings !== "object" || Array.isArray(bindings)) return;
  config.widgetVariants = structuredClone(bindings);
  window.dispatchEvent(new CustomEvent("unidtk-widget-variants-changed", { detail: { themeId: activeTheme()?.id } }));
}).catch(() => {});

export function initWidgetVariants(configRef, saveConfig, themeProviders) {
  config = configRef;
  save = saveConfig;
  themes = themeProviders.themes;
  activeTheme = themeProviders.activeTheme;
}

/** Register only well-formed module contracts; preserve unavailable modules' bindings. */
export function registerWidgetVariants(modules) {
  registry.clear();
  for (const module of modules) {
    const declaration = module.variants;
    if (!validId(module.id) || !declaration || !Array.isArray(declaration.options)) continue;
    const options = declaration.options.filter((option) => validId(option?.id) && typeof option.label === "string" && option.label.trim());
    if (options.length < 2 || new Set(options.map((option) => option.id)).size !== options.length
        || !options.some((option) => option.id === declaration.default)) continue;
    registry.set(module.id, { ...declaration, name: module.name || module.id, options });
  }

  // One-time migration of old material-driven appearances (and per-theme defaults).
  // After this write the binding is independent of card coloring, including when a custom theme changes.
  let changed = false;
  for (const theme of themes()) {
    const actual = theme.id === activeTheme()?.id ? activeTheme() : theme;
    const legacyMaterial = actual.material || (actual.cardColorMode === "palette" ? "jelly" : "flat");
    for (const [widgetId, spec] of registry) {
      if (hasBinding(theme.id, widgetId)) continue;
      const preferred = spec.themeDefaults?.[theme.id] || spec.legacyMaterialDefaults?.[legacyMaterial];
      if (!hasOption(spec, preferred)) continue;
      putBinding(theme.id, widgetId, preferred);
      changed = true;
    }
  }
  if (changed) save();
}

const hasOption = (spec, id) => spec?.options.some((option) => option.id === id);
const hasBinding = (themeId, widgetId) => own(config?.widgetVariants?.[themeId], widgetId);

function putBinding(themeId, widgetId, variantId) {
  if (!config || !validId(themeId) || !validId(widgetId)) return;
  if (!config.widgetVariants || typeof config.widgetVariants !== "object" || Array.isArray(config.widgetVariants)) config.widgetVariants = {};
  if (!own(config.widgetVariants, themeId) || !config.widgetVariants[themeId] || typeof config.widgetVariants[themeId] !== "object" || Array.isArray(config.widgetVariants[themeId])) {
    config.widgetVariants[themeId] = {};
  }
  config.widgetVariants[themeId][widgetId] = variantId;
}

export function getVariantWidgets() {
  return [...registry].map(([id, spec]) => ({ id, name: spec.name, options: spec.options.map((option) => ({ ...option })) }));
}

/** A binding applies to all instances; until one exists, retain each legacy face. */
export function getWidgetVariant(widgetId, instanceId = widgetId, themeId = activeTheme()?.id) {
  const spec = registry.get(widgetId);
  if (!spec) return null;
  const bound = own(config?.widgetVariants, themeId) && own(config.widgetVariants[themeId], widgetId)
    ? config.widgetVariants[themeId][widgetId] : null;
  if (hasOption(spec, bound)) return bound;
  const legacy = spec.legacyPositionField && config?.positions?.[instanceId]?.[spec.legacyPositionField];
  return hasOption(spec, legacy) ? legacy : spec.default;
}

/** Save one binding; other themes and widget settings remain untouched. */
export async function setWidgetVariant(themeId, widgetId, variantId) {
  if (!config || !themes().some((theme) => theme.id === themeId) || !hasOption(registry.get(widgetId), variantId)) return false;
  const previous = config.widgetVariants?.[themeId]?.[widgetId];
  putBinding(themeId, widgetId, variantId);
  window.dispatchEvent(new CustomEvent("unidtk-widget-variants-changed", { detail: { themeId, widgetId } }));
  try {
    await invoke("desk_apply", { ops: [{ op: "widget_variant", theme: themeId, id: widgetId, variant: variantId }] });
    return true;
  } catch (error) {
    if (config.widgetVariants?.[themeId]?.[widgetId] === variantId) {
      if (previous === undefined) delete config.widgetVariants[themeId][widgetId];
      else putBinding(themeId, widgetId, previous);
      window.dispatchEvent(new CustomEvent("unidtk-widget-variants-changed", { detail: { themeId, widgetId } }));
    }
    console.error("[variants] failed to persist binding", error);
    return false;
  }
}

/** Called by theme creation/deletion before the theme's own config write. */
export function copyWidgetVariantBindings(fromId, toId) {
  if (!config || !validId(toId)) return;
  const ops = [];
  for (const [widgetId] of registry) {
    const variant = getWidgetVariant(widgetId, widgetId, fromId);
    if (variant) {
      putBinding(toId, widgetId, variant);
      ops.push({ op: "widget_variant", theme: toId, id: widgetId, variant });
    }
  }
  if (ops.length) invoke("desk_apply", { ops }).catch((error) => console.error("[variants] failed to copy bindings", error));
}

export function takeWidgetVariantBindings(themeId) {
  if (!config?.widgetVariants || !own(config.widgetVariants, themeId)) return {};
  const bindings = { ...config.widgetVariants[themeId] };
  delete config.widgetVariants[themeId];
  invoke("desk_apply", { ops: [{ op: "widget_variants_remove_theme", theme: themeId }] }).catch((error) => console.error("[variants] failed to remove bindings", error));
  return bindings;
}

export function restoreWidgetVariantBindings(themeId, bindings) {
  if (!config || !validId(themeId) || !bindings || typeof bindings !== "object") return;
  const ops = [];
  for (const [widgetId, variant] of Object.entries(bindings)) {
    if (validId(widgetId) && hasOption(registry.get(widgetId), variant)) {
      putBinding(themeId, widgetId, variant);
      ops.push({ op: "widget_variant", theme: themeId, id: widgetId, variant });
    }
  }
  window.dispatchEvent(new CustomEvent("unidtk-widget-variants-changed", { detail: { themeId } }));
  if (ops.length) invoke("desk_apply", { ops }).catch((error) => console.error("[variants] failed to restore bindings", error));
}
