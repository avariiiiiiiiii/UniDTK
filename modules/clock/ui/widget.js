import { notifyGeometryChanged } from '../../unidtk-core.js';
import { getActiveTheme } from '../../theme.js';
import { getVariantWidgets, getWidgetVariant, setWidgetVariant } from '../../widget-variants.js';
import { renderGooeyClock, updateGooeyClock } from './gooey.js';

// gooey.css is loaded via a <link> in core/ui/index.html (stage 3 split);
// the old runtime injection here was removed to keep one canonical load path.

function renderClock(card, widgetId) {
  card.classList.add("clock-widget");
  card.classList.add("no-header");
  const version = getWidgetVariant("clock", widgetId) || "digital";

  const container = document.createElement("div");
  container.className = "clock-container";
  container.dataset.version = version;
  
  // Add switcher
  const switcher = document.createElement("div");
  switcher.className = "version-switcher";
  switcher.setAttribute("aria-label", "Сменить стиль");
  switcher.innerHTML = `
    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
      <path d="M21.5 2v6h-6M2.5 22v-6h6M2 12c0-4.4 3.6-8 8-8 2.2 0 4.2.9 5.7 2.3L21.5 8M22 12c0 4.4-3.6 8-8 8-2.2 0-4.2-.9-5.7-2.3L2.5 16" />
    </svg>
  `;
  switcher.addEventListener("click", (e) => {
    e.stopPropagation();
    const versions = getVariantWidgets().find((widget) => widget.id === "clock")?.options.map((option) => option.id) || ["digital"];
    const curIdx = versions.indexOf(container.dataset.version);
    const nextIdx = (curIdx + 1) % versions.length;
    const nextVer = versions[nextIdx];
    
    setWidgetVariant(getActiveTheme().id, "clock", nextVer);
  });

  card.appendChild(switcher);
  card.appendChild(container);
  
  updateClockFace(container, version);
}

function updateClockFace(container, version) {
  container.innerHTML = "";
  container.classList.toggle("grid-second", version === "grid-second");
  container.classList.toggle("gooey-clock-container", version === "gooey");
  if (version === "digital") {
    container.innerHTML = `<div class="clock-digital">00:00</div>`;
  } else if (version === "gooey") {
    renderGooeyClock(container);
  } else if (version === "digital-stacked") {
    container.innerHTML = `
      <div class="clock-digital-stacked">
        <div class="hour">00</div>
        <div class="min">00</div>
      </div>
    `;
  } else if (version === "analogue") {
    container.innerHTML = `
      <div class="clock-analogue">
        <div class="clock-center"></div>
        <div class="hand hour"></div>
        <div class="hand minute"></div>
        <div class="hand second"></div>
      </div>
    `;
  } else if (version === "minimal-lines") {
    container.innerHTML = `
      <div class="clock-analogue" style="border: none;">
        <div class="hand hour" style="width: 6px; height: 25%; background: rgb(var(--fg-rgb));"></div>
        <div class="hand minute" style="width: 6px; height: 40%; background: rgb(var(--fg-rgb));"></div>
      </div>
    `;
  } else if (version === "grid-second") {
    container.innerHTML = `
      <div class="clock-digital" style="font-size: 2.5rem;">00:00</div>
      <div class="clock-analogue" style="position: absolute; border: 2px dashed rgba(var(--bg-elev-rgb), 0.1); width: 140px; height: 140px;">
        <div class="hand second" style="width: 4px; height: 8px; background: rgb(var(--fg-rgb)); bottom: 95%;"></div>
      </div>
    `;
  } else if (version === "digital-vertical") {
    container.innerHTML = `
      <div class="clock-digital-vertical">
        <div class="hour">00</div>
        <div class="min">00</div>
        <div class="sec">00</div>
      </div>
    `;
  } else if (version === "analogue-bezel") {
    container.innerHTML = `
      <div class="clock-analogue bezel-style">
        <div class="clock-center"></div>
        <div class="hand hour"></div>
        <div class="hand minute"></div>
        <div class="hand second"></div>
      </div>
    `;
  } else if (version === "analogue-cmf") {
    container.innerHTML = `
      <div class="clock-analogue cmf-style">
        <div class="clock-center"></div>
        <div class="hand hour"></div>
        <div class="hand minute"></div>
        <div class="hand second"></div>
      </div>
    `;
  } else if (version === "rings") {
    container.innerHTML = `
      <div class="clock-rings">
        <div class="ring outer"></div>
        <div class="ring inner"></div>
        <div class="time-display">00:00</div>
      </div>
    `;
  }
  updateClockTime();
}

