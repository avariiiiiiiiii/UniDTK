# Modules

A module is a vertical slice of one feature: its backend and its interface, side by side, behind one contract. This chapter states the shape of a module, what it may depend on, and how it is switched on and off.

## The shape of a module

r[modules.vertical-slice]

A module lives in `modules/<id>/`:

```text
modules/<id>/
  rust/      crate unidtk-mod-<id>: the backend half
  ui/        widget.js + metadata.json + icon.svg: the interface half
  native/    crate unidtk-native-<id>: the widget on the native desk (shell.md)
  helper/    optional second binary (vpn-helper.exe for vpn)
  tests/     the module's own tests
```

The halves of one feature are never split across modules. A module without a backend has no `rust/` (today that is `clock`), and a module the native desk does not draw yet has no `native/`. `metadata.json` serves both interfaces. Built-in modules ship inside the application resources; there is no user `mods/` directory.

The modules are `clock`, `explorer`, `glyph-bar`, `micrographics`, `mp3-player`, `telegram`, and `vpn`. Each one is described in [modules/](../modules/README.md).

r[modules.compiled-crates]

Modules are compiled crates, linked into the application. There are no dynamic plugins (DLLs loaded at run time), no Lua, and no WASM: those add an ABI or a second runtime, and every module is trusted code anyway.

## What a module may depend on

r[modules.contract-only]

A module's backend crate (`rust/`) depends on `unidtk-api` and never on the kernel crate. Tauri host types (`AppHandle`, `Emitter`, `async_runtime`) are allowed, because a module that owns its own runtime needs them. A module's native half (`native/`) depends on the shell's widget contract (`unidtk-shell`) and on its own backend crate only ([shell.widget-contract](shell.md#r-shell.widget-contract)). `lint_modules_integrity()` in `toolchain/build.rs` fails the build when either is broken.

r[modules.no-module-to-module]

Modules do not call each other, and Cargo must not allow one module crate to depend on another. They talk only through the contract's events: `unidtk_api::emit`, `subscribe`, and `state`. A module's native half may depend on its own backend crate, never on another module's.

r[modules.command-table]

