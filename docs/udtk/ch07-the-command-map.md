# Chapter 7. The command map

| Command | Purpose | Needs the running app |
|---|---|---|
| `udtk` (no arguments) | Prints the splash and the command map | No |
| `udtk doctor [flags]` | Diagnostics: compiler (`-check`), dependencies, kernel, modules, IPC, simulation, release tests (`-test`) | Partly (`-ping`, `-simulate`) |
| `udtk invoke <cmd> [json]` | Calls one socket command | Yes |
| `udtk logs [-windows\|-android] [filters]` | Reads journal records through the Windows socket, or dumps Android app logcat via `adb` | Yes (or USB device) |
| `udtk gui [--json] [--force] <step>...` | Runs a batch of steps in the page over one CDP session | Yes, plus CDP |
| `udtk shot [-windows\|-android] [path] [--json] [-q]` | Saves a PNG of the native desktop host (`wgpu-readback`) or captures the connected Android device over `adb` | Yes (or USB device) |
| `udtk cdp-list` | Lists the CDP targets | Yes, plus CDP |
| `udtk host [run\|ping\|tree\|frames\|bench\|shot\|hit\|click\|desk\|quit]` | Inspects and drives the native desktop host (`unidtk-desktop`) via supervised `host-inspector.<pid>.json` or `host-standalone.json` | No, the host |
| `udtk tasks [status\|register\|unregister\|cleanup-old]` | Manages the Windows scheduled tasks | No |
| `udtk autostart [status\|enable\|disable]` | Controls the logon task `UniDTK` | No |
| `udtk path [status\|ensure\|remove]` | Checks, adds or removes the install directory in the User PATH | No |
| `udtk ota [status\|sign\|verify]` | Reads live OTA status or signs/verifies GitHub Release `ota-manifest.json` with Ed25519 | Only `status` |
| `udtk build [-windows\|-android] [-pack] [-forge] [-j N]` | The one release build: Windows NSIS install + verify (`target/windows/release`), Android zero-Gradle signed APK (`target/android/release`), or both when no platform flag is given; `-pack` builds and packages the Windows installer without local install/restart (CI); `-forge` uses the Zero-LLVM Forge backend | No (Windows non-`-pack` stops & restarts the app) |
| `udtk stop` | Quits the app gracefully, then forces it, so that its files can be replaced | Optional |
| `udtk run [-windows\|-android] [args...]` | Starts the Windows app next to the CLI, or installs and launches `target/android/release/unidtk-android.apk` over `adb` | No |
| `udtk doc` | Renders the book and opens it | No |
| `udtk help [--json]` | Prints the help text, or the machine-readable manifest | No |

`udtk doctor` carries the two build doors of the book. `-check` compiles the backend, and `-test` builds and runs the release test suite of the checkout, so that neither `cargo check` nor `cargo test` is written by hand. Under `-test`, `-forge` and `-cargo` pick the engine, `-j N` the thread count, and a repeated `-p <pkg>` narrows the run to packages instead of the whole workspace. With neither engine flag it uses `forge.exe` (Zero-LLVM) when it is installed and `cargo` otherwise; `-cargo` with `-forge` is refused. [Chapter 11](ch11-doctor-the-diagnostic-loop.md) gives the thread defaults.

The help text of `udtk help` and the manifest of `udtk help --json` are generated from [opt/cli/main.rs](../../opt/cli/main.rs). In the manifest, `cli_commands` lists the 14 commands of `udtk` itself, and `app_commands` lists the 37 entries of the inventory, each with its `access`, its `doors`, its `retry_safe`, and its `long`. The manifest also states `"protocol": 1`. The `cli_commands` array is written by hand in `help_cmd` (see [Chapter 18](ch18-known-gaps-and-open-decisions.md#chapter-18-known-gaps-and-open-decisions)).