function startClockInterval() {
  if (window.clockInterval) clearInterval(window.clockInterval);
  window.clockInterval = setInterval(() => {
    if (document.hidden) return;
    updateClockTime();
  }, 1000);
  updateClockTime();
}

function updateClockTime() {
  const now = new Date();
  const h = now.getHours();
  const m = now.getMinutes();
  const s = now.getSeconds();
  const timeStr = `${h.toString().padStart(2, '0')}:${m.toString().padStart(2, '0')}`;
  const dateStr = now.toLocaleDateString("ru-RU", {
    weekday: "short",
    day: "2-digit",
    month: "short",
  }).replaceAll(".", "");

  document.querySelectorAll('.gooey-clock-face').forEach(face => {
    updateGooeyClock(face, now);
  });

  // Digital
  document.querySelectorAll(".clock-digital").forEach(el => {
    el.textContent = timeStr;
  });

  document.querySelectorAll(".clock-digital-stacked").forEach(el => {
    el.querySelector(".hour").textContent = h.toString().padStart(2, '0');
    el.querySelector(".min").textContent = m.toString().padStart(2, '0');
  });

  document.querySelectorAll(".clock-digital-vertical").forEach(el => {
    el.querySelector(".hour").textContent = h.toString().padStart(2, '0');
    el.querySelector(".min").textContent = m.toString().padStart(2, '0');
    el.querySelector(".sec").textContent = s.toString().padStart(2, '0');
  });

  document.querySelectorAll(".clock-rings").forEach(el => {
    const outer = el.querySelector(".ring.outer");
    const inner = el.querySelector(".ring.inner");
    const display = el.querySelector(".time-display");
    if (outer) outer.style.transform = `rotate(${m * 6}deg)`;
    if (inner) inner.style.transform = `rotate(${s * 6}deg)`;
    if (display) display.textContent = timeStr;
  });

  document.querySelectorAll(".grid-second").forEach(el => {
    const secondHand = el.querySelector(".hand.second");
    if (secondHand) secondHand.style.transform = `translateX(-50%) rotate(${s * 6}deg)`;
  });

  // Analogue
  const hDeg = (h % 12) * 30 + m * 0.5;
  const mDeg = m * 6;
  const sDeg = s * 6;

  document.querySelectorAll(".clock-analogue").forEach(el => {
    const hourHand = el.querySelector(".hand.hour");
    const minuteHand = el.querySelector(".hand.minute");
    const secondHand = el.querySelector(".hand.second");
    if (hourHand) hourHand.style.transform = `translateX(-50%) rotate(${hDeg}deg)`;
    if (minuteHand) minuteHand.style.transform = `translateX(-50%) rotate(${mDeg}deg)`;
    if (secondHand) secondHand.style.transform = `translateX(-50%) rotate(${sDeg}deg)`;
  });
}

// --- Expand / Collapse with Dashboard/Folder ---

