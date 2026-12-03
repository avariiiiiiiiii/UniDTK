/**
 * UniDTK — customization panel (menu.js)
 *
 * A side panel on the right of the live desktop, inside the wallpaper window:
 *   1. "Desk" — the "Widgets" and "Folders" packs and arranging the desk; the
 *              settings of one item open as a sheet over the menu
 *   2. "Appearance" — theme, colours, everything else folded into "Fine-tune"
 * plus the VPN view, reached from "Desk" (the VPN widget may be hidden).
 */

import { invoke } from "@unidtk/bridge";
import { getWidgets, getDefaultWidgetConfig, getDisabledModules, setModuleEnabled } from "./widgets-api.js";
import { config, saveConfig, syncWidgets, relayoutWidgets, escapeHtml, enterArrangeMode, moveWidgetToHost } from "./unidtk-core.js";
import { openSheet } from "./popup.js";
import { surfaceManager } from "./surface-manager.js";
import {
  getActiveTheme,
  getAllPresets,
  getEffectivePreset,
  isBuiltinModified,
  setLiveToken,
  commitLiveChange,
  selectPreset,
  createBlankCustomPreset,
  renameCustomPreset,
  deleteCustomPreset,
  restoreCustomPreset,
  resetBuiltinPreset,
  restoreBuiltinOverrides,
  resetSizesToPreset,
  PALETTE_SLOTS,
  getTintTargets,
  getLookOptions,
  tintSlot,
  shuffleColors,
  restorePreviousColors,
} from "./theme.js";
import { showToast, showUndo } from "./toast.js";
import {
  FOLDER_ICONS, shortcutCount, listFolders, createFolder, updateFolder, deleteFolder,
  addItems, removeItem, renameItem, replaceItemTarget, missingTargets, pickTarget, clipboardDrafts,
} from "./folders.js";
import { hydrateShortcutIcons } from "./shortcut-icons.js";
import { getVariantWidgets, getWidgetVariant, setWidgetVariant, restoreWidgetVariantBindings } from "./widget-variants.js";

// One submission per click: the control stays disabled while its action is
// in flight, so a double click cannot create a folder or shortcut twice.
async function runOnce(control, action) {
  if (!control || control.disabled) return;
  control.disabled = true;
  try {
    await action();
  } catch (err) {
    showToast(`Не получилось: ${err?.message || err}`, { tone: "error" });
  } finally {
    if (control.isConnected) control.disabled = false;
  }
}

const TABS = [
  { id: "desk", label: "Стол" },
  { id: "look", label: "Вид" },
];

let panel = null;
let opener = null;
let currentView = "desk";

export function initMenu() {
  panel = document.getElementById("menuContainer");
  opener = document.getElementById("openMenu");
  if (!panel) return;
  renderShell();
  panel.addEventListener("keydown", onPanelKeydown);
}

function renderShell() {
  panel.innerHTML = `
    <header class="menu-header">
      <h2 class="menu-title" id="menuTitle">Настройки</h2>
      <button type="button" class="menu-icon-btn" id="menuCloseBtn" aria-label="Закрыть (Esc)">
        <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
          <line x1="18" y1="6" x2="6" y2="18"></line><line x1="6" y1="6" x2="18" y2="18"></line>
        </svg>
      </button>
    </header>
    <nav class="menu-tabs" role="tablist" aria-label="Разделы">
      ${TABS.map((t) => `
        <button type="button" class="menu-tab" role="tab" id="tab-${t.id}" data-tab="${t.id}"
          aria-controls="pane-${t.id}" aria-selected="false" tabindex="-1">${t.label}</button>
      `).join("")}
    </nav>
    <div class="menu-body">
      ${TABS.map((t) => `<section class="menu-pane" role="tabpanel" id="pane-${t.id}" aria-labelledby="tab-${t.id}" tabindex="0" hidden></section>`).join("")}
      <section class="menu-pane" id="pane-vpn" aria-label="VPN" hidden></section>
    </div>
    <footer class="menu-footer">
      <button type="button" class="menu-btn menu-btn-quiet" id="menuQuit">Выйти из UniDTK</button>
    </footer>
  `;

  panel.querySelectorAll(".menu-tab").forEach((tab) => {
    tab.addEventListener("click", () => showView(tab.dataset.tab));
  });
  panel.querySelector("#menuCloseBtn").addEventListener("click", () => closeMenu());
  const quit = panel.querySelector("#menuQuit");
  quit.addEventListener("click", () => runOnce(quit, () => invoke("quit_app")));
}

/**
 * Escape for the open menu, wherever focus is: VPN steps back to "Desk",
 * any other view closes. Called by the desktop's Escape chain before it folds
 * widgets; returns false when the menu is closed.
 */
export function handleMenuEscape() {
  if (!isMenuOpen()) return false;
  if (closeThemeContextMenu()) return true;
  if (renamingThemeId) {
    renamingThemeId = null;
    if (currentView === "look") renderLook();
    return true;
  }
  if (currentView === "vpn") showView("desk");
  else closeMenu();
  return true;
}

function onPanelKeydown(e) {
  // Tabs: arrows move between them (WAI-ARIA tabs pattern).
  const tab = e.target.closest?.(".menu-tab");
  if (tab && (e.key === "ArrowRight" || e.key === "ArrowLeft")) {
    e.preventDefault();
    const ids = TABS.map((t) => t.id);
    const next = ids[(ids.indexOf(tab.dataset.tab) + (e.key === "ArrowRight" ? 1 : ids.length - 1)) % ids.length];
    showView(next);
    panel.querySelector(`#tab-${next}`)?.focus();
  }
  // Enter submits the small inline forms (rename, new folder, search).
  if (e.key === "Enter" && e.target.matches?.("input[data-submit]")) {
    e.preventDefault();
    panel.querySelector(`#${e.target.dataset.submit}`)?.click();
  }
}

function showView(view) {
  closeThemeContextMenu();
  renamingThemeId = null;
  currentView = view;
  panel.querySelectorAll(".menu-tab").forEach((t) => {
    const active = t.dataset.tab === view;
    t.setAttribute("aria-selected", String(active));
    t.tabIndex = active ? 0 : -1;
  });
  panel.querySelectorAll(".menu-pane").forEach((p) => {
    p.hidden = p.id !== `pane-${view}`;
  });
  panel.querySelector(".menu-tabs").hidden = view === "vpn";
  if (view === "desk") renderDesk();
  else if (view === "look") renderLook();
  else if (view === "vpn") renderVpn();
}

export function isMenuOpen() {
  return Boolean(panel && !panel.hidden && !panel.classList.contains("closing"));
}

export function openMenu() {
  if (!panel) return;
  // The island of arrange mode takes the menu's slot; the menu returns on exit.
  if (document.body.classList.contains("edit-mode")) return;
  if (isMenuOpen()) {
    closeMenu();
    return;
  }
  panel.classList.remove("closing");
  panel.hidden = false;
  opener?.setAttribute("aria-expanded", "true");
  // Next frame: the slide-in transition needs a rendered start state.
  requestAnimationFrame(() => panel.classList.add("open"));
  showView(currentView === "vpn" ? "desk" : currentView);
  panel.querySelector(`#tab-${currentView}`)?.focus();
}

/** Open the desk tab (widgets and folders share it) with the Start list of one folder already unfolded. */
export function openFoldersFor(folderId) {
  startPickerFor = folderId;
  // "folders" is not a view any more: showView hides every pane for a name it does not know.
  currentView = "desk";
  if (isMenuOpen()) showView("desk");
  else openMenu();
}

