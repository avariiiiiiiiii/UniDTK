# Chapter 14. `build`, step by step

`udtk build` is the only way to make a release. Without a platform flag it builds **both** Windows (`target/windows/release/`) and Android (`target/android/release/`); pass `-windows` / `--windows` or `-android` / `--android` to build one target. On Windows it builds the native binaries and the standalone NSIS installer (`makensis`, zero Tauri), installs silently into `C:\Program Files\UniDTK`, proves the install by hashes, restarts the app, and checks it over IPC. On Android it runs the pure-Rust zero-Gradle APK pipeline in [opt/cli/android.rs](../../opt/cli/android.rs). Do not run `cargo build` by hand, and do not copy binaries into `Program Files`. Both skip the installer, and the scheduled tasks and the PATH are registered by the installer.

```bash
udtk build                   # builds both Windows and Android (LLVM)
udtk build -windows          # Windows release + silent NSIS install
udtk build -windows -pack    # Windows release + NSIS package only (CI, skips install/restart)
udtk build -android          # Android arm64 release APK (zero Gradle)
udtk build -windows -forge   # Windows release via Zero-LLVM Forge backend
udtk build -android -forge   # Android arm64 release APK via Zero-LLVM Forge
udtk build -windows -j 1     # one compiler thread, for a machine low on memory
```

The `-j N` (or `--jobs=N`) argument sets `CARGO_BUILD_JOBS` for the build. Pass `-pack` (or `--pack`) to build the Windows release binaries and package the NSIS installer without stopping the local app, running the installer, or waiting for live IPC (used by `.github/workflows/release.yml`). Pass `-forge` (or `--forge`) to swap `cargo` for the Zero-LLVM `forge` driver (discovered dynamically from `%FORGE_HOME%\bin`, `opt/forge`, `%USERPROFILE%\.forge\bin`, or `PATH`, setting `FORGE_EXPERIMENTAL_WINDOWS=1` on Windows and `FORGE_TURBO=true` on both platforms). `.cargo/config.toml` sets `[build] jobs = 2`, `target-dir = "target/windows"`, and `RUST_MIN_STACK` for the compiler. The lessons behind those numbers are in 14.3.

## 14.1 Preconditions

- The `udtk.exe` that runs the command must **not** be in `Program Files`. If it is, the command refuses with `udtk build cannot self-build from Program Files (ACL). Run it from the checkout's target\windows\release\udtk.exe`. The reason is that the directory is read-only for the user.
- The working copy must be a checkout with a `toolchain/` directory. Otherwise the command fails with `toolchain not found (run from repo root)`.
- The compiler is the one `toolchain/rust-toolchain.toml` names (1.99.1), whatever `rustup` calls stable. Cargo 1.100 moved build-script output one directory deeper, and the build script of `ort-sys 2.0.0-rc.13` then copies the ONNX Runtime DLLs into a directory that does not exist; the file says when the pin can go.
- For `-android`, the Android SDK (`platform-tools`, `build-tools`, `platforms/android-36`, NDK 27 `aarch64-linux-android29-clang` + `llvm-ar` + `llvm-strip`) and `kotlinc` / JDK (`jar`, `keytool`) are discovered automatically by [opt/cli/android.rs](../../opt/cli/android.rs).

## 14.2a Android APK pipeline (`udtk build -android`)

The Android build never stops the running Windows desktop app and does not use Gradle or AndroidX:
1. Cross-compiles `toolchain/Cargo.toml --target aarch64-linux-android --lib --release` with `CARGO_TARGET_DIR=target/android` and 16 KiB ELF `LOAD` alignment (`-Wl,-z,max-page-size=16384`).
2. Strips debug symbols from `libunidtk_android.so` via `llvm-strip --strip-debug` and stages it alongside `opt/singbox/android-arm64/libunidtk_vpn_core.so` into `target/android/staging/lib/arm64-v8a/`.
3. Compiles all `.kt` files under `core/rune/rune/android/src/main/java/dev/rune` and `toolchain/android/kotlin` with `kotlinc -jvm-target 17` and converts them with `d8 --min-api 29`.
4. Compiles and links `toolchain/android/res` and `toolchain/android/AndroidManifest.xml` with `aapt2` (`--min-sdk-version 29 --target-sdk-version 36`).
5. Packs `classes*.dex` and `lib/` with `jar ufM`, aligns to 16 KiB via `zipalign -f -P 16 4`, and signs into `target/android/release/unidtk-android.apk` with `apksigner` using `UNIDTK_ANDROID_KEYSTORE` / `UNIDTK_ANDROID_KEYSTORE_PASS` / `UNIDTK_ANDROID_KEY_PASS` / `UNIDTK_ANDROID_KEY_ALIAS` when set, or the cached debug keystore (`target/android/debug.keystore`) locally.
6. Deploy and inspect via `udtk run -android`, `udtk shot -android`, and `udtk logs -android`.

## 14.2 The steps

Each step below is a stage in `build_cmd` in [opt/cli/main.rs](../../opt/cli/main.rs).

**Step 0. Stop the app.** `build_cmd` calls `stop_cmd()`, which is described in 13.2. The running app (including `unidtk-desktop.exe` and any running `unidtk-tg-worker.exe`) holds DLLs such as `tdjson.dll` and `onnxruntime.dll`. Replacing a file in use gives `os error 32`, so the app must be stopped first.

