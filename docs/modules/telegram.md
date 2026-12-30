# Telegram: The TDLib Client, Forum Topics, and Communities

The current client is a native Rune panel backed by a lazy TDLib worker. The loader and proxy notes below date to the November 2026 design review. The routing, interaction and verification sections describe the 13 December working tree; they are not a claim about the installed release.

## What you will understand by the end

- How TDLib is loaded at runtime, and what the four functions of its JSON interface do.
- Why one receiver thread routes every reply and every update.
- How a group becomes a forum, and how a community becomes a list of subchats.
- How manual SOCKS5/HTTP proxy configuration and stuck-connection healing work.
- How the two-pane widget preserves the reading position, draft and selected conversation.

## Files involved

| File | Role |
| :--- | :--- |
| [modules/telegram/rust/telegram.rs](../../modules/telegram/rust/telegram.rs) | TDLib, worker state, forum pages, linked chats and history. |
| [modules/telegram/rust/interaction.rs](../../modules/telegram/rust/interaction.rs) | Scoped receipt, permissions, retry and public-link operations. |
| [modules/telegram/native/lib.rs](../../modules/telegram/native/lib.rs) | Navigation, state transitions and requests to the worker. |
| [modules/telegram/native/model.rs](../../modules/telegram/native/model.rs) | Conversation identity, draft scope, history, topic list and cursor. |
| [modules/telegram/native/view.rs](../../modules/telegram/native/view.rs) | The dock strip, two-pane Rune surface, selection and actions. |
| [modules/telegram/native/visual_tests.rs](../../modules/telegram/native/visual_tests.rs) | Real Rune layout, synthetic interaction and optional GPU capture. |
| [core/api/src/paths.rs](../../core/api/src/paths.rs) | Locations of the data directory and the TDLib folder. |

Native binaries sit in the repository's `opt/` folder. [toolchain/build.rs](../../toolchain/build.rs) copies them next to the built executable: the `copy_native_binaries` function scans `opt/tdlib-native/win32-x64`, `opt/onnxruntime`, and `opt/singbox` for `*.dll` and `*.exe` files. The TDLib folder contains `tdjson.dll`, `libssl-3-x64.dll`, `libcrypto-3-x64.dll`, and `z.dll`, loaded lazily inside `unidtk-tg-worker.exe`.

For current VPN engine packaging, see [the VPN chapter](vpn.md). Telegram does not select or install a VPN engine.

---

## Step 1: Loading TDLib at runtime

TDLib is the official Telegram client library. The module uses its JSON interface, which needs four functions: create a client, send a request, receive an update or reply, and destroy the client.

The module does not link `tdjson.dll` at build time. It loads it when it first needs it, with `LoadLibraryExW`, and fetches each function with `GetProcAddress`:

```rust
let library = unsafe {
    LoadLibraryExW(PCWSTR(path_w.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH)
}
// ...
let create_fn: TdCreate = load_symbol(library, b"td_json_client_create\0")?;
let send_fn: TdSend     = load_symbol(library, b"td_json_client_send\0")?;
let receive_fn: TdReceive = load_symbol(library, b"td_json_client_receive\0")?;
let destroy_fn: TdDestroy = load_symbol(library, b"td_json_client_destroy\0")?;
```

`LOAD_WITH_ALTERED_SEARCH_PATH` makes Windows resolve the DLL's own dependencies (OpenSSL and zlib) from its own folder. The comment in the code says the application's current folder is not reliable, because Tauri can change the search path.

If the load fails, the time is recorded in `last_td_load_failure`. For the next 20 seconds, `ensure_started` does not try again (`TD_LOAD_FAILURE_COOLDOWN`). Without this cooldown, a status poll every 750 ms would load the DLL over and over.

### 1.1 Where the DLL is found

`bundled_tdjson_path` returns the first existing file from this list:

1. `tdjson.dll` in the working directory, under the `opt/tdlib-native/win32-x64` layout and an older `backend/opt` layout,
2. `tdjson.dll` next to the executable, and a path under the older `app-tauri/backend/opt` layout,
3. `opt/tdlib-native/win32-x64/tdjson.dll` in the source tree, found through `CARGO_MANIFEST_DIR`.

The `TDJSON_PATH` environment variable or the `tdjson_path` setting overrides the search.