export function closeMenu({ restoreFocus = true } = {}) {
  if (!isMenuOpen()) return;
  closeThemeContextMenu();
  renamingThemeId = null;
  clearHighlight();
  panel.classList.remove("open");
  panel.classList.add("closing");
  opener?.setAttribute("aria-expanded", "false");
  const done = () => {
    if (!panel.classList.contains("closing")) return;
    panel.classList.remove("closing");
    panel.hidden = true;
  };
  panel.addEventListener("transitionend", done, { once: true });
  // Reduced motion or a zero scale may skip the transition entirely.
  setTimeout(done, 700);
  if (restoreFocus) opener?.focus();
}

// ═══════════════════════════════════════════════════════════════════════════
// "Desk"
// ═══════════════════════════════════════════════════════════════════════════

function highlight(id) {
  clearHighlight();
  document.querySelector(`.widget-card[data-id="${CSS.escape(id)}"]`)?.classList.add("menu-highlight");
}

function clearHighlight() {
  document.querySelectorAll(".widget-card.menu-highlight").forEach((c) => c.classList.remove("menu-highlight"));
}

// What the user does to a module, and what the row says afterwards.
const STATE_ACTIONS = { desk: "Включить", background: "Скрыть", off: "Выключить" };
const STATE_NOUNS = { desk: "на столе", background: "скрыт, работает", off: "выключен" };

// One state per module. `off` stops a module with a backend; hiding the card
// leaves it working. Without a backend there is nothing left to run, so a
// hidden module is simply off and gets two actions instead of three.
function moduleState(w, disabled) {
  if (w.backend && disabled.has(w.id)) return "off";
  if (!(config.hidden || []).includes(w.id)) return "desk";
  return w.backend ? "background" : "off";
}

async function setModuleState(w, disabled, next) {
  const off = next === "off";
  if (w.backend && off !== disabled.has(w.id)) {
    await setModuleEnabled(w.id, !off);
    if (off) disabled.add(w.id);
    else disabled.delete(w.id);
  }
  // Switching off keeps the desk choice, so switching on restores it.
  if (!w.backend || !off) {
    const hidden = new Set(config.hidden || []);
    if (next === "desk") hidden.delete(w.id);
    else hidden.add(w.id);
    config.hidden = [...hidden];
    await saveConfig();
  }
  await syncWidgets();
}

function nestingHost(id, widgets) {
  const hostId = Object.keys(config.nested || {}).find((host) => config.nested[host].includes(id));
  return hostId ? widgets.find((w) => w.id === hostId) : null;
}

// A module without a backend is never "off", only hidden.
function stateNoun(w, state) {
  return !w.backend && state === "off" ? "скрыт" : STATE_NOUNS[state];
}

function widgetStatus(w, widgets, disabled) {
  const host = nestingHost(w.id, widgets);
  return host ? `внутри «${host.name}»` : stateNoun(w, moduleState(w, disabled));
}

function variantSelect(widget, themeId, attribute) {
  const selected = getWidgetVariant(widget.id, widget.id, themeId);
  const value = attribute === "data-variant-theme" ? themeId : widget.id;
  return `<select class="menu-select" ${attribute}="${escapeHtml(value)}" aria-label="${escapeHtml(widget.name)} — ${escapeHtml(getAllPresets().find((theme) => theme.id === themeId)?.name || themeId)}">
    ${widget.options.map((option) => `<option value="${escapeHtml(option.id)}" ${option.id === selected ? "selected" : ""}>${escapeHtml(option.label)}</option>`).join("")}
  </select>`;
}

function openWidgetSheet(w, origin, widgets, disabled) {
  openSheet(panel, origin, w.name, (body) => {
    const state = moduleState(w, disabled);
    const states = w.backend ? ["desk", "background", "off"] : ["desk", "off"];
    const host = nestingHost(w.id, widgets);
    const variantWidget = getVariantWidgets().find((widget) => widget.id === w.id);
    body.innerHTML = `
      <p class="menu-note">${escapeHtml(w.description || "")}</p>
      <div class="menu-pills" role="radiogroup" aria-label="${escapeHtml(w.name)}">
        ${states.map((value) => `
          <button type="button" class="menu-pill" role="radio" data-state="${value}" aria-checked="${value === state}">${w.backend || value !== "off" ? STATE_ACTIONS[value] : "Скрыть"}</button>
        `).join("")}
      </div>
      <p class="menu-note">${host ? `Сейчас внутри «${escapeHtml(host.name)}».` : `Сейчас ${stateNoun(w, state)}.`}</p>
      ${variantWidget ? `
        <h3 class="menu-heading">Варианты по темам</h3>
        ${getAllPresets().map((theme) => `<label class="menu-field"><span class="menu-field-label">${escapeHtml(theme.name)}${theme.id === getActiveTheme().id ? " · текущая" : ""}</span>${variantSelect(variantWidget, theme.id, "data-variant-theme")}</label>`).join("")}
      ` : ""}
      <div class="menu-actions">
        ${host ? `<button type="button" class="menu-btn" data-eject>Вынуть на стол</button>` : ""}
        ${w.settingsView ? `<button type="button" class="menu-btn" data-settings>Настроить ${escapeHtml(w.name)}…</button>` : ""}
      </div>`;
    body.querySelectorAll("[data-variant-theme]").forEach((select) => {
      select.addEventListener("change", () => runOnce(select, () => setWidgetVariant(select.dataset.variantTheme, w.id, select.value)));
    });
    body.querySelectorAll("[data-state]").forEach((pill) => {
      pill.addEventListener("click", () => runOnce(pill, async () => {
        await setModuleState(w, disabled, pill.dataset.state);
        openWidgetSheet.current?.refresh();
      }));
    });
    const eject = body.querySelector("[data-eject]");
    eject?.addEventListener("click", () => runOnce(eject, async () => {
      await moveWidgetToHost(w.id, null);
      openWidgetSheet.current?.refresh();
    }));
    body.querySelector("[data-settings]")?.addEventListener("click", () => {
      openWidgetSheet.current?.close();
      showView(w.settingsView);
    });
  }, () => {
    openWidgetSheet.current = null;
    renderDesk();
  }).then((sheet) => { openWidgetSheet.current = sheet; });
}

