# Telegram: The TDLib Client, Forum Topics, and Communities

The current client is a native Rune panel backed by a lazy TDLib worker. The loader and proxy notes below date to the November 2026 design review. The routing, interaction and verification sections describe the 13 December working tree; they are not a claim about the installed release.

## What you will understand by the end

- How TDLib is loaded at runtime, and what the four functions of its JSON interface do.
- Why one receiver thread routes every reply and every update.
- How a group becomes a forum, and how a community becomes a list of subchats.
- How the managed ByeDPI proxy is started, probed, and stopped, and how the VPN state changes it.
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
| [core/api/src/paths.rs](../../core/api/src/paths.rs) | Locations of the data directory, the TDLib folder, and the ByeDPI binary. |

Native binaries sit in the repository's `opt/` folder. [toolchain/build.rs](../../toolchain/build.rs) copies them next to the built executable: the `copy_native_binaries` function scans `opt/tdlib-native/win32-x64`, `opt/onnxruntime`, `opt/singbox`, and `opt/byedpi` for `*.dll` and `*.exe` files. The TDLib folder contains `tdjson.dll`, `libssl-3-x64.dll`, `libcrypto-3-x64.dll`, and `z.dll`, loaded lazily inside `unidtk-tg-worker.exe`.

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

- **Connection state.** `updateConnectionState` is normalized to `ready`, `connecting`, `connecting_to_proxy`, and so on. It is sent to the frontend as the event `telegram-connection-state`, and it drives the proxy heal described in Step 5.4.
- **Chat list changes.** `updateNewChat`, `updateChatTitle`, `updateChatLastMessage`, `updateChatReadInbox`, `updateChatPosition`, `updateChatNotificationSettings`, `updateChatViewAsTopics`, `updateCommunity`, and `updateCommunityFullInfo` go to `handle_chat_update`. Each one emits `telegram-chat-update`. `updateChatAddedToList` and `updateChatRemovedFromList` go to `handle_chat_list_update`, which also emits that event.
- **Messages.** `updateNewMessage` is parsed and placed in the cache for its chat and topic (Step 6.3).

Only the types above emit `telegram-chat-update`. The comment at that match explains why: TDLib sends many other updates even at rest (presence, options, file progress), and emitting an event for each one used to rebuild the whole widget about once a second. That rebuild reset the avatar cache and fought the message scroll position.

---

## Step 4: The managed ByeDPI proxy

### 4.1 What ByeDPI does

ByeDPI (`ciadpi.exe`) is a local SOCKS5 proxy. It does not need a server, administrator rights, or a driver. It alters the first packets of a connection (split, disorder, and TLS record splitting) so that the network's DPI cannot read the destination. The module starts it with this fixed profile:

```rust
const BYEDPI_ARGS: &[&str] = &[
    "--split", "1",
    "--disorder", "3+s",
    "--mod-http", "h,d",
    "--auto", "torst",
    "--tlsrec", "1+s",
];
```

It listens on `127.0.0.1:12909` (`MANAGED_PROXY_PORT`). The port is different from the VPN's SOCKS port 12908, so the two cannot collide.

The module tells TDLib to use a SOCKS5 proxy at `127.0.0.1:12909`, through the request `addProxy`. TDLib then sends its Telegram traffic through ByeDPI.

### 4.2 Starting the proxy

`ensure_managed_proxy` runs these steps:

1. If a child process from an earlier call is still alive and its port answers, it is reused.
2. If the port already answers as a SOCKS5 server, something is listening there, and the module reuses that listener.
3. Otherwise it starts `ciadpi.exe -i 127.0.0.1 -p 12909` with the profile above, with no console window (`CREATE_NO_WINDOW`).
4. It checks the child every 100 ms, for up to 50 tries (5 seconds). If the child exits, the error is `ciadpi exited early`. If the port opens, the child is kept.

A port that is open is not enough. `socks5_probe` sends the SOCKS5 greeting `05 01 00` and requires the reply `05 00`. Without this check, another program on the same port would be taken for ByeDPI, and TDLib would be sent to a service that cannot proxy anything.

If a start fails, `PROXY_ENSURE_COOLDOWN` (30 seconds) stops the module from trying again on every poll.

### 4.3 Stopping the proxy

`stop_managed_proxy` kills the child it started, if there is one, and waits for it. It runs when the proxy mode is changed away from `byedpi`, when the VPN takes over, and at shutdown (`begin_shutdown`).

### 4.4 The proxy mode

`normalize_proxy_type` turns the saved setting into one of the modes: an empty or missing value means `byedpi`, and the old value `vless` (from a managed VLESS tunnel that no longer exists) is migrated to `byedpi`. The other modes are `socks5`, `http`, and `none`. Those are the user's explicit choices, and the module leaves them alone.

---

## Step 5: The VPN and the proxy

### 5.1 Reading the VPN state

The module does not import the VPN module. It reads the state from the contract:

```rust
fn vpn_connected_from_contract() -> bool {
    unidtk_api::state("vpn")
        .and_then(|payload| payload.get("connected").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}
```

`subscribe_vpn_events` registers a handler for `vpn` events. The handler calls `on_vpn_state_changed`, which calls `sync_vpn_proxy`. This is the only link between the two modules, and it runs in one direction, through the contract.

### 5.2 What happens when the VPN changes

`sync_vpn_proxy` decides what TDLib should use:

- **VPN up:** Telegram traffic already leaves through the VPN's TUN. The module stops ByeDPI and tells TDLib to connect directly (`disableProxy`).
- **VPN down:** the module starts ByeDPI, if needed, and points TDLib at `127.0.0.1:12909`.
- **Heal:** if the VPN is down and the port is closed, the proxy is applied again. Without this, a single application after login could leave Telegram without any route.

The function does nothing when the mode is not `byedpi`, or when TDLib is not running yet. In the second case, `apply_proxy_config` reads the VPN state directly when TDLib starts, so the first setup already takes the VPN into account.

A note on the code: a comment near `ensure_started` says `apply_proxy_config()` reads `vpn::is_connected()`. The code now reads the contract (`vpn_connected_from_contract`). The comment is out of date and should be corrected.

### 5.3 Why the frontend does not have to poll

The comment on `sync_vpn_proxy` explains why this is event-driven. The frontend stops polling the Telegram status once the account is authorized. Before the event existed, a toggle of the VPN could leave the proxy in the wrong state until the next poll, which might never come.

### 5.4 The stuck-connection heal

When `updateConnectionState` reports `connecting` or `connecting_to_proxy` for a long time, the module applies the proxy configuration again. The rules are in `on_connection_state_changed`:

- Nothing happens for 120 seconds after the TDLib client starts (`PROXY_HEAL_GRACE`), because a cold MTProto handshake through a DPI desync proxy can take tens of seconds.
- The state must have lasted at least 30 seconds (`PROXY_HEAL_BACKOFF_SECS[0]`).
- Each heal is followed by a wait: 30, 120, or 300 seconds (`PROXY_HEAL_BACKOFF_SECS`), with the last value repeated.
- No heal is attempted while the VPN is up, or while a proxy command is still in flight.

When the state returns to `ready`, the counters are reset.

---

## Step 6: Forum topics

The sidebar always stays visible. Selecting a known forum shows its topics in the right pane. An explicit action opens the whole history instead. `supergroup.is_forum` records capability; the view-as-topics preference alone must not erase a known capability. Metadata updates also update the matching cached chat.

`telegram_get_forum_topics` calls `getForumTopics` and returns the date, message and forum topic offsets together as `nextCursor`. The client merges pages by peer/topic identity and refuses a repeated cursor. A new search invalidates old results, clears the cursor, and waits briefly for the user to finish typing. Loading, no results and retry are distinct states. A timeout does not open a different conversation.

An individual topic uses its actual `forum_topic_id`. History, older pages, search, jump, pinned messages, updates and outgoing messages must retain that topic. Topic rows are not selected by matching their title. The draft scope includes account, chat and topic. Returning from a topic restores its list, query and scroll offset.

## Step 7: Communities and subchats

A peer with a linked chat still has its own history. The linked-chat button asks for `linkedOnly` rather than reinterpreting a failed forum query. The worker looks up the peer's supergroup and its full information. It follows `linked_chat_id` for a discussion and `community_id` for a community. `loadCommunityFullInfo` triggers a later update. A successful command reply is not the member list.

The worker excludes hidden, inaccessible, duplicate and self entries. A linked row carries the Telegram chat ID, not a title or a community ID. A linked forum first opens its own topics; Back from a thread returns to that forum before returning to the community. The worker rejects responses belonging to a replaced account. An inaccessible or slow peer can be absent; the client never guesses from similar names.

## Step 8: The widget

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

## Step 9: The verification record

Use the release unit suites for `unidtk-mod-telegram` and `unidtk-native-telegram`. The `test-fixtures` development feature constructs an isolated Rune host with a synthetic account. It does not open the inspector listener, production desktop or TDLib. The optional ignored `capture_synthetic_widget` test takes `UNIDTK_FIXTURE_PNG_DIR` pointing to an empty scratch directory. Rune snapshots are not live `udtk shot --host` captures.

For installed verification, first review the entire checkout: `udtk build` installs and restarts the suite, not just this widget. After an approved installation, use the normal dock entry on the unlocked desktop. Verify a known read-only conversation, a forum, a linked chat, and a long history at several scales. Never forward, edit or remove a real message as a test. Keep screenshots synthetic or private. See [the session log](../sessions.md) for what actually ran.

## Summary

The worker owns Telegram identities, permissions and history. The native panel keeps a stable reading position, places menus at the click, and scopes drafts and delayed actions to the conversation. Synthetic tests validate the interface without acting on a real account.
