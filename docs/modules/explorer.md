# The Explorer Module: From Win+E to a Native Overlay

This chapter explains the `explorer` module as it works on the native Rune desk. It follows one request from `Win+E` or a desk folder shortcut through the shell's widget contract into the virtualized list, then through the Rust command table to Win32 and the Shell. After reading it you can follow any Explorer action from a key press to the call that performs it.

The module follows the vertical-slice layout. The Rust half in `modules/explorer/rust/` does the Windows work; the native half in `modules/explorer/native/` owns the overlay state, tabs, rendering, and keyboard handling. The two halves meet only through named commands ([modules.vertical-slice](../reference/modules.md#r-modules.vertical-slice)).

## Files involved

| File | Role |
| :--- | :--- |
| [lib.rs](../../modules/explorer/native/lib.rs) | `unidtk-native-explorer`: the `Explorer` widget, its events, keyboard shortcuts, tabs, search, preview, clipboard, and file operations. |
| [model.rs](../../modules/explorer/native/model.rs) | Pure state (`Tab`, `Model`), natural sorting, path math, names, and byte formatting. |
| [view.rs](../../modules/explorer/native/view.rs) | Rune rendering: tab bar, toolbar, sidebar, `virtual_rows` list/grid/search, preview pane, status bar, and context menu. |
| [icons.rs](../../modules/explorer/native/icons.rs) | Inline stroke SVGs for the UI chrome plus the old WebView file/folder icon mapping (`icons/file-types/`, `icons/folders/`), tinted with theme ink tokens. |
| [commands.rs](../../modules/explorer/rust/commands.rs) | The module, its 49-command table, and the functions behind it: listing, drives, places, clipboard, operations, search, thumbnails. |
| [fs.rs](../../modules/explorer/rust/fs.rs), [files.rs](../../modules/explorer/rust/files.rs) | Directory listing; file info, shell open, create, rename, copy, delete. |
| [preview.rs](../../modules/explorer/rust/preview.rs) | Preview metadata and the cached `get_image_thumbnail` decoder. |
| [search.rs](../../modules/explorer/rust/search.rs), [clipboard.rs](../../modules/explorer/rust/clipboard.rs) | The search index; the Win32 clipboard formats. |
| [hashing.rs](../../modules/explorer/rust/hashing.rs), [archive.rs](../../modules/explorer/rust/archive.rs) | Hashes and ZIP archives. |
| [drives.rs](../../modules/explorer/rust/drives.rs), [registry.rs](../../modules/explorer/rust/registry.rs), [window.rs](../../modules/explorer/rust/window.rs) | Drive enumeration, the per-user file-manager verbs, and command-line path parsing. |
| [metadata.json](../../modules/explorer/metadata.json), [icon.svg](../../modules/explorer/icon.svg) | Module identity and icon, next to the module like every other native module. |
| [widget.rs](../../core/desktop/widget.rs), [shell.rs](../../core/desktop/shell.rs), [desk_cards.rs](../../core/desktop/desk_cards.rs) | The `overlay_only` widget type, `Widget::key`, `Act::open_canvas_overlay`, and shortcut routing. |
| [main.rs](../../core/kernel/main.rs), [ipc.rs](../../core/kernel/ipc.rs) | The `open_explorer` command and the `explorer-open` event. |

The legacy `modules/explorer/ui/` folder was retired in session 175; the module page and the installer no longer carry it.

---

## Step 1: How the explorer opens

The explorer is a full-canvas overlay on the native desk, not a window of its own. Nothing puts its id into the kernel: the shell learns that it mounts without a card from the widget contract.

- `unidtk_native_explorer::WIDGET` sets `overlay_only: true`, registers one kernel event (`explorer-open`), and has no resting `content()` ([modules/explorer/native/lib.rs](../../modules/explorer/native/lib.rs)). The shell's `sync` loop mounts every enabled `overlay_only` widget even though `desk.card(id)` is `None`, and keeps it in `widgets` so it receives its events ([core/desktop/shell.rs](../../core/desktop/shell.rs)).
- The host exposes `Host::widget::<T>` for `virtual_rows` builders that need live widget fields (such as the rename `TextEdit`) next to `Host::widget_view`.

Four entry points converge on the same `explorer-open` event:

1. **`Win+E`.** The backend's `hotkeys()` declares `Win+E` with `shows_desktop: true`; the kernel minimises windows and emits `explorer-open` with an empty path.
2. **The `open_explorer` command.** Desk folder shortcuts and the "Explorer" shortcut call `open_explorer { path }`; the kernel emits `explorer-open` with that path ([desk_cards.rs](../../core/desktop/desk_cards.rs)).
3. **The command line and the registry verbs.** The single-instance handler and `parse_open_arg` in [window.rs](../../modules/explorer/rust/window.rs) turn `open "%1"`, a drive path, or `/select,<file>` into the same event.
4. **Any caller of `open_explorer` over IPC.** The write command is served only on the UI door, as before.

When the event arrives and is not a reconnect snapshot, `Explorer::open_for_path` normalises the path, calls `act.open_canvas_overlay((1120.0, 680.0))` on first open, then restores the saved sort and tabs. On subsequent opens it switches to a matching tab or opens the requested folder.

The shell clamps the canvas overlay inside the desk with a 16 pt margin (`canvas_overlay_frame`) and opens it through the same single `surface::Morph` clip morph as every other surface (r[shell.one-morph](../reference/shell.md#r-shell.one-morph)). Launched from a desk folder shortcut, the shortcut's drawn rectangle and 13 pt radius are passed as the morph origin; Win+E uses the centred origin. `Widget::content` returns `None`; the overlay is drawn by `Widget::overlay`, and its context menu by `Widget::overlay_popup`. The tab bar has no title label: it starts directly with the tabs.

---

## Step 2: How a directory listing is produced

Every navigation runs the same chain:

1. `navigate(raw_path)` in [lib.rs](../../modules/explorer/native/lib.rs) normalises the input (`c` and `c:` become `C:\`), pushes it to the tab's history, clears the old selection and error, and bumps its navigation generation.
2. `scan_active` sends `scan_directory { path }` with a 20 s timeout through `Act::call_within`.
3. The kernel dispatches `scan_directory` from the command table, marked `read_ui(long, parallel)` so a slow disk never blocks the UI door or other widgets ([commands.rs](../../modules/explorer/rust/commands.rs)).
4. `fs::scan_directory_async` runs the blocking `std::fs::read_dir` on the async runtime's blocking pool.

Each `FileItem` carries `name`, `path`, extension, `is_dir`, `is_hidden`, size, formatted created/modified times, and raw timestamps for sorting. Hidden and system entries are kept; only `desktop.ini` is dropped. The reply is accepted only if the tab still has the same id and `nav_gen`, so a slow answer for a folder the user already left is dropped.

A failed scan stores the Rust message in `tab.error`; the center pane then shows the error with three buttons: retry, back, and This PC (#134).

---

## Step 3: Sorting

Sorting lives in [model.rs](../../modules/explorer/native/model.rs) (`natural_cmp`, `sort_items`) and is applied to each listing and when a column header is clicked:

- folders always come before files;
- names compare naturally, so `file2` sorts before `file10`;
- `size`, `modified` (raw timestamps), and `type` (extension) compare as their names say, with the natural name as the tie-breaker;
- clicking the active column flips the direction; a new column starts ascending for `name` and `type`.

The pair is saved through `explorer_sort_set` and restored at startup with `explorer_sort_get` from the module's own store slice in `unidtk.redb` (r[storage.redb-only](../reference/storage.md#r-storage.redb-only)).

---

## Step 4: Rendering a listing

[view.rs](../../modules/explorer/native/view.rs) draws the whole overlay with schema-v5 theme tokens (r[theme.tokens-only](../reference/desk.md#r-theme.tokens-only)): a tab bar, toolbar, sidebar, center pane, optional preview pane, and a status bar with item counts and selected bytes.

The overlay opens in Grid view like the old WebView default; the toolbar switches between list and grid:

- both modes use Rune's `virtual_rows`, so a folder with 10,000+ entries only builds the visible rows (#136);
- grid columns start at the old 104 pt minimum and stretch (`grid_cell_width`) to fill the whole center area, so no empty column is left on the right; grid rows are virtualized by row;
- list columns match the old WebView order and widths — Name (flexible), Size (96 pt, right aligned), Type (110 pt), Modified (148 pt) — aligned one-to-one with the sortable header;
- the selected row and hover use `bg_elevated.alpha(...)`, which is visible on Sea Glass since session 175 (#481).

File and folder icons follow the old `file-icons.js` tables: `file_icon_for` handles dotfiles, special names and extensions, and `folder_icon_for` recognises plain places, developer folders (`src`, `node_modules`, `.git`, `.cargo`, `.vscode`, build/assets) and named folders by name or path. Image files still do not decode full-size images in the UI. The Explorer sets a debounced `thumb_due` (35 ms) after scrolling or selecting, and `pump_visible_thumbs` requests `get_image_thumbnail { path, maxPx }` for visible items only, at most four in flight. Ready thumbnails are cached on disk and loaded through `View::image_file`; before a thumbnail is ready the item shows its file-type icon.

---

## Step 5: Tabs and history

`Tab` keeps `id`, `path`, `title`, `history`, `history_index`, `items`, `loading`, `error`, `nav_gen`, and `scroll_y`. `::MY_PC::` is the This PC tab.

- **Restore.** `explorer_tabs_get` returns the saved `(path, title)` pairs; if none exist, one This PC tab opens. Restoring sets `tabs_restored` before any save can run.
- **Save.** `save_tabs` runs after add, switch, close, and navigation, sending `explorer_tabs_set` and ignoring the call before restore has finished.
- **Close.** Closing the last tab opens This PC; closing the active tab activates the tab that takes its index.
- **Back, forward, up.** `go_back`, `go_forward`, and `go_up` move through the tab's history; at a drive root, up goes to This PC.

Keys: `Alt+Left`, `Alt+Right`, `Alt+Up`, `Backspace`, `Ctrl+T` (new tab), `Ctrl+W` (close tab).

---

## Step 6: Search

Search has two halves: the Rust `SearchEngine` in [search.rs](../../modules/explorer/rust/search.rs) and the overlay's search state.

- Typing two or more characters in the search box schedules `execute_search` after a 280 ms debounce. A shorter query clears the index and closes the results.
- On the first query for the current folder, the overlay sends `build_search_index { root }` (`long`); the Rust side walks the folder to 4 levels and 20,000 entries without following junctions.
- `search_files { query }` compares lowercase names with the same scoring rules as before (exact, prefix, contains, path contains, letters in order), sorts by score, cuts to 100, and checks that each hit still exists.
- A sequence number lets only the newest query draw. Results are rendered with `virtual_rows`, and clicking a hit opens its folder and selects the file.
- Closing search or closing the overlay clears the in-memory index with `clear_search_index`.

---

## Step 7: Selection, preview, and hashing

`click_item` handles plain, Ctrl, and Shift clicks. Shift selects a range from the anchor in sorted order; Ctrl+A selects all. The pointer handler reads the real Ctrl/Shift state through `GetKeyState`, so physical and inspector clicks behave the same.

The preview pane (shown when toggled on and the overlay is at least 720 pt wide) follows the selection:

- one image shows its cached thumbnail; other files show a type icon;
- metadata lists type, size, created and modified times, and the hidden attribute;
- text files request `get_text_preview { path, maxBytes: 16384 }` and show the first 1200 characters;
- several selected items show the count and total size;
- files have MD5 and SHA-256 buttons calling `hash_file_md5` / `hash_file_sha256` (`long, parallel`) with a 60 s timeout; a result can be clicked to copy it.

The status bar shows `N objects`, and with a selection `selected: N (bytes)`, while the right side shows the current path or a busy label.

---

## Step 8: Opening files, folders, and terminals

Double-click or `Enter` opens the focused item: a folder navigates, and a file calls `open_path_default`, which uses `ShellExecuteW` with the `open` verb. A failure becomes an error toast.

When the shell asks for a file or folder picker (`Widget::can_pick_files` / `Widget::start_file_pick`), the Explorer opens the same canvas overlay in picker mode with a bottom bar (`explorer-picker-bar`, `hit:exp-pick-confirm`, `hit:exp-pick-cancel`). A single click selects; double-click or `Enter` confirms a file, a folder picker can confirm a selected folder or the current folder, and non-folder rows are dimmed. Escape, outside press and the close button cancel, and the result returns through `Act::complete_file_pick`. Opening a file path selects and scrolls that file into view (`pending_reveal_file`).

`open_terminal` opens the folder of the item (or the current folder) with Windows Terminal `wt -d`, then PowerShell, then `cmd /K`:

- PowerShell receives the folder through the environment variable `UNIDTK_TERM_DIR` instead of interpolating it into a command string (#135);
- `cmd /K` relies on `current_dir` and passes no shell metacharacter path on the command line (#175).

---

## Step 9: Clipboard and file operations

The overlay keeps its own clipboard (`paths`, `cut`) and also publishes paths to the Windows clipboard through `copy_to_clipboard`:

- **Copy / Cut.** `Ctrl+C` and `Ctrl+X` set the local clipboard and publish `CF_HDROP`; the Windows clipboard receives every selected path.
- **Paste.** `Ctrl+V` pastes the local clipboard if present, otherwise `paste_from_clipboard`; a cut calls `rename_path`, a copy calls `copy_path`, and copies onto an existing name get a `- Copy` suffix or a numbered variant from `unique_copy_name`.
- **Delete.** `Delete` calls `delete_to_recycle_bin` (`long`) for each selected path, using `SHFileOperationW` with `FOO_ALLOWUNDO` and silence; the operation is logged/toasted on failure.
- **Rename.** `F2` switches to the list view and makes the name editable in place; Enter commits, Escape cancels. The Rust side refuses `..` components and invalid file names (#194).
- **New folder / New file.** The context menu asks for `Новая папка` / `Новый файл` through `next_free_name`, calls `create_directory` / `create_empty_file`, then starts inline rename. `create_directory` now fails when the path already exists, so the numbered loop works.
- **Archives.** "Сжать в ZIP" calls `create_zip_archive`; for a ZIP target "Распаковать сюда" calls `extract_archive`. `extract_single` now refuses escaping entries through `enclosed_name` plus a destination prefix check and enforces the 4 GiB budget, removing partial files (#177).

---

## Step 10: Context menu and keyboard

`overlay_popup` draws the context menu through the shell's local popup morph: it opens from the clicked point/row patch, keeps its target frame while async or closing state uses a snapshot, and folds back on Escape, outside click, navigation or an action. A right click on an item selects it and targets it; a right click on empty space targets the current folder. The menu carries the old `cm-*` action icons.

- Item menu: Open, Open terminal, Rename, Copy, Cut, Copy path, Compress to ZIP / Extract here, Delete to Recycle Bin.
- Empty-space menu: New folder, New file, Paste, Open terminal here, Refresh.

`Widget::key` receives unhandled keys while the Explorer is the open surface (r[shell.widget-contract](../reference/shell.md#r-shell.widget-contract)):

| Key | Action |
| :--- | :--- |
| `Ctrl+C / X / V` | Copy, cut, paste |
| `Ctrl+A` | Select all |
| `Ctrl+T / Ctrl+W` | New tab / close tab |
| `Ctrl+L` | Edit the address bar |
| `Ctrl+F` | Focus search |
| `F2 / F5` | Rename / refresh |
| `Delete` | Move selection to the Recycle Bin |
| `Alt+Left / Right / Up` | Back / forward / up |
| `Backspace` | Up |
| arrows, `Home`, `End`, `PageUp`, `PageDown` | Move selection (grid uses the column count) |
| `Enter` | Open the focused item |

Escape first closes the context menu, then cancels rename, then leaves address editing, then clears search; if none of those is open, the shell closes the overlay. A press outside closes the context menu first, otherwise the shell closes the overlay.

---

## Step 11: Thumbnails and the cache

`get_image_thumbnail` in [preview.rs](../../modules/explorer/rust/preview.rs) is a `read_ui(long, parallel)` command:

- rejects files over 50 MiB and clamps the requested side to `32..=512` px;
- decodes through the `image` crate under a global gate of at most four concurrent decodes;
- keys the cache by path, size, modification time, and requested side (SHA-256 prefix), stored as PNG in `%LOCALAPPDATA%\UniDTK\cache\explorer-thumbs\` (r[install.data-in-localappdata](../reference/install.md#r-install.data-in-localappdata));
- writes through a temporary file and an atomic rename, then prunes the cache to about 512 entries (oldest dropped down to 384).

---

## Step 12: The command table, contract, and lifecycle

**The commands.** The module declares 49 commands in [commands.rs](../../modules/explorer/rust/commands.rs) (`unidtk_api::module_commands!`). Reads that touch the disk or files are marked `long` and/or `parallel` (`scan_directory`, `scan_directory_full`, `get_drives`, `get_folder_size`, hashes, archives, `get_text_preview`, `get_image_thumbnail`, `copy_path`, `delete_to_recycle_bin`, `build_search_index`). `read_only` socket commands stay limited to `explorer_sort_get`; drives, user places, open tabs, file contents, and mutations stay on the authenticated UI door (r[ipc.socket-read-only](../reference/ipc.md#r-ipc.socket-read-only)).

**The contract.** The Rust crate depends on `unidtk-api` only (no Tauri, no kernel). The native crate `unidtk-native-explorer` depends on `unidtk-shell` and `rune` only (r[modules.contract-only](../reference/modules.md#r-modules.contract-only), r[modules.no-module-to-module](../reference/modules.md#r-modules.no-module-to-module)). `toolchain/build.rs` checks that the native crate is declared in `toolchain/Cargo.toml` and registered in `core/desktop/main.rs`.

**Lifecycle.** `init` captures the module store even when the module is disabled; the search engine stays empty when disabled. `shutdown` returns immediately. On reconnect (`on_connected`) an open overlay refreshes its current folder; `overlay_closed` clears transient state and the search index (r[modules.lifecycle](../reference/modules.md#r-modules.lifecycle)).

---

## How it fails

| Operation | Where the failure goes |
| :--- | :--- |
| Listing a folder | The center pane shows the Rust error with Retry, Back, and This PC buttons (#134). |
| One entry's metadata | The entry is dropped silently by the Rust listing. |
| Drives | Raw drive letters are seeded immediately; the full capacity scan fills in labels and bars when it answers (`long`). |
| Thumbnail | Marked `Failed`; the item keeps its type icon. |
| Search | An error toast; previous results stay until the next query. |
| Rename, paste, new folder/file | Error toast with the Rust message. |
| Hash | Error toast; the busy label resets. |
| Open file / terminal | Error toast. |
| ZIP extract | Error toast; escaping entries and over-budget files are refused and partial files removed. |

---

## Known gaps

- No drag and drop between Explorer and other windows.
- Portable-device commands are stubs returning empty lists ([portable.rs](../../modules/explorer/rust/portable.rs)).
- `uninstall_as_default_file_manager` still has no caller.
- `create_archive` packs a folder as one empty directory entry rather than walking its contents.
- No multi-window Explorer; one overlay and its tabs.