async function renderDesk() {
  const pane = panel.querySelector("#pane-desk");
  pane.innerHTML = `<div class="menu-empty">Загрузка…</div>`;

  let widgets;
  let disabled;
  try {
    [widgets, disabled] = await Promise.all([getWidgets(), getDisabledModules()]);
  } catch (err) {
    pane.innerHTML = `
      <div class="menu-empty menu-empty-error">
        Не удалось загрузить список виджетов: ${escapeHtml(String(err?.message || err))}
        <button type="button" class="menu-btn" data-retry>Повторить</button>
      </div>`;
    pane.querySelector("[data-retry]").addEventListener("click", renderDesk);
    return;
  }
  disabled = new Set(disabled);
  const modules = widgets.filter((w) => !w.isFolder);

  pane.innerHTML = `
    <div class="menu-actions">
      <button type="button" class="menu-btn menu-btn-primary" id="btnArrange">Расставить</button>
      <button type="button" class="menu-btn" id="btnResetPositions">Исходная раскладка</button>
    </div>

    <h3 class="menu-heading">Виджеты</h3>
    <ul class="menu-list">
      ${modules.map((w) => `
        <li class="menu-row" data-widget-id="${escapeHtml(w.id)}">
          <span class="menu-row-icon" aria-hidden="true">${w.iconSvg || ""}</span>
          <span class="menu-row-text">
            <span class="menu-row-name">${escapeHtml(w.name)}</span>
            <span class="menu-row-sub">${escapeHtml(widgetStatus(w, widgets, disabled))}</span>
          </span>
          <button type="button" class="menu-btn" data-widget-open>Настроить…</button>
        </li>`).join("")}
    </ul>

    <h3 class="menu-heading">Папки</h3>
    <div id="deskFolders"><div class="menu-empty">Загрузка…</div></div>
  `;

  pane.querySelectorAll(".menu-row[data-widget-id]").forEach((li) => {
    const w = modules.find((m) => m.id === li.dataset.widgetId);
    li.addEventListener("mouseenter", () => highlight(w.id));
    li.addEventListener("mouseleave", clearHighlight);
    const open = li.querySelector("[data-widget-open]");
    open.addEventListener("click", () => openWidgetSheet(w, open, widgets, disabled));
  });
  renderFolders();

  pane.querySelector("#btnArrange").addEventListener("click", () => {
    closeMenu({ restoreFocus: false });
    enterArrangeMode(() => { if (!isMenuOpen()) openMenu(); });
  });

  const resetBtn = pane.querySelector("#btnResetPositions");
  resetBtn.addEventListener("click", () => runOnce(resetBtn, async () => {
    const before = structuredClone(config.positions || {});
    const defaults = (await getDefaultWidgetConfig()).positions || {};
    const canvas = document.getElementById("widgets");
    const maxX = Math.max(0, (canvas?.clientWidth || window.innerWidth) - 120);
    const maxY = Math.max(0, (canvas?.clientHeight || window.innerHeight) - 64);
    // Geometry only: settings stored next to it (clock face, AI DJ,
    // micrographics style) are the user's and survive a layout reset.
    Object.entries(config.positions || {}).forEach(([id, pos]) => {
      delete pos.anchor;
      delete pos.ax;
      delete pos.ay;
      const def = defaults[id];
      if (def) {
        Object.assign(pos, { x: def.x, y: def.y });
        if (def.w) pos.w = def.w;
        if (def.h) pos.h = def.h;
        return;
      }
      // No kernel default (folders, instances): keep the place, only pull it back on screen.
      if (typeof pos.x === "number") pos.x = Math.min(Math.max(0, pos.x), maxX);
      if (typeof pos.y === "number") pos.y = Math.min(Math.max(0, pos.y), maxY);
    });
    await applyPositions();
    showUndo("Раскладка сброшена", async () => {
      config.positions = before;
      await applyPositions();
    });
  }));
}

async function applyPositions() {
  await saveConfig();
  document.querySelectorAll("#widgets > .widget-card").forEach((card) => {
    const pos = config.positions?.[card.dataset.id];
    if (!pos || card._geometryController) return;
    if (pos.w) card.style.width = pos.w + "px";
    if (pos.h) card.style.height = pos.h + "px";
    card._glyphBarGeometry?.layout();
  });
  relayoutWidgets();
}

// ═══════════════════════════════════════════════════════════════════════════
// "Folders"
// ═══════════════════════════════════════════════════════════════════════════

const ICON_LABELS = {
  folder: "Папка", terminal: "Терминал", gamepad: "Игры", code: "Код", globe: "Сайты",
  music: "Музыка", tools: "Инструменты", book: "Книги", star: "Избранное",
};

let startMenuCache = null;
// Which folder has its "From Start" list open (one at a time).
let startPickerFor = null;
let creatingFolder = false;

async function renderFolders() {
  const pane = panel.querySelector("#deskFolders");
  if (!pane) return;
  if (!pane.childElementCount) pane.innerHTML = `<div class="menu-empty">Загрузка…</div>`;

  let folders;
  try {
    folders = await listFolders();
  } catch (err) {
    pane.innerHTML = `
      <div class="menu-empty menu-empty-error">
        Не удалось загрузить папки: ${escapeHtml(String(err?.message || err))}
        <button type="button" class="menu-btn" data-retry>Повторить</button>
      </div>`;
    pane.querySelector("[data-retry]").addEventListener("click", renderFolders);
    return;
  }
  const missing = await missingTargets(folders.flatMap((f) => f.items || []));

  pane.innerHTML = `
    <div class="menu-actions">
      <button type="button" class="menu-btn" id="btnNewFolder" aria-expanded="${creatingFolder}">+ Папка</button>
    </div>
    <form class="menu-new-folder" id="newFolderForm" ${creatingFolder ? "" : "hidden"}>
      <input type="text" class="menu-input" id="newFolderName" placeholder="Название, например «Игры»" maxlength="40" aria-label="Название папки">
      <div class="menu-icon-pick" role="radiogroup" aria-label="Значок папки">
        ${Object.entries(FOLDER_ICONS).map(([key, svg], i) => `
          <button type="button" class="menu-icon-choice" role="radio" data-icon="${key}" aria-checked="${i === 0}" aria-label="${ICON_LABELS[key] || key}">${svg}</button>
        `).join("")}
      </div>
      <div class="menu-actions">
        <button type="submit" class="menu-btn menu-btn-primary">Создать</button>
        <button type="button" class="menu-btn" id="btnCancelFolder">Отмена</button>
      </div>
    </form>

    ${folders.length ? `<ul class="menu-list">${folders.map(folderRow).join("")}</ul>` : `
      <div class="menu-empty">Папок пока нет. Папка — это значок на столе, внутри которого лежат ваши программы, файлы и сайты.</div>
    `}
  `;

  bindFolderList(pane, folders);
}

function folderRow(f) {
  const hidden = (config.hidden || []).includes(f.id);
  return `
    <li class="menu-row" data-folder-id="${escapeHtml(f.id)}">
      <span class="menu-row-icon" aria-hidden="true">${f.icon_svg || FOLDER_ICONS.folder}</span>
      <span class="menu-row-text">
        <span class="menu-row-name">${escapeHtml(f.name)}</span>
        <span class="menu-row-sub">${shortcutCount((f.items || []).length)}</span>
      </span>
      <button type="button" class="menu-btn" data-folder-open>Настроить…</button>
      <label class="menu-switch" title="Показывать на столе">
        <input type="checkbox" class="folder-vis-toggle" ${hidden ? "" : "checked"} aria-label="Показывать «${escapeHtml(f.name)}»">
        <span class="menu-slider" aria-hidden="true"></span>
      </label>
    </li>`;
}

function openFolderSheet(folderId, origin) {
  let sheet = null;
  openSheet(panel, origin, "Папка", async (body) => {
    const folder = (await listFolders()).find((f) => f.id === folderId);
    if (!folder) {
      sheet?.close();
      return;
    }
    const missing = await missingTargets(folder.items || []);
    body.innerHTML = folderCard(folder, missing);
    hydrateShortcutIcons(body);
    bindFolderCard(body.querySelector(".menu-folder"), folder, () => (sheet?.isOpen() ? sheet.refresh() : renderFolders()));
  }, renderFolders).then((opened) => { sheet = opened; });
}