async function renderClockDashboard(body, widgetId) {
  const version = getWidgetVariant("clock", widgetId) || "digital";
  const now = new Date();
  const days = ["В", "П", "В", "С", "Ч", "П", "С"];
  const currentDay = now.getDate();
  const currentMonth = now.getMonth();
  const currentYear = now.getFullYear();

  const firstDay = new Date(currentYear, currentMonth, 1).getDay();
  const lastDate = new Date(currentYear, currentMonth + 1, 0).getDate();

  let calendarHtml = `
    <div class="dash-calendar">
      <div class="cal-header">${now.toLocaleString('default', { month: 'long' })}</div>
      <div class="cal-grid">
        ${days.map(d => `<div class="cal-day-name">${d}</div>`).join("")}
        ${Array(firstDay).fill("").map(() => `<div></div>`).join("")}
        ${Array(lastDate).fill(0).map((_, i) => `
          <div class="cal-date ${i + 1 === currentDay ? 'today' : ''}">${i + 1}</div>
        `).join("")}
      </div>
    </div>
  `;

  const isOnline = navigator.onLine;

  body.innerHTML = `
    <div class="clock-dash-layout">
      <div class="dash-left">
        <div class="clock-container dash-clock" data-version="${version}"></div>
      </div>
      <div class="dash-right">
        ${calendarHtml}
        <div class="dash-internet">
          <div class="net-icon ${isOnline ? 'online' : 'offline'}">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M5 12.55a11 11 0 0 1 14.08 0" /><path d="M1.42 9a16 16 0 0 1 21.16 0" /><path d="M8.53 16.11a6 6 0 0 1 6.95 0" /><line x1="12" y1="20" x2="12.01" y2="20" />
            </svg>
          </div>
          <div class="net-status">${isOnline ? 'В сети' : 'Нет сети'}</div>
        </div>
      </div>
    </div>
  `;

  const container = body.querySelector(".dash-clock");
  updateClockFace(container, version);
}

function refreshClockVariants(event) {
  if (event?.detail?.themeId && event.detail.themeId !== getActiveTheme().id) return;
  if (event?.type === "unidtk-widget-variants-changed" && event.detail?.widgetId && event.detail.widgetId !== "clock") return;
  let changed = false;
  document.querySelectorAll(".clock-widget").forEach((card) => {
    const version = getWidgetVariant("clock", card.dataset.id) || "digital";
    card.querySelectorAll(".clock-container").forEach((container) => {
      if (container.dataset.version === version) return;
      container.dataset.version = version;
      updateClockFace(container, version);
      changed = true;
    });
  });
  if (changed) notifyGeometryChanged("dock-content");
}

window.addEventListener("unidtk-theme-changed", refreshClockVariants);
window.addEventListener("unidtk-widget-variants-changed", refreshClockVariants);

// The parts of a face that are drawn, one by one. Gooey's date and SVG have
// different dashboard sizes, and grid-second has two independently laid-out
// faces, so each needs its own endpoints.
function clockFaces(container) {
  const gooey = container?.querySelector(":scope > .gooey-clock-face");
  return Array.from((gooey || container)?.children || []);
}

/**
 * The faces that fly when the card opens into the dashboard: each face of the dock
 * clock to the matching face of the dashboard clock. The clock is one object drawn
 * at two sizes, so the faces scale on each axis (`free`) instead of keeping an
 * aspect ratio. Call it BEFORE the dashboard is rendered into the body: rendering
 * it moves the dock clock, and the faces are frozen where the user sees them now.
 * The dashboard is looked up again when the flight starts, once it exists.
 */
function clockSharedElements(card, body) {
  const source = Array.from(card.children).find((child) =>
    child.classList.contains("clock-container") && !child.classList.contains("dash-clock"));
  const sourceFaces = clockFaces(source);
  if (!source || !sourceFaces.length) return [];
  const dashboard = () => body?.querySelector(".dash-clock");
  return sourceFaces.map((face, index) => ({
    source: face,
    target: () => clockFaces(dashboard())[index] ?? null,
    scale: "free",
    context: source,
    hide: [source, dashboard],
  }));
}

export { renderClock, updateClockFace, updateClockTime, startClockInterval, renderClockDashboard, clockSharedElements };