**Step 1. Set the running CLI aside.** The `udtk.exe` that runs the build is in `target\release`, and cargo must relink it. Windows will not overwrite a running executable. So the command renames its own file to `udtk.exe.held`. It deletes any old `.held` file first.

**Step 2. Build with tauri.** `run_cargo_tauri(["build", "--bundles", "nsis"], jobs)` runs `cargo tauri build --bundles nsis` in the `toolchain` directory. Tauri builds the four binaries and the NSIS installer in one pass. The environment is the `.env` file, and `CARGO_BUILD_JOBS` is set if `-j` was given. If the build fails, the command renames `udtk.exe.held` back to `udtk.exe`, so the CLI stays usable, and it returns the error.

**Step 3. Remove the set-aside copy.** After a successful build, cargo has written a fresh `udtk.exe` at the canonical path. The `.held` copy is deleted, so that the installer packs the new CLI and not the old one.

**Step 4. Copy the runtime library.** Any stale `target\release\libmpv-2.dll` is removed (`mp3-player` now decodes in pure Rust via `symphonia` + `cpal`), and `opt/onnxruntime/onnxruntime.dll` is copied to `target\release` when its SHA-256 differs.

**Step 5. Prune stale resources.** `prune_stale_resources` removes entries in `target\release\modules` and `target\release\folders` that no longer exist in the sources. A module removed from the sources would otherwise show a second widget card. Each removal is logged as `pruned stale resource: ...`.

**Step 6. Copy the model weights.** If `opt/models/discogs-maest-129e` exists, its `model.onnx` and `model.onnx.data` are copied into `target\release\models\discogs-maest-129e`.

**Step 7. Find the installer.** `find_installer` looks for a file ending in `-setup.exe` in `target\release\bundle\nsis`. None found gives `installer not found under target/release/bundle/nsis`.

**Step 8. Install silently.** `run_installer_and_verify` starts the installer with `/S`, with no window.

- If the installer cannot start because another process holds the file (`os error 32`, typical right after a build, when a scanner reads a fresh 400 MB file), the command retries **up to 5 times, 3 seconds apart**.
- If the installer returns `740` (`ERROR_ELEVATION_REQUIRED`, because a per-machine install needs administrator rights), the command runs the installer again with `Start-Process ... -Verb RunAs -Wait`. On the author's machine UAC is off, so this succeeds without a prompt.
- Because NSIS can skip a locked file and still exit 0, the command does not trust the exit code alone. It waits up to **60 seconds** until `C:\Program Files\UniDTK\unidtk.exe` exists with the same size as `target\release\unidtk.exe`. Otherwise it fails with `installer ran but installed unidtk.exe is missing or wrong size`.

**Step 9. Verify by hashes.** For `unidtk.exe`, `udtk.exe`, `vpn-helper.exe`, `unidtk-desktop.exe`, `unidtk-tg-worker.exe`, `onnxruntime.dll`, `wintun.dll`, and `unidtk-vpn-core.exe`, the command computes the SHA-256 of the installed copy and of the copy in `target\release`. A difference, or an empty hash, fails with `<name> did not update after install`. This is the proof that the installed files are the new ones.

**Step 10. Restart and check over IPC.** The command starts the task with `schtasks /run /tn UniDTK`. Task Scheduler refuses to start the task from a shell that runs at medium integrity (a token filtered by UAC). When that happens, the command starts `C:\Program Files\UniDTK\unidtk.exe` directly, with the same working directory, and notes it in the output: `restart: task start denied (medium-integrity shell) — spawned the app directly`. Then it sends `ping` every 400 ms for up to **30 seconds**. If the app does not answer, the command fails with `app did not answer on IPC within 30s after install`.

**Step 11. Report.** On success the output starts with `build to install to start to verify OK`, and then it appends the journal's ERROR records (`logs --level ERROR`). An empty list is the expected result.

## 14.3 Lessons behind the steps

These are the failures that shaped the steps. They are facts from the recorded sessions, and they are the reason for the stop-first rule.

- **Memory.** A full build with thin LTO, on the author's 15.7 GB machine, reached the system's allocation limit. The page file grew to 48 GB, and the compiler failed with `LLVM out of memory`. The fix in `.cargo/config.toml` is a low job count and a large stack. For the tests, `cargo test --release --workspace -j 2` brought down two LTO builds at once with `0xc000012d`, so the tests run with `-j 1`. These are the author's recorded limits, not a general rule.
- **Held files.** The installed app once held `tdjson.dll` and the OpenSSL DLLs **from the repository's `target\release`**, because the path to the Telegram library was stored in the settings. The consequences were an `os error 32` without a file name, and a broken Telegram after the folder was renamed. The step 0 stop and the install path prevent both.
- **Cold build.** `build.rs` gives `tauri_build` an empty resource map, so the binaries need not exist during compilation. The bundler reads the real `tauri.conf.json` after Cargo has produced them and validates all binary resources. No placeholder executables are needed.
- **Quiet success.** A cargo run piped through a PowerShell `Select-Object` was cut off early, and the artifact silently stayed old. It was caught twice as "build succeeded, binary is old". Run cargo directly, and read the exit status.
- **Commit `cd1949b`** (`fix(cli): leave an unchanged libmpv copy alone`) is the reason for the hash check in step 4.