function folderCard(f, missing) {
  const items = f.items || [];
  const picker = startPickerFor === f.id;
  return `
    <article class="menu-folder" data-folder-id="${escapeHtml(f.id)}">
      <header class="menu-folder-head">
        <span class="menu-folder-icon" aria-hidden="true">${f.icon_svg || FOLDER_ICONS.folder}</span>
        <input type="text" class="menu-input menu-folder-name" value="${escapeHtml(f.name)}" maxlength="40" aria-label="Название папки">
        <span class="menu-row-sub">${shortcutCount(items.length)}</span>
        <button type="button" class="menu-icon-btn" data-delete-folder aria-label="Удалить папку «${escapeHtml(f.name)}»">
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><polyline points="3 6 5 6 21 6"></polyline><path d="M19 6v14a2 2 0 01-2 2H7a2 2 0 01-2-2V6m3 0V4a2 2 0 012-2h4a2 2 0 012 2v2"></path></svg>
        </button>
      </header>
      ${items.length ? `
        <ul class="menu-list menu-shortcuts">
          ${items.map((it) => {
            const gone = missing.has(it.target);
            return `
            <li class="menu-row ${gone ? "is-missing" : ""}" data-item-id="${escapeHtml(it.id)}">
              <span class="menu-row-icon">
                <img alt="" hidden data-icon-target="${escapeHtml(it.target)}">
                <span class="menu-row-glyph" aria-hidden="true">${it.kind === "url" ? FOLDER_ICONS.globe : it.kind === "folder" ? FOLDER_ICONS.folder : ""}</span>
              </span>
              <span class="menu-row-text">
                <input type="text" class="menu-input menu-inline-input" value="${escapeHtml(it.name)}" maxlength="60" aria-label="Название ярлыка">
                ${gone ? `<span class="menu-row-sub menu-warn">Недоступен — файл перемещён или удалён</span>` : ""}
              </span>
              ${gone ? `<button type="button" class="menu-btn" data-relink>Найти…</button>` : ""}
              <button type="button" class="menu-icon-btn" data-remove-item aria-label="Убрать «${escapeHtml(it.name)}»">
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"></line><line x1="6" y1="6" x2="18" y2="18"></line></svg>
              </button>
            </li>`;
          }).join("")}
        </ul>
      ` : `<p class="menu-note">Пусто. Добавьте программу из Пуска, файл или папку.</p>`}
      <div class="menu-actions">
        <button type="button" class="menu-btn" data-from-start aria-expanded="${picker}">Из Пуска</button>
        <button type="button" class="menu-btn" data-pick-file>Файл…</button>
        <button type="button" class="menu-btn" data-pick-folder>Папку…</button>
        <button type="button" class="menu-btn" data-paste title="То, что скопировано: файлы или ссылка">Вставить</button>
      </div>
      ${picker ? `
        <div class="menu-start" data-start-picker>
          <input type="search" class="menu-input" data-start-search placeholder="Поиск программы" aria-label="Поиск программы">
          <ul class="menu-list menu-start-list" role="listbox" aria-label="Программы из Пуска">
            <li class="menu-empty">Загрузка…</li>
          </ul>
        </div>
      ` : ""}
    </article>`;
}

function bindFolderList(pane, folders) {
  const refresh = () => renderFolders();

  const form = pane.querySelector("#newFolderForm");
  let iconKey = "folder";
  pane.querySelector("#btnNewFolder").addEventListener("click", () => {
    creatingFolder = !creatingFolder;
    form.hidden = !creatingFolder;
    if (creatingFolder) form.querySelector("#newFolderName").focus();
  });
  pane.querySelector("#btnCancelFolder").addEventListener("click", () => {
    creatingFolder = false;
    form.hidden = true;
  });
  form.querySelectorAll(".menu-icon-choice").forEach((btn) => {
    btn.addEventListener("click", () => {
      iconKey = btn.dataset.icon;
      form.querySelectorAll(".menu-icon-choice").forEach((b) => b.setAttribute("aria-checked", String(b === btn)));
    });
  });
  form.addEventListener("submit", (e) => {
    e.preventDefault();
    const submit = form.querySelector('[type="submit"]');
    runOnce(submit, async () => {
      const folder = await createFolder(form.querySelector("#newFolderName").value, iconKey);
      creatingFolder = false;
      showToast(`Папка «${folder.name}» появилась на столе`);
      await refresh();
    });
  });

  pane.querySelectorAll("[data-folder-id]").forEach((li) => {
    const open = li.querySelector("[data-folder-open]");
    open.addEventListener("click", () => openFolderSheet(li.dataset.folderId, open));
    const toggle = li.querySelector(".folder-vis-toggle");
    toggle.addEventListener("change", () => runOnce(toggle, async () => {
      const hidden = new Set(config.hidden || []);
      if (toggle.checked) hidden.delete(li.dataset.folderId);
      else hidden.add(li.dataset.folderId);
      config.hidden = [...hidden];
      await saveConfig();
      await syncWidgets();
    }));
  });
}

function bindFolderCard(card, folder, refresh) {
  const nameInput = card.querySelector(".menu-folder-name");
  nameInput.addEventListener("change", () => {
    const name = nameInput.value.trim();
    if (!name) {
      nameInput.value = folder.name;
      return;
    }
    updateFolder(folder, { name }).then((next) => Object.assign(folder, next))
      .catch((err) => {
        nameInput.value = folder.name;
        showToast(`Не переименовано: ${err?.message || err}`, { tone: "error" });
      });
  });
  nameInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") nameInput.blur();
  });

  const del = card.querySelector("[data-delete-folder]");
  del.addEventListener("click", () => runOnce(del, async () => {
    await deleteFolder(folder, refresh);
    await refresh();
  }));

  card.querySelectorAll(".menu-row[data-item-id]").forEach((li) => {
    const itemId = li.dataset.itemId;
    const input = li.querySelector(".menu-inline-input");
    input.addEventListener("change", () => {
      renameItem(folder, itemId, input.value).then((next) => Object.assign(folder, next))
        .catch((err) => showToast(`Не переименовано: ${err?.message || err}`, { tone: "error" }));
    });
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") input.blur();
    });
    const remove = li.querySelector("[data-remove-item]");
    remove.addEventListener("click", () => runOnce(remove, async () => {
      await removeItem(folder, itemId, refresh);
      await refresh();
    }));
    const relink = li.querySelector("[data-relink]");
    relink?.addEventListener("click", () => runOnce(relink, async () => {
      const item = folder.items.find((it) => it.id === itemId);
      const draft = await pickTarget(item?.kind === "folder");
      if (!draft) return;
      await replaceItemTarget(folder, itemId, draft);
      await refresh();
    }));
  });

  const add = (drafts) => addItems(folder, drafts).then(refresh);
  const pickFile = card.querySelector("[data-pick-file]");
  pickFile.addEventListener("click", () => runOnce(pickFile, async () => {
    const draft = await pickTarget(false);
    if (draft) await add([draft]);
  }));
  const pickFolder = card.querySelector("[data-pick-folder]");
  pickFolder.addEventListener("click", () => runOnce(pickFolder, async () => {
    const draft = await pickTarget(true);
    if (draft) await add([draft]);
  }));
  const paste = card.querySelector("[data-paste]");
  paste.addEventListener("click", () => runOnce(paste, async () => {
    const drafts = await clipboardDrafts();
    if (!drafts.length) {
      showToast("В буфере обмена нет ни файлов, ни ссылки");
      return;
    }
    await add(drafts);
  }));

  card.querySelector("[data-from-start]").addEventListener("click", () => {
    startPickerFor = startPickerFor === folder.id ? null : folder.id;
    refresh();
  });
  const picker = card.querySelector("[data-start-picker]");
  if (picker) bindStartPicker(picker, (draft) => add([draft]));
}

