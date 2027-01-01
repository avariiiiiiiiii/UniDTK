# Open Issues Against the Rune Host

This page classifies every open GitHub issue (a snapshot of 413 tickets taken 2026-11-28) against the
`rune-transition` branch, and records a read-only audit of `core/desktop/` and `modules/*/native/`.
It answers one question per ticket: is it still true now that the desk is drawn by Rune, or did the
WebView2 port replace the mechanism it describes? Each classification names the source file and line
that proves it; nothing here rests on the wording of an issue.

The audit is a working register, like [audit-2026-11-09](audit-2026-11-09.md). That older register is
the list of problems found before the migration; this one is what survives it.

## Method

Three area scans (issues grouped by label) verified every ticket against the source, and one scan
read `core/desktop/` and `modules/*/native/` for a class of its own: the window region. A ticket is
put in exactly one bucket:

1. **Obsolete** — the mechanism it names exists only in the retired WebView2 page (whose `core/ui/` and `modules/*/ui/` web folders were deleted in sessions 162/175) or in
   CDP/Tauri, and the native path does not have it.
2. **Carried over** — the same defect is reproducible in `core/desktop/` or `modules/*/native/`,
   with the exact file and line.
3. **Fixed** — sessions 137–154 removed it; the proof is in the current source.
4. **Open in a Rust backend** — `modules/*/rust/` or `core/kernel/`, reached through both hosts.

Note: this register is the 2026-11-28 snapshot taken before the native ports of Telegram, Micrographics and Explorer were finished. Since session 175 all seven modules have a native Rune half (`modules/explorer/native` was the last), the WebView2 `ui/` folders of `telegram` and `explorer` were deleted, and the remaining visual and Explorer/CLI tickets were closed in sessions 175. The ticket lines below stay as the audit record of that snapshot. The tree was renamed afterwards (`core/desktop` -> `core/ui`, `modules/*/native` -> `modules/*/ui`, `unidtk-shell` -> `unidtk-ui`, `unidtk-desktop.exe` -> `unidtk-ui.exe`, `unidtk-native-<id>` -> `unidtk-ui-<id>`): path mentions keep the snapshot's names, and links were retargeted to the renamed files.

## styles, core-ui, clock, glyph-bar, vpn, mp3-player (163)

| Bucket | Count |
| :--- | ---: |
| Obsolete (WebView2/CSS mechanics) | 44 |
| Carried over into native Rune | 24 |
| Fixed in sessions 137–154 | 15 |
| Open in a Rust backend | 80 |

Carried over, with proof:

- Clock: `#318` fixed sample statistics ([faces.rs](../../modules/clock/ui/faces.rs)),
  `#319` ru-RU date and 24 h only, `#323` the `CMF BY NOTHING` literal, `#488`/`#516` `#333`
  digits, `#527` white glow on a light preset.
- Glyph bar: `#311` optimistic volume not rolled back, `#315` no 10 % click step, `#316`
  compiled-in segments and sizes, `#497` 6–10 px hit squares, `#529` literal red LED.
- VPN: `#282` check-all connects to the fastest, `#493` picker has no focus cue, `#522` 34×20 hit
  area, `#523` off-track alpha 0.22.
- MP3 player: `#199` sync reason not visible, `#217` no seek control, `#219` no cancel,
  `#220` re-analysis without confirmation, `#221` delete without Undo, `#223` a stale error stays
  set, `#232` no library/cookies/device/mpv controls, `#241` play toggles before the answer,
  `#253` synthetic arcs with the visualizer off, `#483` fixed popup rectangles.
- Core UI: `#394` a new toast discards the previous Undo, `#395` hardcoded shortcut table,
  `#396` default sizes disagree in three places, `#397` identical "Настроить…" accessible names,
  `#398` failures logged at INFO, `#401` eight unlabelled tint dots, `#402` four desk icons against
  nine menu icons, `#404` metadata omits contract keys, `#405` literal toast milliseconds,
  `#406` fixed font lists and eight palette slots.

Non-area tickets: `#17` (the migration itself) is in progress; `#18` (leave Cargo for Blaze) is out
of scope by [plan-rune-host](../history/plan-rune-host.md); `#536` and `#537` are open on the WebView2 side.

## kernel, cli, installer, docs (111)

| Bucket | Count |
| :--- | ---: |
| Obsolete (Web/CDP/Tauri only) | 13 (+2 partial) |
| Fixed in sessions 137–154 | 12 (+2 partial) |
| Still open | 86 |

Obsolete: `#328`, `#329`, `#332`, `#342`, `#349`, `#351`, `#355`, `#407`, `#447`, `#459`, `#460`,
`#469`, `#470` (`#372` and `#380` partly).

Still open, high severity: `#333` (`vpn_list_servers` is read-only and can fetch),
`#365` (the socket serves Telegram chats, tracks, drives, the journal, the location),
`#364` (`weather_current` reports the observed location). Security types among the open:
`#366`, `#367`, `#368`, `#369`, `#384`, `#385`, `#386`, `#387`, `#431`, `#454`, `#466`, `#467`,
`#468`.

## telegram, explorer, micrographics (137)

| Bucket | Count |
| :--- | ---: |
| Frozen until the port (pure `ui/`) | 61 |
| Fixed in sessions 137–154 | 75 |
| Open in a Rust backend | 1 |

Fixed: `#100` (`telegram_set_archived` left the socket door). Telegram's backend still carries the
high-severity `#21`, `#22`, `#24`, `#32`; Explorer carries `#135`, `#157`, `#175`, `#176`, `#177`,
`#194`; Micrographics carries `#303` and `#304`.

## The code audit: the window region clips painting

`HIT_KEYS` (`core/desktop/host.rs`) builds the window region from `card:`, `widget:` and `hit:`
elements, and `SetWindowRgn` both decides the pointer and clips what the window paints. An element
outside that union is not drawn. This is the root of a whole class:

- **P0** `debug-line` (removed this session): a row with no key, clipped.
- **P0** `desk-hint`: shown when no card is on the desk, so it had no region at all and was cut.
- **P0** `arrange-grid`: a full-canvas dot layer with no key, invisible between cards.
- **P0** `menu-button-inert`: no key, cut above the arrange bar.
- **P0** the VPN server menu grew upward out of the card body's scroll viewport and lost its top.
- **P0** a leaving element left the region on the removal commit, clipping its exit transition.
- **P1** the desktop root had no `hover_motion_within`, so `.hover(...)` ignored the motion tokens.
- **P1** text fields without `.grow(1.0)`/`.shrink()` overflowed their wells.
- **P1** theme sliders previewed only on release.
- **P2** contrast and hard-coded colours in rename fields and clock faces; `#514` fixed font sizes.
- **P3** module names hard-coded in `core/desktop` (`theme_record.rs`, `desk_cards.rs`).

The first six were fixed in session 154 (see [sessions](../sessions.md)).
