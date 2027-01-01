# Install and Runtime Layout

This chapter states where the program lives, where its data lives, how it is built and started, and which outside binaries it carries.

## Program and data

r[install.program-files-read-only]

The installed application lives in `C:\Program Files\UniDTK` (the installer runs in `perMachine` mode): `unidtk.exe`, `udtk.exe`, `vpn-helper.exe`, `unidtk-ui.exe`, `unidtk-tg-worker.exe`, `unidtk-vpn-core.exe`, `wintun.dll`, native DLLs, `modules/`, `scheduler-tasks/`, and the book. The directory is read-only to the application. It writes nothing next to itself.

r[install.data-in-localappdata]

Everything mutable is in `%LOCALAPPDATA%\UniDTK`: the databases, `logs/`, `cache/` (including the rendered book), `tdlib/` (the Telegram session), `models/`, `runtime/` (on-demand downloaded runtime DLLs such as `onnxruntime.dll`), `updates/` (staged OTA installers), and `music/`. Roaming (`%APPDATA%`) and LocalLow are not used: the configuration holds absolute paths and a browser name for cookies, so it must not travel with a roaming profile.

r[install.paths-in-one-place]

Only the contract (`unidtk_api::paths`) and the kernel know this layout. A module does not build paths itself.

r[install.no-absolute-paths]

The repository holds no hardcoded absolute paths. Task templates (`scheduler-tasks/*.xml`) contain `@INSTALL_DIR@` and `@DATA_DIR@`, which registration replaces.

## Building and installing

r[install.one-build-command]

Releases are built and deployed only by `udtk build [-windows|-android] [-pack] [-forge] [-j N]` (omitting the platform flag builds both Windows and Android). Build outputs live under symmetric per-OS target trees: `target/windows/release/` for Windows x64 and `target/android/release/` for Android arm64.

- **Windows (`udtk build -windows`):** stops the application gracefully (`WM_CLOSE` to the kernel window, then force-kill fallback), builds all native binaries in one `cargo build --release --bins` pass into `target/windows/release/`, packages the standalone NSIS installer (`toolchain/windows/installer.nsi` via `makensis.exe`, zero Tauri), installs silently into `C:\Program Files\UniDTK`, verifies every installed binary by SHA-256, restarts the application via `\UniDTK`, and waits for live IPC. Passing `-pack` / `--pack` runs the exact same native compilation and NSIS packaging steps without stopping, installing, or restarting on the build host (used by `.github/workflows/release.yml` on GitHub-hosted runners). Building with plain `cargo build` or copying binaries into Program Files is not allowed: a hand copy does not register the scheduled tasks. `udtk build` cannot run from the Program Files copy, because that directory is not writable.
- **Android (`udtk build -android`):** cross-compiles `libunidtk_android.so` (`aarch64-linux-android` with 16 KiB ELF `LOAD` alignment) into `target/android/`, strips debug info, stages `opt/singbox/android-arm64/libunidtk_vpn_core.so`, compiles Kotlin sources (`core/rune/rune/android/` + `toolchain/android/kotlin/`) with `kotlinc` and `d8`, links resources with `aapt2`, packs `classes*.dex` and `lib/arm64-v8a/*.so`, aligns native libraries to 16 KiB (`zipalign -P 16`), and signs `target/android/release/unidtk-android.apk` with `apksigner` (zero Gradle, zero AndroidX; uses `UNIDTK_ANDROID_KEYSTORE` / `UNIDTK_ANDROID_KEYSTORE_PASS` / `UNIDTK_ANDROID_KEY_PASS` / `UNIDTK_ANDROID_KEY_ALIAS` when provided, or the cached `target/android/debug.keystore` locally). Deployment and inspection use the same unified verbs with `-android`: `udtk run -android`, `udtk shot -android`, and `udtk logs -android`. On Android, all mutable data lives inside the app sandbox initialized by `unidtk_api::paths::init_android_paths`.

The fourth Windows binary, `unidtk-ui.exe`, is the native Rune desktop host. The installer carries it and `udtk build` verifies its SHA-256 alongside `unidtk.exe`, `udtk.exe`, and `vpn-helper.exe`. Scheduled logon (`UniDTK`) and `udtk run` always start `unidtk.exe` (pure Win32 native kernel, zero Tauri/WebView2), which asynchronously prewarms and supervises `unidtk-ui.exe` inside a Win32 Job Object (`KILL_ON_JOB_CLOSE`) from process start. Standalone startup for isolated testing uses `udtk host run`; see [the host plan](../history/plan-rune-host.md).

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

r[install.embed-or-bundle]

A component with a library API is loaded lazily via `LoadLibraryExW` / `load-dynamic`. TDLib (`tdjson.dll` and OpenSSL companions) ships inside the installer and runs inside the lazy on-demand `unidtk-tg-worker.exe` child process so Windows reclaims all TDLib commit on idle unload. ONNX Runtime CPU (`onnxruntime.dll`, without `DirectML.dll`) is fetched on demand alongside the AI DJ model into `%LOCALAPPDATA%\UniDTK\runtime\onnxruntime.dll` (extracted via HTTP Range from the official Microsoft release archive and verified against its pinned SHA-256 before `LoadLibraryExW`). Audio playback in `mp3-player` is compiled in pure Rust (`symphonia` + `cpal`, zero external `libmpv-2.dll`). GPU optical glass shaders (`core/ui/shaders/liquid_glass.hlsl`) are precompiled offline via `toolchain/compile-shaders.ps1` (`fxc.exe` SM 5.1 + Android NDK `glslc.exe` Vulkan 1.3) and embedded directly into `unidtk-ui` (`core/ui/shaders/liquid_glass.{dxbc,spv}`, registered lazily via `core/ui/glass_shaders.rs`) with zero runtime shader compiler DLLs (`d3dcompiler_47.dll` / `shaderc`). Components without a library API are bundled as separate programs (`unidtk-vpn-core.exe`, yt-dlp). Go and Python runtimes stay hidden inside those binaries; the user installs nothing. `udtk doctor` checks each declared dependency according to its severity.

## OTA updates

The kernel (`core/kernel/platform/windows/updater.rs`) checks signed GitHub Releases manifests (`ota-manifest.json`), verifies the canonical Ed25519 signature against the compiled-in public key, rejects downgrades by SemVer comparison, streams the NSIS setup executable into `%LOCALAPPDATA%\UniDTK\updates\` with HTTP Range resume and SHA-256 verification, and launches the verified installer silently (`/S /RELAUNCH`) on explicit user confirmation from the central settings menu (`core/ui/menu.rs`). Release manifests are signed offline with `udtk ota sign` (or automatically in `.github/workflows/release.yml` using the `OTA_SIGNING_KEY` secret).