async function bindStartPicker(picker, onPick) {
  const list = picker.querySelector(".menu-start-list");
  const search = picker.querySelector("[data-start-search]");
  search.focus();

  const load = async () => {
    list.innerHTML = `<li class="menu-empty">Загрузка…</li>`;
    try {
      startMenuCache = startMenuCache || await invoke("start_menu_list");
      draw();
    } catch (err) {
      startMenuCache = null;
      list.innerHTML = `<li class="menu-empty menu-empty-error">Не удалось прочитать меню Пуск: ${escapeHtml(String(err?.message || err))}
        <button type="button" class="menu-btn" data-retry>Повторить</button></li>`;
      list.querySelector("[data-retry]").addEventListener("click", load);
    }
  };

  const draw = () => {
    const q = search.value.trim().toLowerCase();
    const apps = startMenuCache.filter((a) => !q || a.name.toLowerCase().includes(q));
    if (!startMenuCache.length) {
      list.innerHTML = `<li class="menu-empty">В меню Пуск нет программ</li>`;
      return;
    }
    if (!apps.length) {
      list.innerHTML = `<li class="menu-empty">Ничего не нашлось</li>`;
      return;
    }
    list.innerHTML = apps.slice(0, 200).map((a) => `
      <li>
        <button type="button" class="menu-start-app" role="option" data-index="${startMenuCache.indexOf(a)}">
          <span class="menu-row-icon"><img alt="" hidden data-icon-target="${escapeHtml(a.target)}"><span class="menu-row-glyph" aria-hidden="true"></span></span>
          <span class="menu-row-name">${escapeHtml(a.name)}</span>
        </button>
      </li>
    `).join("");
    hydrateShortcutIcons(list);
  };

  search.addEventListener("input", () => {
    if (startMenuCache) draw();
  });
  list.addEventListener("click", (e) => {
    const btn = e.target.closest(".menu-start-app");
    if (!btn) return;
    const app = startMenuCache[Number(btn.dataset.index)];
    runOnce(btn, () => onPick({ name: app.name, target: app.target, args: app.args, kind: app.kind }));
  });
  await load();
}

// ═══════════════════════════════════════════════════════════════════════════
// "Appearance"
// ═══════════════════════════════════════════════════════════════════════════

const SLOT_LABELS = {
  neutral: "Нейтральный", blue: "Цвет 1", aqua: "Цвет 2", mint: "Цвет 3",
  lilac: "Цвет 4", peach: "Цвет 5", magenta: "Цвет 6", coral: "Коралловый",
};

// Secondary color fields in "Тонкая настройка" (only visibly painted tokens).
const PALETTE_FIELDS = [
  { field: "surfaceRgb", label: "Фон панелей", kind: "rgb", mode: "palette" },
  { field: "bgElevRgb", label: "Подсветка и рамки", kind: "rgb" },
  { field: "scrimRgb", label: "Тени и подложки", kind: "rgb" },
  { field: "statusOk", label: "Статус: норма", kind: "hex" },
  { field: "statusWarn", label: "Статус: внимание", kind: "hex" },
  { field: "statusError", label: "Статус: ошибка", kind: "hex" },
];

const pct = (v) => `${Math.round(v * 100)}%`;

// Unified elementary optics — every slider works in every theme.
const OPTICS_SLIDERS = [
  { field: "glassOpacity", label: "Плотность стекла", min: 0.4, max: 1, step: 0.02, fmt: pct },
  { field: "blur", label: "Размытие фона", min: 0, max: 36, step: 4, fmt: (v) => `${v} пикс.` },
  { field: "glassGrain", label: "Зерно", min: 0, max: 1, step: 0.02, fmt: pct },
  { field: "glassSheen", label: "Блик", min: 0, max: 1, step: 0.05, fmt: pct },
  { field: "glassRim", label: "Светлый ободок", min: 0, max: 1, step: 0.05, fmt: pct },
  { field: "glassDepth", label: "Тёмная кромка", min: 0, max: 1, step: 0.05, fmt: pct },
  { field: "borderOpacity", label: "Обводка карточек", min: 0, max: 0.4, step: 0.02, fmt: pct },
  { field: "glassShadow", label: "Тень", min: 0, max: 1, step: 0.05, fmt: pct },
  { field: "shadowOffset", label: "Сдвиг тени", min: 0, max: 24, step: 1, fmt: (v) => `${v} пикс.` },
  { field: "surfaceTint", label: "Оттенок раскрытых окон", min: 0, max: 1, step: 0.05, fmt: pct },
];

const GEOMETRY_SLIDERS = [
  { field: "radiusCard", label: "Скругление углов", min: 0, max: 28, step: 2, fmt: (v) => `${v} пикс.`,
    also: (v) => setLiveToken("radiusSurface", v + 8) },
  { field: "radiusStrip", label: "Скругление полос", min: 0, max: 64, step: 2, fmt: (v) => (v >= 64 ? "пилюля" : `${v} пикс.`),
    toUi: (v) => Math.min(64, v), fromUi: (v) => (v >= 64 ? 999 : v) },
];

const INK_SLIDER = {
  field: "inkDepth", label: "Насыщенность авто-текста", min: 0.15, max: 0.38, step: 0.01,
  fmt: (v) => Number(v).toFixed(2),
};

const MOTION_SLIDER = {
  field: "motionScale", label: "Длительность анимаций", min: 0, max: 2, step: 0.05,
  fmt: (v) => (v === 0 ? "без анимаций" : `×${Number(v).toFixed(2)}`),
};

const ALL_SLIDERS = [...OPTICS_SLIDERS, ...GEOMETRY_SLIDERS, INK_SLIDER, MOTION_SLIDER];

const CHOICES = [
  // Must stay in sync with FONT_DISPLAY_OPTIONS / FONT_BODY_OPTIONS in theme.js (exact strings).
  { field: "fontDisplay", label: "Шрифт заголовков", options: [["'Ndot', monospace", "Ndot"], ["'Geist', sans-serif", "Geist"], ["'Segoe UI', 'Geist', sans-serif", "Segoe UI"], ["system-ui, sans-serif", "Системный"]] },
  { field: "fontBody", label: "Шрифт текста", options: [["'Geist', sans-serif", "Geist"], ["'Segoe UI', 'Geist', sans-serif", "Segoe UI"], ["system-ui, sans-serif", "Системный"], ["'Ndot', monospace", "Ndot"]] },
  { field: "motionProfile", label: "Характер анимаций", options: [["responsive", "Отзывчивый"], ["balanced", "Сбалансированный"], ["fluid", "Плавный"]] },
];

let fineOpen = false;
let renamingThemeId = null;
let themeContextMenuEl = null;

function closeThemeContextMenu() {
  if (!themeContextMenuEl) return false;
  const el = themeContextMenuEl;
  themeContextMenuEl = null;
  if (surfaceManager.getRecord(el)) {
    surfaceManager.closeSurface(el);
  } else if (el.isConnected) {
    el.remove();
  }
  return true;
}

function rgbToHex(rgb) {
  const m = String(rgb || "").match(/(\d{1,3})\s*,\s*(\d{1,3})\s*,\s*(\d{1,3})/);
  if (!m) return "#ffffff";
  const part = (n) => Math.max(0, Math.min(255, Number(n))).toString(16).padStart(2, "0");
  return `#${part(m[1])}${part(m[2])}${part(m[3])}`;
}

function hexToRgb(hex) {
  const h = String(hex || "").replace("#", "");
  if (!/^[0-9a-fA-F]{6}$/.test(h)) return null;
  return `${parseInt(h.slice(0, 2), 16)}, ${parseInt(h.slice(2, 4), 16)}, ${parseInt(h.slice(4, 6), 16)}`;
}