A module declares each of its commands once, in a `unidtk_api::module_commands!` table in its own crate: the access (with `(long)` for a command that can take seconds and `parallel` for a long command that is safe to run twice under its own name at once, [ipc.long-commands-off-thread](ipc.md#r-ipc.long-commands-off-thread)), the name, a summary, the arguments and the body. The table generates the module's `COMMANDS` and its `dispatch_command`, which the module returns from `Module::commands` and `Module::dispatch`, so a declared command always has a handler. The kernel's registry maps each name to its module and refuses a name that two modules, or a module and the kernel, both claim. Every door serves a module command through `ipc::serve_module` in `core/kernel/ipc.rs`, on a thread that is never the main thread; the Tauri door reaches it from the kernel's `invoke_handler`, so a module has no `#[tauri::command]`. An argument is read by its Rust name in camelCase, then in snake_case. A read that only the interface needs is `read_ui`, so the socket surface does not grow with it ([ipc.socket-read-only](ipc.md#r-ipc.socket-read-only)).

r[modules.idempotent]

Commands must be safe to repeat. The interface, the CLI, and tests call them from different contexts, and a retry must not double an effect.

## The contract

The contract crate is `core/api` (package `unidtk-api`). It must not depend on `tauri`, `redb`, or Win32.

- `Module` trait: `id`, `dependencies`, `starts_after`, `init(ModuleContext)`, `begin_shutdown`, `shutdown(budget)`, `suspend`, `resume(ModuleContext)`, `commands`, `dispatch`, `state_events` (events whose newest value is all that matters; the broker keeps one frame of each), `hotkeys` (`HotkeySpec`s the kernel's keyboard hook listens for, publishing the spec's event on a match).
- Commands: `CommandSpec` and the `module_commands!` table (`unidtk_api::commands`).
- Services: `log`, `emit`, `subscribe`, `state`, and `paths`.
- Storage: `ModuleContext::store(StoreSpec)` returns a `ModuleDb`. See [Storage](storage.md).
- Settings: `ModuleContext::settings()` returns a `ModuleSettings`. See below.

r[modules.settings-contract]

A setting a person changes in the menu is declared by its module and kept by the kernel, the third contract beside the log (`log`) and the store (`ModuleDb`). The module declares what it has in `Module::settings()`, a static table of `SettingSpec { key, label, summary, kind, secret }` whose kinds are `Switch`, `Text`, `Number`, `Choice`, `TextList` and `Record` (a JSON object the module checks and its own pane section draws). The kernel keeps every value in the table `module_settings` of `unidtk.redb`, with a version of its own (a row of its own, so a damaged value never resets it). A write is checked against the declaration, then by the module's `check_setting(key, old, new)`, a pure function that normalises or refuses and runs with nothing held, and is refused when the caller read an older version (a compare-and-set in the write transaction); an unchanged value keeps its version. After the commit, `setting_changed(key, version)` runs on a kernel worker thread and the state event `settings-changed { module, key, version }` goes out, never with the value. The commands are `settings_specs` and `settings_get` (interface door: a `secret` value is a credential), `settings_set` (write) and `settings_keys` (the socket: declarations and versions, no values). The menu draws the declared fields itself ([shell](shell.md)). A module moves its old storage into the contract inside `init`, before its switched-off gate, logging and going on when a step fails. VPN's subscriptions, `auto_connect` and home server are on it (session 152); mp3-player's `config.toml` and Telegram's configuration are the next ([ideas and debt](../dev/ideas-and-debt.md)).

## Switching a module on and off

r[modules.lifecycle]

The kernel's `Registry` (`core/kernel/registry.rs`) holds every module of a run and is the only place that starts, switches and stops them. It starts the modules in an order where each comes after the ids its `starts_after` names; an unknown id or a cycle is a startup error. On exit it calls `begin_shutdown` on every module, which only raises exit latches and never waits, and then `shutdown` in reverse start order. A zero budget means "do not wait": the caller is the main thread.

`set_module_enabled {id, enabled}` is the only command that switches a module in the running application (`apply_module_enabled` in `core/kernel/main.rs`). It switches the module first and writes the stored list of disabled modules only after that succeeds, so a failure leaves both unchanged. Switches are serialized by `MODULE_SWITCH`; the exit takes the same lock, and a switch after the exit began is refused.

By default `suspend` calls `shutdown` with a 1500 ms budget, and `resume` calls `init` with a fresh context. The application keeps running across a switch, so neither may set a global exit latch. A module switched off at startup is still built and initialized with `enabled` false, and must start nothing heavy; its `resume` starts what `init` skipped.

r[modules.states]

A module is in one of three states (`moduleState` in `core/ui/menu.js`): `off`; `background`, where the backend keeps running and the card is hidden (only for modules whose metadata says `backend: true`); and `desk`, where the card is on the desk. A module without a backend has only `off` and `desk`.

r[modules.metadata]

`metadata.json` declares how the menu and the desk treat a module: `backend: true` allows the background state, `settingsView` names the WebView2 settings view, `tints` and `lookOptions` give its share of the theme, `container` and `embeddable` decide nesting, `defaultPlacement` (the card's position and settings) and `defaultParent` (the container it starts in) make up the default desk layout, `instanceSize` is the size of an instance added in arrange mode (340 x 64 without it), which the page assembles in `getDefaultWidgetConfig` (`core/ui/widgets-api.js`) for the first run and "Reset positions", and `motion.open` names the selector in its desk card whose click opens a surface with no other effect (empty means the card), for the motion budget of `udtk doctor -simulate`. `lint_module_contracts()` in `toolchain/build.rs` checks the theme slots, the nesting fields, that a `defaultPlacement` has numeric `x`, `y`, `w` and `h` and an `instanceSize` numeric `w` and `h` and a `defaultParent` names a container module, and that a `motion.open` class is named in the module's `ui/*.js`, and fails the build on an error. The native half registers its settings pane through [the widget contract](shell.md#r-shell.widget-contract).

Modules with more than one appearance declare `variants`; the shared [variant contract](desk.md#r-theme.widget-variants) validates the choices and links them to themes.