### 1.2 Credentials

`ensure_started` needs an API ID and an API hash. It reads `TELEGRAM_API_ID` and `TELEGRAM_API_HASH` from the environment first, then the saved configuration. The module ships default values (`DEFAULT_TELEGRAM_API_ID` and `DEFAULT_TELEGRAM_API_HASH`, at the top of `telegram.rs`). If the ID does not parse or the hash is empty, the module enters the `mock` mode with the hint `Enter Telegram API ID, API hash and tdjson.dll path.`

### 1.3 Data on disk

Each TDLib account has its own database folder under the data directory: `%LOCALAPPDATA%\UniDTK\tdlib` for the default account, and `tdlib\accounts\<id>` for others (`tdlib_account_dir`). The configuration is `%LOCALAPPDATA%\UniDTK\telegram_config.json` (`telegram_config_path`).

---

## Step 2: The receiver thread

TDLib works asynchronously. A request goes in, and its reply comes out later, mixed with every update Telegram sends. The module handles this with one thread that owns all reads.

### 2.1 Starting the thread

`ensure_started` creates the `TdJson` client, sets the log level, and starts the thread:

```rust
let verbosity: i64 = std::env::var("UNIDTK_TD_LOG_LEVEL")
    .ok()
    .and_then(|value| value.trim().parse().ok())
    .unwrap_or(2);
let _ = td.send(&json!({"@type": "setLogVerbosityLevel", "new_verbosity_level": verbosity}).to_string());
g.receiver_handle = Some(std::thread::spawn(move || {
    receiver_loop(td_thread, inner_thread, pending, shutdown);
}));
g.send(json!({"@type": "getAuthorizationState"}))?;
```

The default verbosity is 2, which keeps TDLib to warnings and errors, because the app's own log is the main record. `UNIDTK_TD_LOG_LEVEL` raises it when TDLib itself needs debugging.

### 2.2 The loop

```rust
while !shutdown.load(Ordering::SeqCst) {
    let text = match td.receive(0.5) { Ok(Some(t)) => t, Ok(None) => continue, Err(_) => break };
    let value: Value = serde_json::from_str(&text)?;
    if let Some(extra) = value.get("@extra").and_then(...) {
        if let Some(tx) = pending.lock().unwrap().remove(&extra) {
            let _ = tx.send(value);
            continue;
        }
    }
    locked.handle_update(value);
}
```

`receive(0.5)` waits up to half a second for the next message, so the loop checks the shutdown flag twice per second. Every message is routed in one of two ways:

- If it carries an `@extra` number that matches a request in the `pending` map, it is a reply. It goes to the waiting caller through a channel.
- Anything else is an update, and it is handed to `TelegramInner::handle_update`.

### 2.3 Making a request

`td_request` sends a request with a fresh `@extra` number, registers a channel for that number, and waits for the reply without holding the module's main lock:

```rust
let (tx, rx) = mpsc::channel();
pending.lock().unwrap().insert(extra, tx);
td.send(&request.to_string())?;
// ... then:
match rx.recv_timeout(timeout) { ... }
```

If the wait times out, the entry is removed from `pending`. If the client is shut down while a request waits, the channel disconnects, and the caller gets `TDLib client stopped`. This case is kept apart from a timeout on purpose: a shutdown is not a network failure, and it must not trigger the cooldown logic.

### 2.4 Shutting down

`shutdown_client` sets the shutdown flag, sends a harmless `getOption` request to wake a blocked `receive`, joins the thread, and only then drops the `TdJson` value. The drop calls `td_json_client_destroy` and then `FreeLibrary`. The order matters: destroying the client while the thread is still inside `receive` would be a use-after-free.

---

## Step 3: Handling updates

`handle_update` is one `match` on the `@type` field of each update. Three groups matter here:

- **Connection state.** `updateConnectionState` is normalized to `ready`, `connecting`, `connecting_to_proxy`, and so on. It is sent to the frontend as the event `telegram-connection-state`, and it drives the manual proxy heal described in Step 4.2.
- **Chat list changes.** `updateNewChat`, `updateChatTitle`, `updateChatLastMessage`, `updateChatReadInbox`, `updateChatPosition`, `updateChatNotificationSettings`, `updateChatViewAsTopics`, `updateCommunity`, and `updateCommunityFullInfo` go to `handle_chat_update`. Each one emits `telegram-chat-update`. `updateChatAddedToList` and `updateChatRemovedFromList` go to `handle_chat_list_update`, which also emits that event.
- **Messages.** `updateNewMessage` is parsed and placed in the cache for its chat and topic (Step 5).