// Only validated hex values may enter HTML attributes (defense in depth —
// normalizeTheme already guarantees the shape for everything it returns).
function safeColor(value, fallback = "#ffffff") {
  return /^#[0-9a-fA-F]{6}$/.test(value) ? value : fallback;
}

function renderSliderHtml(sl, t) {
  const v = Number(t[sl.field] ?? 0);
  const ui = sl.toUi ? sl.toUi(v) : v;
  return `
    <label class="menu-field">
      <span class="menu-field-label">${sl.label}<output data-out="${sl.field}">${sl.fmt(ui)}</output></span>
      <input type="range" class="menu-range" data-slider="${sl.field}" min="${sl.min}" max="${sl.max}" step="${sl.step}" value="${ui}">
    </label>`;
}

function startThemeRename(presetId) {
  const target = getAllPresets().find((p) => p.id === presetId && !p.isBuiltin);
  if (!target) return;
  closeThemeContextMenu();
  renamingThemeId = presetId;
  renderLook();
  const input = panel?.querySelector(`.menu-theme-rename[data-rename-preset="${CSS.escape(presetId)}"]`);
  if (input) {
    input.focus();
    input.select();
  }
}

function openThemeContextMenu(presetId, clientX, clientY, originEl) {
  closeThemeContextMenu();
  const preset = getAllPresets().find((p) => p.id === presetId);
  if (!preset) return;

  const menu = document.createElement("div");
  menu.className = "menu-theme-ctx";
  menu.setAttribute("role", "menu");
  menu.setAttribute("aria-label", `Действия для темы «${preset.name}»`);

  if (preset.isBuiltin) {
    const modified = isBuiltinModified(preset.id);
    menu.innerHTML = `
      <button type="button" class="menu-theme-ctx-item" role="menuitem" data-ctx="reset" ${modified ? "" : "disabled"}>
        Сбросить к исходным
      </button>`;
  } else {
    menu.innerHTML = `
      <button type="button" class="menu-theme-ctx-item" role="menuitem" data-ctx="rename">Переименовать</button>
      <button type="button" class="menu-theme-ctx-item menu-theme-ctx-danger" role="menuitem" data-ctx="delete">Удалить</button>`;
  }

  menu.style.left = `${Math.max(8, clientX)}px`;
  menu.style.top = `${Math.max(8, clientY)}px`;
  document.body.appendChild(menu);

  // Clamp within viewport after mount so menu never clips off the right/bottom edge.
  const rect = menu.getBoundingClientRect();
  const clampedX = Math.max(8, Math.min(clientX, window.innerWidth - rect.width - 8));
  const clampedY = Math.max(8, Math.min(clientY, window.innerHeight - rect.height - 8));
  menu.style.left = `${clampedX}px`;
  menu.style.top = `${clampedY}px`;

  themeContextMenuEl = menu;
  menu.addEventListener("click", (e) => {
    const item = e.target.closest("[data-ctx]");
    if (!item || item.disabled) return;
    const action = item.dataset.ctx;
    closeThemeContextMenu();
    if (action === "rename") {
      startThemeRename(preset.id);
    } else if (action === "delete") {
      const snap = deleteCustomPreset(preset.id);
      if (renamingThemeId === preset.id) renamingThemeId = null;
      renderLook();
      if (snap) {
        showUndo(`Тема «${snap.preset.name}» удалена`, () => {
          const restored = restoreCustomPreset(snap.preset, snap.index, { activate: snap.wasActive });
          if (restored) restoreWidgetVariantBindings(restored.id, snap.variants);
          renderLook();
        });
      }
    } else if (action === "reset") {
      const snap = resetBuiltinPreset(preset.id);
      renderLook();
      if (snap) {
        showUndo(`Тема «${preset.name}» сброшена`, () => {
          restoreBuiltinOverrides(preset.id, snap);
          renderLook();
        });
      }
    }
  });

  surfaceManager.openSurface(menu, {
    origin: originEl,
    display: "flex",
    closeOnOutsideClick: true,
    onClosed: () => {
      if (themeContextMenuEl === menu) themeContextMenuEl = null;
      menu.remove();
    },
  });
}

