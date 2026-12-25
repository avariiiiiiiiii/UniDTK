# Install and Runtime Layout

This chapter states where the program lives, where its data lives, how it is built and started, and which outside binaries it carries.

## Program and data

r[install.program-files-read-only]

The installed application lives in `C:\Program Files\UniDTK` (the installer runs in `perMachine` mode): `unidtk.exe`, `udtk.exe`, `vpn-helper.exe`, `unidtk-desktop.exe`, `unidtk-vpn-core.exe`, `unidtk-xray-core.exe`, `LICENSE.xray`, `wintun.dll`, native DLLs, `modules/`, `scheduler-tasks/`, and the book. The directory is read-only to the application. It writes nothing next to itself.

r[install.data-in-localappdata]

Everything mutable is in `%LOCALAPPDATA%\UniDTK`: the databases, `logs/`, `cache/` (including the rendered book), `tdlib/` (the Telegram session), `models/`, and `music/`. Roaming (`%APPDATA%`) and LocalLow are not used: the configuration holds absolute paths and a browser name for cookies, so it must not travel with a roaming profile.

r[install.paths-in-one-place]

Only the contract (`unidtk_api::paths`) and the kernel know this layout. A module does not build paths itself.

r[install.no-absolute-paths]

The repository holds no hardcoded absolute paths. Task templates (`scheduler-tasks/*.xml`) contain `@INSTALL_DIR@` and `@DATA_DIR@`, which registration replaces.

## Building and installing

r[install.one-build-command]

The release is built and installed only by `udtk build [-j N]`. It stops the application gracefully (`WM_CLOSE` to the kernel window, then force-kill fallback), builds all four native binaries in one `cargo build --release --bins` pass, packages the standalone NSIS installer (`toolchain/windows/installer.nsi` via `makensis.exe`, zero Tauri), installs silently into Program Files, verifies every installed binary by SHA-256, restarts the application via `\UniDTK`, and waits for live IPC. Building with plain `cargo build` or copying binaries into Program Files is not allowed: a hand copy does not register the scheduled tasks. `udtk build` cannot run from the Program Files copy, because that directory is not writable.

The fourth binary, `unidtk-desktop.exe`, is the native Rune desktop host. The installer carries it and `udtk build` verifies its SHA-256 alongside `unidtk.exe`, `udtk.exe`, and `vpn-helper.exe`. Scheduled logon (`UniDTK`) and `udtk run` always start `unidtk.exe` (pure Win32 native kernel, zero Tauri/WebView2), which asynchronously prewarms and supervises `unidtk-desktop.exe` inside a Win32 Job Object (`KILL_ON_JOB_CLOSE`) from process start. Standalone startup for isolated testing uses `udtk host run`; see [the host plan](../history/plan-rune-host.md).

Tasks and the `PATH` entry are set up by the installer (`toolchain/windows/hooks.nsh` runs `udtk tasks register all` and `udtk path ensure`), not by the first launch.

## Scheduled tasks

r[install.native-tasks]

Every task runs a native binary directly, with its arguments. `powershell.exe`, `cmd.exe`, and `.vbs` wrappers are not used, because a console-subsystem process flashes a black window. That is why the VPN stopper is its own GUI-subsystem binary, `vpn-helper.exe`, and why console helpers spawned by the CLI pass `CREATE_NO_WINDOW`. The elevated helper and boot-prewarm tasks are also marked `<Hidden>true</Hidden>`, which hides the task itself in the Task Scheduler list; it does not affect windows.

| Task | Runs | Principal |
| :--- | :--- | :--- |
| `UniDTK` | `unidtk.exe` at logon (Wave 1 `InteractiveToken`, `<Priority>2</Priority>`) | installing user, `LeastPrivilege` |
| `UniDTKPrewarm` | `udtk.exe prewarm --data "<LocalAppData>\UniDTK"` at system boot (`<BootTrigger>`) and Windows Fast Startup (`Microsoft-Windows-Kernel-Boot` EventID `27`, `BootType=1` `<EventTrigger>`, `<Priority>4</Priority>`) | `NT AUTHORITY\SYSTEM` (`S-1-5-18`), `HighestAvailable` |
| `UniDTKSingbox` | `vpn-helper.exe start`, which starts the selected bundled VPN engine with the TUN adapter (`<Priority>2</Priority>`) | installing user, `HighestAvailable` |
| `UniDTKVpnStop` | `vpn-helper.exe stop`, which stops the VPN processes (`<Priority>2</Priority>`) | installing user, `HighestAvailable` |

## Outside binaries

The native VPN path requires the pinned Windows x64 [Xray-core release](https://github.com/XTLS/Xray-core/releases/tag/v26.11.9) and its [MPL 2.0 license](../../opt/singbox/LICENSE.xray). On a clean checkout, run [fetch-xray.ps1](../../opt/singbox/fetch-xray.ps1) before the ordinary build. The script checks the archive and executable by SHA-256. The CLI stages the binary, NSIS installs it next to the helper, and runtime validation fails closed on a mismatch. Do not copy a development executable into Program Files or replace a missing engine with a simplified profile.

r[install.embed-or-bundle]

A component with a library API is loaded lazily via `LoadLibraryExW` / `load-dynamic` (ONNX Runtime CPU as `onnxruntime.dll` on first AI DJ inference without `DirectML.dll`; TDLib as `tdjson.dll` inside the lazy on-demand `unidtk-tg-worker.exe` child process so Windows reclaims all TDLib commit on idle unload). Audio playback in `mp3-player` is compiled in pure Rust (`symphonia` + `cpal`, zero external `libmpv-2.dll`). Components without a library API are bundled as separate programs (`unidtk-vpn-core.exe`, `unidtk-xray-core.exe`, ByeDPI as `ciadpi.exe`, yt-dlp). Go and Python runtimes stay hidden inside those binaries; the user installs nothing. `udtk doctor` checks that each is present.