Only the types above emit `telegram-chat-update`. The comment at that match explains why: TDLib sends many other updates even at rest (presence, options, file progress), and emitting an event for each one used to rebuild the whole widget about once a second. That rebuild reset the avatar cache and fought the message scroll position.

---

## Step 4: Proxy configuration and reconnect healing

### 4.1 Proxy modes

Telegram does not ship or manage any local proxy subprocess. By default (`none`), TDLib sends `disableProxy` and connects directly over the system network (including the VPN TUN when the wallpaper VPN is active).

`normalize_proxy_type` maps the saved setting onto one of three canonical modes:

- `none` — direct connection (`disableProxy`). Empty, missing, and legacy removed managed values (`byedpi`, `vless`) are normalized to `none` on load and persisted back to `redb` on startup.
- `socks5` (also accepts the alias `socks`) — manual SOCKS5 proxy configured via `proxy_host`, `proxy_port`, and optional credentials, sent to TDLib through `addProxy` / `enableProxy`.
- `http` — manual HTTP proxy configured via `proxy_host`, `proxy_port`, and optional credentials.

`TelegramModule::starts_after` still lists `vpn` so an auto-connecting VPN brings up the TUN interface before TDLib opens its session, and tears it down after TDLib exits.

### 4.2 The stuck-connection heal

When a manual `socks5` or `http` proxy is configured and `updateConnectionState` reports `connecting` or `connecting_to_proxy` for a long time, the module re-applies the proxy configuration. The rules are in `on_connection_state_changed`:

- Nothing happens in `none` (direct) mode, or while another proxy command is already in flight.
- Nothing happens for 120 seconds after the TDLib client starts (`PROXY_HEAL_GRACE`), because a cold MTProto handshake through a slow proxy can take tens of seconds.
- The state must have lasted at least 30 seconds (`PROXY_HEAL_BACKOFF_SECS[0]`).
- Each heal is followed by a wait: 30, 120, or 300 seconds (`PROXY_HEAL_BACKOFF_SECS`), with the last value repeated.

When the state returns to `ready`, the counters are reset.

---

## Step 5: Forum topics

The sidebar always stays visible. Selecting a known forum shows its topics in the right pane. An explicit action opens the whole history instead. `supergroup.is_forum` records capability; the view-as-topics preference alone must not erase a known capability. Metadata updates also update the matching cached chat.

`telegram_get_forum_topics` calls `getForumTopics` and returns the date, message and forum topic offsets together as `nextCursor`. The client merges pages by peer/topic identity and refuses a repeated cursor. A new search invalidates old results, clears the cursor, and waits briefly for the user to finish typing. Loading, no results and retry are distinct states. A timeout does not open a different conversation.

An individual topic uses its actual `forum_topic_id`. History, older pages, search, jump, pinned messages (`telegram_get_chat_pinned_messages`, newest first up to 8 with `1/N` stepping and unpinning), updates and outgoing messages must retain that topic. Topic rows are not selected by matching their title. The draft scope includes account, chat and topic. Returning from a topic restores its list, query and scroll offset.

## Step 6: Communities and subchats

A peer with a linked chat still has its own history. The linked-chat button asks for `linkedOnly` rather than reinterpreting a failed forum query. The worker looks up the peer's supergroup and its full information. It follows `linked_chat_id` for a discussion and `community_id` for a community. `loadCommunityFullInfo` triggers a later update. A successful command reply is not the member list.

The worker excludes hidden, inaccessible, duplicate and self entries. A linked row carries the Telegram chat ID, not a title or a community ID. A linked forum first opens its own topics; Back from a thread returns to that forum before returning to the community. The worker rejects responses belonging to a replaced account. An inaccessible or slow peer can be absent; the client never guesses from similar names.

## Step 7: The widget

### History and visibility