function renderLook(opts = {}) {
  const pane = panel.querySelector("#pane-look");
  const prevScroll = pane.querySelector(".menu-themes")?.scrollLeft || 0;
  const t = getActiveTheme();
  const presets = getAllPresets();
  const accents = [...new Set(PALETTE_SLOTS.map((s) => safeColor(t.palette?.[s], "")).filter(Boolean))];
  const paletteMode = t.cardColorMode === "palette";
  const forMode = (spec) => !spec.mode || spec.mode === t.cardColorMode;
  const variantWidgets = getVariantWidgets();

  pane.innerHTML = `
    <h3 class="menu-sec-head menu-sec-first">Тема</h3>
    <div class="menu-themes" role="radiogroup" aria-label="Тема">
      ${presets.map((p) => {
        const eff = getEffectivePreset(p.id);
        const isPalette = eff.cardColorMode === "palette";
        const isRenaming = !p.isBuiltin && renamingThemeId === p.id;
        const swatchHtml = isPalette
          ? `<span style="background: ${safeColor(eff.accent, "#4a5fc1")}; opacity: 1;"></span>
             <span style="background: ${safeColor(eff.palette?.[tintSlot(eff, "clock")] || eff.palette?.lilac, "#c9b8f2")}; opacity: 1;"></span>
             <span style="background: ${safeColor(eff.palette?.[tintSlot(eff, "folder")] || eff.palette?.mint, "#b5e8b0")}; opacity: 1;"></span>`
          : `<span style="background: ${safeColor(eff.accent, "#d71921")}; opacity: 1;"></span>
             <span style="background: rgb(${escapeHtml(eff.bgBase || "15, 18, 30")}); opacity: 1; box-shadow: inset 0 0 0 1px rgba(${escapeHtml(eff.fgRgb || "255, 255, 255")}, 0.18);"></span>
             <span></span>`;
        return `
        <div class="menu-theme" role="radio" tabindex="0" aria-checked="${p.id === t.id}"
          data-preset="${escapeHtml(p.id)}" data-builtin="${p.isBuiltin ? "true" : "false"}"
          data-sheen="${Number(eff.glassSheen) > 0 ? "true" : "false"}"
          style="--theme-card-bg: rgb(${escapeHtml(eff.surfaceRgb || "18, 18, 24")}); --theme-card-fg: rgb(${escapeHtml(eff.fgRgb || "255, 255, 255")}); --theme-card-accent: ${safeColor(eff.accent, "#d71921")};">
          <span class="menu-theme-swatch" aria-hidden="true">${swatchHtml}</span>
          ${isRenaming
            ? `<input type="text" class="menu-theme-rename" data-rename-preset="${escapeHtml(p.id)}" value="${escapeHtml(p.name)}" maxlength="32" aria-label="Название темы">`
            : `<span class="menu-theme-name">${escapeHtml(p.name)}</span>`}
        </div>`;
      }).join("")}
      <button type="button" class="menu-theme menu-theme-add" id="btnAddTheme" aria-label="Создать новую тему">
        <span class="menu-theme-add-icon" aria-hidden="true">
          <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round">
            <line x1="12" y1="5" x2="12" y2="19"></line><line x1="5" y1="12" x2="19" y2="12"></line>
          </svg>
        </span>
        <span class="menu-theme-add-label">Новая</span>
      </button>
    </div>

    ${variantWidgets.length ? `
      <h3 class="menu-sec-head">Варианты виджетов</h3>
      <div class="menu-variants">
        ${variantWidgets.map((widget) => `<label class="menu-variant-row"><span>${escapeHtml(widget.name)}</span>${variantSelect(widget, t.id, "data-variant-widget")}</label>`).join("")}
      </div>
    ` : ""}

    <h3 class="menu-sec-head">Цвета</h3>
    <span class="menu-field-label">Окраска карточек</span>
    <div class="menu-pills" role="radiogroup" aria-label="Окраска карточек">
      <button type="button" class="menu-pill" role="radio" data-choice="cardColorMode" data-value="&quot;single&quot;" aria-checked="${!paletteMode}">Единый цвет</button>
      <button type="button" class="menu-pill" role="radio" data-choice="cardColorMode" data-value="&quot;palette&quot;" aria-checked="${paletteMode}">Палитра</button>
    </div>

    ${paletteMode ? `
      <div class="menu-colors" style="margin-top: 10px;">
        <label class="menu-color"><input type="color" data-field="accent" data-kind="hex" value="${safeColor(t.accent, "#4a5fc1")}"><span>Акцентный цвет</span></label>
      </div>
      <div class="menu-accents" role="radiogroup" aria-label="Акцентный цвет">
        ${accents.map((c) => `
          <button type="button" class="menu-accent" role="radio" aria-checked="${c.toLowerCase() === String(t.accent).toLowerCase()}"
            data-accent="${c}" style="background: ${c};" aria-label="Акцент ${c}"></button>
        `).join("")}
      </div>
      <div class="menu-actions">
        <button type="button" class="menu-btn" id="btnShuffle">Перемешать цвета</button>
      </div>
    ` : `
      <div class="menu-colors" style="margin-top: 10px;">
        <label class="menu-color"><input type="color" data-field="accent" data-kind="hex" value="${safeColor(t.accent, "#d71921")}"><span>Акцент</span></label>
        <label class="menu-color"><input type="color" data-field="bgBase" data-kind="rgb" value="${rgbToHex(t.bgBase)}"><span>Фон карточек</span></label>
        <label class="menu-color"><input type="color" data-field="fgRgb" data-kind="rgb" value="${rgbToHex(t.fgRgb)}"><span>Текст и значки</span></label>
        <label class="menu-color"><input type="color" data-field="surfaceRgb" data-kind="rgb" value="${rgbToHex(t.surfaceRgb)}"><span>Фон панелей</span></label>
      </div>
    `}

    <details class="menu-details" id="lookFine" ${fineOpen ? "open" : ""}>
      <summary>Тонкая настройка</summary>

      <h4 class="menu-subhead">Поверхность и оптика</h4>
      ${OPTICS_SLIDERS.map((sl) => renderSliderHtml(sl, t)).join("")}

      <h4 class="menu-subhead">Геометрия</h4>
      ${GEOMETRY_SLIDERS.map((sl) => renderSliderHtml(sl, t)).join("")}
      <div class="menu-actions">
        <button type="button" class="menu-btn" id="btnResetSizes">Размеры виджетов как в теме</button>
      </div>

      <h4 class="menu-subhead">Палитра и поверхности</h4>
      ${paletteMode ? `
        ${renderSliderHtml(INK_SLIDER, t)}
        <span class="menu-field-label">Палитра оттенков</span>
        <div class="menu-colors">
          ${PALETTE_SLOTS.map((slot) => `
            <label class="menu-color"><input type="color" data-slot="${slot}" value="${safeColor(t.palette?.[slot])}"><span>${SLOT_LABELS[slot]}</span></label>
          `).join("")}
        </div>

        <span class="menu-field-label">Каким цветом окрашено</span>
        <div class="menu-tints">
          ${getTintTargets().map(({ id: target, label }) => `
            <div class="menu-tint">
              <span>${escapeHtml(label)}</span>
              <div class="menu-tint-dots" role="radiogroup" aria-label="${escapeHtml(label)}">
                ${PALETTE_SLOTS.map((s) => `
                  <button type="button" class="menu-tint-dot" role="radio" data-target="${target}" data-slot="${s}"
                    aria-checked="${tintSlot(t, target) === s}" aria-label="${SLOT_LABELS[s]}"
                    style="background: ${safeColor(t.palette?.[s])};"></button>
                `).join("")}
              </div>
            </div>
          `).join("")}
        </div>
      ` : ""}

      <span class="menu-field-label">Дополнительные цвета и статусы</span>
      <div class="menu-colors">
        ${PALETTE_FIELDS.filter(forMode).map((f) => `
          <label class="menu-color"><input type="color" data-field="${f.field}" data-kind="${f.kind}"
            value="${f.kind === "rgb" ? rgbToHex(t[f.field]) : safeColor(t[f.field])}"><span>${f.label}</span></label>
        `).join("")}
      </div>

      <h4 class="menu-subhead">Шрифты и анимации</h4>
      ${[...CHOICES, ...getLookOptions()].map((c) => `
        <div class="menu-field">
          <span class="menu-field-label">${c.label}</span>
          <div class="menu-pills" role="radiogroup" aria-label="${c.label}">
            ${c.options.map(([value, label]) => `
              <button type="button" class="menu-pill" role="radio" data-choice="${c.field}" data-value="${escapeHtml(JSON.stringify(value))}"
                aria-checked="${String(t[c.field] ?? "") === String(value)}">${label}</button>
            `).join("")}
          </div>
        </div>
      `).join("")}
      ${renderSliderHtml(MOTION_SLIDER, t)}
    </details>
  `;

  const strip = pane.querySelector(".menu-themes");
  if (strip) {
    strip.scrollLeft = prevScroll;
    if (opts.scrollToAdd) {
      pane.querySelector("#btnAddTheme")?.scrollIntoView({ behavior: "smooth", block: "nearest", inline: "end" });
    }
    strip.addEventListener("wheel", (e) => {
      if (Math.abs(e.deltaY) > Math.abs(e.deltaX) && strip.scrollWidth > strip.clientWidth) {
        strip.scrollLeft += e.deltaY;
        e.preventDefault();
      }
    }, { passive: false });
  }

  pane.querySelectorAll("[data-variant-widget]").forEach((select) => {
    select.addEventListener("change", () => runOnce(select, () => setWidgetVariant(t.id, select.dataset.variantWidget, select.value)));
  });

  pane.querySelectorAll("[data-preset]").forEach((card) => {
    const presetId = card.dataset.preset;
    const isBuiltin = card.dataset.builtin === "true";
    card.addEventListener("click", (e) => {
      if (e.target.closest(".menu-theme-rename")) return;
      closeThemeContextMenu();
      const before = getActiveTheme().id;
      if (before === presetId) return; // Keep DOM intact so dblclick always fires reliably.
      renamingThemeId = null;
      selectPreset(presetId);
      renderLook();
      showUndo(`Тема «${getActiveTheme().name}»`, () => {
        selectPreset(before);
        renderLook();
      });
    });
    card.addEventListener("keydown", (e) => {
      if (e.target.closest(".menu-theme-rename")) return;
      if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        card.click();
      } else if (e.key === "F2" && !isBuiltin) {
        e.preventDefault();
        startThemeRename(presetId);
      }
    });
    card.addEventListener("dblclick", (e) => {
      if (isBuiltin || e.target.closest(".menu-theme-rename")) return;
      e.preventDefault();
      startThemeRename(presetId);
    });
    card.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      openThemeContextMenu(presetId, e.clientX, e.clientY, card);
    });
  });

  pane.querySelectorAll(".menu-theme-rename").forEach((input) => {
    const presetId = input.dataset.renamePreset;
    let cancelled = false;
    let settled = false;
    const finish = (commit) => {
      if (settled) return;
      settled = true;
      renamingThemeId = null;
      if (commit && !cancelled) {
        renameCustomPreset(presetId, input.value);
      }
      renderLook();
    };
    input.addEventListener("unidtk-escape-cancel", () => { cancelled = true; });
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        e.stopPropagation();
        finish(true);
      } else if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        cancelled = true;
        finish(false);
      }
    });
    input.addEventListener("blur", () => finish(!cancelled));
  });

  pane.querySelector("#btnAddTheme")?.addEventListener("click", () => {
    closeThemeContextMenu();
    renamingThemeId = null;
    const { preset, previousId } = createBlankCustomPreset();
    renderLook({ scrollToAdd: true });
    showUndo(`Создана «${preset.name}»`, () => {
      deleteCustomPreset(preset.id);
      if (previousId) selectPreset(previousId);
      renderLook();
    });
  });

  pane.querySelectorAll("[data-accent]").forEach((btn) => {
    btn.addEventListener("click", () => {
      setLiveToken("accent", btn.dataset.accent);
      commitLiveChange();
      renderLook();
    });
  });

  pane.querySelector("#btnShuffle")?.addEventListener("click", () => {
    shuffleColors();
    renderLook();
    showUndo("Цвета перемешаны", () => {
      restorePreviousColors();
      renderLook();
    });
  });

  pane.querySelector("#lookFine").addEventListener("toggle", (e) => {
    fineOpen = e.currentTarget.open;
  });

  pane.querySelectorAll("[data-choice]").forEach((pill) => {
    pill.addEventListener("click", () => {
      setLiveToken(pill.dataset.choice, JSON.parse(pill.dataset.value));
      commitLiveChange();
      renderLook();
    });
  });

  pane.querySelectorAll("[data-slider]").forEach((input) => {
    const spec = ALL_SLIDERS.find((sl) => sl.field === input.dataset.slider);
    input.addEventListener("input", () => {
      const ui = parseFloat(input.value);
      const value = spec.fromUi ? spec.fromUi(ui) : ui;
      setLiveToken(spec.field, value);
      spec.also?.(value);
      pane.querySelector(`[data-out="${spec.field}"]`).textContent = spec.fmt(ui);
    });
    input.addEventListener("change", () => commitLiveChange());
  });

  pane.querySelectorAll("input[data-slot]").forEach((input) => {
    input.addEventListener("input", () => {
      setLiveToken("palette", { ...getActiveTheme().palette, [input.dataset.slot]: input.value });
    });
    input.addEventListener("change", () => {
      commitLiveChange();
      renderLook();
    });
  });

  pane.querySelectorAll(".menu-tint-dot").forEach((dot) => {
    dot.addEventListener("click", () => {
      setLiveToken("tintMap", { ...getActiveTheme().tintMap, [dot.dataset.target]: dot.dataset.slot });
      commitLiveChange();
      renderLook();
    });
  });

  pane.querySelectorAll("input[data-field]").forEach((input) => {
    input.addEventListener("input", () => {
      const value = input.dataset.kind === "rgb" ? hexToRgb(input.value) : input.value;
      if (value !== null) setLiveToken(input.dataset.field, value);
    });
    input.addEventListener("change", () => {
      commitLiveChange();
      renderLook();
    });
  });

  pane.querySelector("#btnResetSizes").addEventListener("click", () => {
    resetSizesToPreset();
    showToast("Размеры виджетов — как в теме");
  });
}

// ═══════════════════════════════════════════════════════════════════════════
// VPN
// ═══════════════════════════════════════════════════════════════════════════

async function renderVpn() {
  const pane = panel.querySelector("#pane-vpn");
  pane.innerHTML = `<div class="menu-empty">Загрузка…</div>`;

  let settings = null;
  let status = null;
  try {
    [settings, status] = await Promise.all([
      // The settings contract (frozen page: the first subscription only).
      invoke("settings_get", { module: "vpn" }).then((s) => ({
        subscription_url: s.values.subscriptions?.value?.[0] ?? "",
      })),
      invoke("vpn_status").catch(() => null),
    ]);
  } catch (err) {
    console.error("vpn settings error:", err);
  }

  const back = `
    <button type="button" class="menu-back" data-back>
      <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><polyline points="15 18 9 12 15 6"></polyline></svg>
      Стол
    </button>`;

  // Without the stored settings the form would show blanks, and saving it
  // would overwrite the real subscription and server with them.
  if (!settings) {
    pane.innerHTML = `${back}
      <div class="menu-empty menu-empty-error">
        Не удалось загрузить настройки VPN. Форма скрыта, чтобы не затереть сохранённую подписку.
        <button type="button" class="menu-btn" data-retry>Повторить</button>
      </div>`;
    pane.querySelector("[data-back]").addEventListener("click", () => showView("desk"));
    pane.querySelector("[data-back]").focus();
    pane.querySelector("[data-retry]").addEventListener("click", renderVpn);
    return;
  }

  const statusLabel = !status ? "Состояние неизвестно" : status.connected ? "Подключено" : "Отключено";
  const field = (id, label, value, placeholder, type = "text") => `
    <label class="menu-field">
      <span class="menu-field-label">${label}</span>
      <input type="${type}" class="menu-input" id="${id}" value="${escapeHtml(String(value ?? ""))}" placeholder="${placeholder}">
    </label>`;

  pane.innerHTML = `${back}
    <h3 class="menu-heading">VPN <span class="menu-status ${status?.connected ? "is-on" : ""}">${statusLabel}</span></h3>

    <form class="menu-form" id="vpnSubForm">
      ${field("vpnSubUrl", "Ссылка на подписку", settings.subscription_url || "", "https://…")}
      <button type="submit" class="menu-btn menu-btn-primary">Сохранить подписку</button>
    </form>

    <div class="menu-row">
      <span class="menu-row-text">
        <span class="menu-row-name">Подключаться при запуске</span>
        <span class="menu-row-sub">VPN включится сам, когда запустится UniDTK</span>
      </span>
      <label class="menu-switch">
        <input type="checkbox" id="vpnAutoConnect" ${status?.auto_connect ? "checked" : ""} aria-label="Подключаться при запуске">
        <span class="menu-slider" aria-hidden="true"></span>
      </label>
    </div>
  `;

  pane.querySelector("[data-back]").addEventListener("click", () => {
    showView("desk");
    panel.querySelector("#btnVpnSettings")?.focus();
  });
  // The view replaced the pane the focus was in; keep the keyboard in place.
  pane.querySelector("[data-back]").focus();

  const subForm = pane.querySelector("#vpnSubForm");
  subForm.addEventListener("submit", (e) => {
    e.preventDefault();
    runOnce(subForm.querySelector('[type="submit"]'), async () => {
      const url = pane.querySelector("#vpnSubUrl").value.trim();
      await invoke("settings_set", { module: "vpn", key: "subscriptions", value: url ? [url] : [] });
      showToast("Подписка сохранена, список серверов обновлён");
    });
  });

  pane.querySelector("#vpnAutoConnect").addEventListener("change", async (e) => {
    const toggle = e.target;
    try {
      await invoke("settings_set", { module: "vpn", key: "auto_connect", value: toggle.checked });
    } catch (err) {
      toggle.checked = !toggle.checked;
      showToast(`Автоподключение не сохранено: ${err?.message || err}`, { tone: "error" });
    }
  });
}