The outer card keeps the desktop's open/close motion. The virtual history commits size changes instantly, with stable message/album keys. A media box reserves its final dimensions before the file arrives. Loading, decoding and retry use the same bounds. The initial jump targets the first available unread incoming row when possible; later messages rely on actual bottom stickiness, not a distance threshold.

An ordinary history opening is not a read action. `reads.rs` measures visible rows against the actual thread viewport for 240 ms. The host checks a live foreground window, input desktop and sample points for occlusion at delivery. An inactive pane, probe, modal, detached jump, search or topic does not issue automatic receipts. Because read marks are cumulative, a gap or missing older unread page stops the batch. The worker verifies chat, account, incoming IDs and cache before calling `viewMessages` with `force_read: false`. The explicit mark-as-read command remains separate.

### Morphs and transitions

Every inner popup and navigation switch runs through the shell's canonical local morph (`r[shell.one-morph](../reference/shell.md#r-shell.one-morph)`): the account popover grows out of the account button; chat and message menus grow out of the clicked row/point (or the header actions button); the forward picker, confirmation dialog, lightbox, `@mention` list and player each open from the trigger rectangle and fold back into it. While a popup closes its last content snapshot is drawn inert, so Escape and outside clicks step back LIFO without cutting the animation. Content that changes after async data (message actions arriving from Telegram, the mention member list) retargets the open popup from its visible box instead of restarting from the trigger.

The right pane switches — opening a chat, forum topics, a topic/thread, linked community, all messages, back, settings and back to auth — are opaque clip transitions from the clicked element (its tracked drawn rectangle, projected into the pane when the trigger lies in the sidebar or header). Filter tabs morph the chat list from the tab; a settled transition starts over from the next clicked origin, a running one turns from its live clip, and the existing offset/draft snapshots keep scroll positions and composer drafts across the switch.

### Message actions

Context menus use the panel's drawn rectangle and the pointer's window coordinates. They flip and clamp to the panel, including at non-100% scaling. Rich text and album captions have selectable keys; protected text and hidden spoilers do not. A selected quote is checked against the exact text before converting its byte position to a UTF-16 offset. Public Telegram links use the worker allowlist. Resolving a link does not join a group, start a bot or send anything.

`getMessageProperties` supplies action rights. Delete and forward require a second, destination-specific interaction; old confirmations are invalid after a route change. Editing text parks the ordinary composer, including replies, mentions and attachments. A stale picker cannot turn an edit into a new upload. Failed messages can be retried only when TDLib permits an unpaid retry without changing their meaning.

### Media

A background download never opens a file. Only the current explicit request can open a photo or the Rune player. The player runs above the thread and stops on close or navigation. Decoder support depends on the Windows runtime. A protected attachment is not passed to Explorer or an external player. Documents require a fresh click after download, and unknown or executable file types are not launched through file associations.

Sending a local attachment picks the file through the shell's in-shell picker (`Act::pick_file`) and wraps it in TDLib 1.8.67's nested `inputPhoto` / `inputAnimation` / `inputDocument` objects; WebP is sent as a document. Revealing a downloaded file asks the kernel's `open_explorer` command instead of launching a system Explorer window. History fetching pages `getChatHistory` until it has enough messages or reaches the end, read receipts also update the cached chat list, and the idle worker unloads after 90 seconds.

## Step 8: The verification record

Use the release unit suites for `unidtk-mod-telegram` and `unidtk-native-telegram`. The `test-fixtures` development feature constructs an isolated Rune host with a synthetic account. It does not open the inspector listener, production desktop or TDLib. The optional ignored `capture_synthetic_widget` test takes `UNIDTK_FIXTURE_PNG_DIR` pointing to an empty scratch directory. Rune snapshots are not live `udtk shot --host` captures.

For installed verification, first review the entire checkout: `udtk build` installs and restarts the suite, not just this widget. After an approved installation, use the normal dock entry on the unlocked desktop. Verify a known read-only conversation, a forum, a linked chat, and a long history at several scales. Never forward, edit or remove a real message as a test. Keep screenshots synthetic or private. See [the session log](../sessions.md) for what actually ran.

## Summary

The worker owns Telegram identities, permissions and history. The native panel keeps a stable reading position, places menus at the click, and scopes drafts and delayed actions to the conversation. Synthetic tests validate the interface without acting on a real account.
