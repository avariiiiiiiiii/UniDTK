//! Pure-Rust, zero-Gradle Android platform support for the `udtk` CLI.
//!
//! Cross-compiles the Rust library with the NDK's clang wrapper for
//! `aarch64-linux-android`, packages resources and dex with `aapt2`/`d8` from
//! the SDK's newest `build-tools`, signs with `apksigner`, and talks to a USB
//! device over `adb`. Every tool is discovered from the environment and the
//! standard SDK layout; nothing is hardcoded to one machine.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::NO_WINDOW;

// ---- tool discovery ----

/// The Android SDK: `ANDROID_HOME`, then the default Studio install under
/// `%LOCALAPPDATA%`, then the offline copy under the dev home.
fn sdk_dir() -> Result<PathBuf, String> {
    if let Ok(home) = std::env::var("ANDROID_HOME") {
        let dir = PathBuf::from(&home);
        if dir.is_dir() {
            return Ok(dir);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(&local).join("Android").join("Sdk");
        if dir.is_dir() {
            return Ok(dir);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let fallback = PathBuf::from(&profile).join("_devhome").join("android-build").join("sdk");
        if fallback.is_dir() {
            return Ok(fallback);
        }
    }
    Err("Android SDK not found (set ANDROID_HOME or install the SDK under %LOCALAPPDATA%\\Android\\Sdk)".into())
}

/// Numeric sort key for a versioned directory name (`34.0.0` -> `[34, 0, 0]`).
fn version_key(name: &str) -> Vec<u64> {
    let mut key = Vec::new();
    let mut current = String::new();
    for ch in name.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            key.push(current.parse().unwrap_or(0));
            current.clear();
        }
    }
    key
}

/// Newest version-numbered directory under `parent` (`ndk/26.1.1`,
/// `build-tools/34.0.0`, `platforms/android-36`).
fn newest_versioned_dir(parent: &Path) -> Option<PathBuf> {
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for entry in std::fs::read_dir(parent).ok()?.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let key = version_key(&entry.file_name().to_string_lossy());
        if key.is_empty() {
            continue;
        }
        let better = match &best {
            Some((best_key, _)) => key > *best_key,
            None => true,
        };
        if better {
            best = Some((key, entry.path()));
        }
    }
    best.map(|(_, path)| path)
}

fn ndk_bin_dir(sdk: &Path) -> Result<PathBuf, String> {
    newest_versioned_dir(&sdk.join("ndk"))
        .map(|ndk| ndk.join("toolchains").join("llvm").join("prebuilt").join("windows-x86_64").join("bin"))
        .ok_or("no NDK under <sdk>\\ndk\\* (install the NDK side by side with the SDK)".into())
}

fn build_tools_dir(sdk: &Path) -> Result<PathBuf, String> {
    newest_versioned_dir(&sdk.join("build-tools"))
        .ok_or("no build-tools under <sdk>\\build-tools\\* (run sdkmanager 'build-tools;34.0.0')".into())
}

/// The compile-time `android.jar` of the highest installed platform.
fn android_jar(sdk: &Path) -> Result<PathBuf, String> {
    let platform = newest_versioned_dir(&sdk.join("platforms"))
        .ok_or("no platforms/android-* under the SDK (install the Android platform via sdkmanager)")?;
    let jar = platform.join("android.jar");
    if jar.is_file() {
        Ok(jar)
    } else {
        Err(format!("android.jar missing under {}", platform.display()))
    }
}

/// `kotlinc.bat` from PATH, else from Android Studio's bundled Kotlin plugin.
fn kotlinc() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(p) = from_path("kotlinc.bat") {
        candidates.push(p);
    }
    if let Ok(home) = std::env::var("KOTLIN_HOME") {
        candidates.push(PathBuf::from(&home).join("bin").join("kotlinc.bat"));
    }
    candidates.push(PathBuf::from(
        r"C:\Program Files\Android\Android Studio\plugins\Kotlin\kotlinc\bin\kotlinc.bat",
    ));
    first_existing(&candidates, "kotlinc.bat (PATH or Android Studio)")
}

/// The Kotlin compiler ships its standard library one level up from `bin`.
fn kotlin_stdlib() -> Result<PathBuf, String> {
    let kotlinc = kotlinc()?;
    let home = kotlinc.parent().unwrap_or(kotlinc.as_path()).parent().unwrap_or(kotlinc.as_path());
    let stdlib = home.join("lib").join("kotlin-stdlib.jar");
    if stdlib.is_file() {
        Ok(stdlib)
    } else {
        Err(format!("kotlin-stdlib.jar not found next to {}", kotlinc.display()))
    }
}

/// `keytool.exe` from the JDK, else from PATH.
fn keytool() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        candidates.push(PathBuf::from(&java_home).join("bin").join("keytool.exe"));
    }
    if let Some(p) = from_path("keytool.exe") {
        candidates.push(p);
    }
    first_existing(&candidates, "keytool.exe (set JAVA_HOME or put the JDK's bin on PATH)")
}

/// `jar.exe` from the JDK, else from PATH — used to add entries to the APK.
fn jar() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        candidates.push(PathBuf::from(&java_home).join("bin").join("jar.exe"));
    }
    if let Some(p) = from_path("jar.exe") {
        candidates.push(p);
    }
    first_existing(&candidates, "jar.exe (set JAVA_HOME or put the JDK's bin on PATH)")
}

/// `adb.exe` from the SDK's platform-tools, else from PATH.
fn adb() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(sdk) = sdk_dir() {
        candidates.push(sdk.join("platform-tools").join("adb.exe"));
    }
    if let Ok(home) = std::env::var("ANDROID_HOME") {
        candidates.push(PathBuf::from(&home).join("platform-tools").join("adb.exe"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(&local).join("Android").join("Sdk").join("platform-tools").join("adb.exe"));
    }
    if let Some(p) = from_path("adb.exe") {
        candidates.push(p);
    }
    first_existing(&candidates, "adb.exe (set ANDROID_HOME or put platform-tools on PATH)")
}

fn first_existing(candidates: &[PathBuf], what: &str) -> Result<PathBuf, String> {
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| format!("{what} not found"))
}

/// One external tool call with output captured; `what` names the step in errors.
fn run(cmd: &mut Command, what: &str) -> Result<String, String> {
    cmd.creation_flags(NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("{what}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{what} failed (exit {:?})\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Every tool the APK build needs, discovered once per invocation.
struct AndroidTools {
    clang: PathBuf,
    llvm_ar: PathBuf,
    llvm_strip: PathBuf,
    aapt2: PathBuf,
    d8: PathBuf,
    zipalign: PathBuf,
    apksigner: PathBuf,
    android_jar: PathBuf,
    kotlinc: PathBuf,
    kotlin_stdlib: PathBuf,
}

fn discover_tools() -> Result<AndroidTools, String> {
    let sdk = sdk_dir()?;
    let ndk_bin = ndk_bin_dir(&sdk)?;
    let build_tools = build_tools_dir(&sdk)?;
    Ok(AndroidTools {
        clang: first_existing(&[ndk_bin.join("aarch64-linux-android29-clang.cmd")], "NDK clang (aarch64-linux-android29-clang.cmd)")?,
        llvm_ar: first_existing(&[ndk_bin.join("llvm-ar.exe")], "NDK llvm-ar.exe")?,
        llvm_strip: first_existing(&[ndk_bin.join("llvm-strip.exe")], "NDK llvm-strip.exe")?,
        aapt2: first_existing(&[build_tools.join("aapt2.exe")], "SDK build-tools aapt2.exe")?,
        d8: first_existing(&[build_tools.join("d8.bat")], "SDK build-tools d8.bat")?,
        zipalign: first_existing(&[build_tools.join("zipalign.exe")], "SDK build-tools zipalign.exe")?,
        apksigner: first_existing(&[build_tools.join("apksigner.bat")], "SDK build-tools apksigner.bat")?,
        android_jar: android_jar(&sdk)?,
        kotlinc: kotlinc()?,
        kotlin_stdlib: kotlin_stdlib()?,
    })
}

// ---- commands ----

/// `udtk build -android [-forge]` — cross-compile, package, align, and sign
/// `target/android/release/unidtk-android.apk`. The Windows app is not
/// stopped: the Android build is fully independent of the desktop one.
pub fn build_android(root: &Path, jobs: Option<usize>, use_forge: bool) -> Result<String, String> {
    let tools = discover_tools()?;
    // 1. cross-compile the Rust library for aarch64
    let (driver_label, mut cargo) = if use_forge {
        let forge = crate::find_forge_exe(root)?;
        let mut c = Command::new(&forge);
        if std::env::var_os("FORGE_TURBO").is_none() {
            c.env("FORGE_TURBO", "true");
        }
        if let Some(home) = crate::forge_home_for(root) {
            c.env("FORGE_HOME", home);
        }
        ("forge", c)
    } else {
        ("cargo", Command::new("cargo"))
    };
    cargo
        .current_dir(root)
        .args(["build", "--release", "--manifest-path", "toolchain/Cargo.toml", "--target", "aarch64-linux-android", "--lib"])
        .env("CARGO_TARGET_DIR", root.join("target/android"))
        .env("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER", &tools.clang)
        .env("CC_aarch64_linux_android", &tools.clang)
        .env("AR_aarch64_linux_android", &tools.llvm_ar);
    if let Some(n) = jobs {
        cargo.env("CARGO_BUILD_JOBS", n.to_string());
    }
    let status = cargo.status().map_err(|e| format!("{driver_label} failed: {e}"))?;
    if !status.success() {
        return Err(format!("{driver_label} build for aarch64-linux-android failed"));
    }
    // 2. stage the native library and drop everything the loader never reads
    let so_src = root.join("target/android/aarch64-linux-android/release/libunidtk_android.so");
    if !so_src.is_file() {
        return Err(format!("{} is missing (build a cdylib named libunidtk_android first)", so_src.display()));
    }
    let staging = root.join("target/android/staging");
    let lib_dir = staging.join("lib").join("arm64-v8a");
    std::fs::create_dir_all(&lib_dir).map_err(|e| format!("{}: {e}", lib_dir.display()))?;
    let staged_so = lib_dir.join("libunidtk_android.so");
    std::fs::copy(&so_src, &staged_so)
        .map_err(|e| format!("cannot copy {}: {e}", so_src.display()))?;
    // `--strip-unneeded` keeps `.dynsym` — the only table the dynamic loader resolves
    // `JNI_OnLoad` through — and drops the non-dynamic tables that `--strip-debug` leaves behind.
    run(
        Command::new(&tools.llvm_strip).args(["--strip-unneeded"]).arg(&staged_so),
        "llvm-strip",
    )?;
    ensure_jni_on_load(&staged_so)?;
    // A bundled VPN core for Android is optional.
    let vpn_core = root.join("opt/singbox/android-arm64/libunidtk_vpn_core.so");
    if vpn_core.is_file() {
        std::fs::copy(&vpn_core, lib_dir.join("libunidtk_vpn_core.so"))
            .map_err(|e| format!("cannot copy {}: {e}", vpn_core.display()))?;
    }
    // 3. compile every .kt source against android.jar
    let mut kt_files = Vec::new();
    collect_kt(&root.join("core/rune/rune/android/src/main/java/dev/rune"), &mut kt_files);
    collect_kt(&root.join("toolchain/android/kotlin"), &mut kt_files);
    if kt_files.is_empty() {
        return Err("no .kt sources under core/rune/rune/android or toolchain/android/kotlin".into());
    }
    let classes_jar = staging.join("classes.jar");
    run(
        Command::new(&tools.kotlinc)
            .arg("-classpath")
            .arg(&tools.android_jar)
            .args(["-jvm-target", "17", "-d"])
            .arg(&classes_jar)
            .args(&kt_files),
        "kotlinc",
    )?;
    // 4. dex the compiled classes
    let dex_dir = staging.join("dex");
    let _ = std::fs::remove_dir_all(&dex_dir);
    std::fs::create_dir_all(&dex_dir).map_err(|e| format!("{}: {e}", dex_dir.display()))?;
    run(
        Command::new(&tools.d8)
            .args(["--min-api", "29", "--lib"])
            .arg(&tools.android_jar)
            .arg("--output")
            .arg(&dex_dir)
            .arg(&classes_jar)
            .arg(&tools.kotlin_stdlib),
        "d8",
    )?;
    // 5. compile and link the resources into a base APK
    let res_zip = staging.join("res.zip");
    run(
        Command::new(&tools.aapt2).args(["compile", "--dir"]).arg(root.join("toolchain/android/res")).arg("-o").arg(&res_zip),
        "aapt2 compile",
    )?;
    let unaligned = staging.join("unaligned.apk");
    let _ = std::fs::remove_file(&unaligned);
    run(
        Command::new(&tools.aapt2)
            .args(["link", "-I"])
            .arg(&tools.android_jar)
            .arg("--manifest")
            .arg(root.join("toolchain/android/AndroidManifest.xml"))
            .args(["--min-sdk-version", "29", "--target-sdk-version", "36", "-o"])
            .arg(&unaligned)
            .arg(&res_zip),
        "aapt2 link",
    )?;
    // 6. pack classes*.dex and lib/arm64-v8a into the APK with DEFLATE (`jar ufM`): the dex and
    // the native libraries shrink by roughly half, and `android:extractNativeLibs="true"` lets the
    // installer unpack them, so they no longer have to be stored. `jar uf` only rewrites the
    // entries named here, so `resources.arsc` keeps the uncompressed form `aapt2 link` wrote —
    // Android 11+ refuses to install an APK whose `resources.arsc` is compressed.
    let mut dex_names: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dex_dir).map_err(|e| format!("{}: {e}", dex_dir.display()))?.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("dex") {
            let name = entry.file_name().to_string_lossy().to_string();
            std::fs::copy(&p, staging.join(&name))
                .map_err(|e| format!("copy {}: {e}", p.display()))?;
            dex_names.push(name);
        }
    }
    dex_names.sort();
    if dex_names.is_empty() {
        return Err(format!("d8 produced no .dex files in {}", dex_dir.display()));
    }
    let mut jar_cmd = Command::new(jar()?);
    jar_cmd.current_dir(&staging).args(["ufM"]).arg(&unaligned);
    for dex in &dex_names {
        jar_cmd.arg(dex);
    }
    jar_cmd.arg("lib");
    run(&mut jar_cmd, "jar ufM")?;
    // 7. align the stored entries: 4 bytes for `resources.arsc`, 16 KiB for a native library the
    // packaging check ever finds stored, then prove the packaging before signing.
    let aligned = staging.join("aligned.apk");
    run(
        Command::new(&tools.zipalign).args(["-f", "-P", "16", "4"]).arg(&unaligned).arg(&aligned),
        "zipalign",
    )?;
    let packaging = verify_apk_packaging(&aligned)?;
    // 8. sign with the configured release keystore (CI) or local debug keystore
    let custom_ks = std::env::var_os("UNIDTK_ANDROID_KEYSTORE").filter(|v| !v.is_empty());
    let (keystore, ks_pass, key_pass, key_alias) = match custom_ks {
        Some(path) => (
            PathBuf::from(path),
            std::env::var("UNIDTK_ANDROID_KEYSTORE_PASS").unwrap_or_else(|_| "android".into()),
            std::env::var("UNIDTK_ANDROID_KEY_PASS").unwrap_or_else(|_| "android".into()),
            std::env::var("UNIDTK_ANDROID_KEY_ALIAS").ok().filter(|v| !v.is_empty()),
        ),
        None => {
            let ks = root.join("target/android/debug.keystore");
            ensure_keystore(&ks)?;
            (ks, "android".into(), "android".into(), None)
        }
    };
    let release_apk = root.join("target/android/release/unidtk-android.apk");
    let release_dir = release_apk.parent().unwrap_or(Path::new(".")).to_path_buf();
    std::fs::create_dir_all(&release_dir).map_err(|e| format!("{}: {e}", release_dir.display()))?;
    let mut sign_cmd = Command::new(&tools.apksigner);
    sign_cmd
        .args(["sign", "--ks"])
        .arg(&keystore)
        .args(["--ks-pass", &format!("pass:{ks_pass}"), "--key-pass", &format!("pass:{key_pass}")]);
    if let Some(alias) = key_alias {
        sign_cmd.args(["--ks-key-alias", &alias]);
    }
    sign_cmd.arg("--out").arg(&release_apk).arg(&aligned);
    run(&mut sign_cmd, "apksigner sign")?;
    // 9. report the result
    let size_mb = std::fs::metadata(&release_apk).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0);
    let sha256 = crate::sha256_of(&release_apk).unwrap_or_default();
    Ok(format!(
        "Android APK: {} ({:.1} MB, sha256 {sha256})\n{packaging}\ninstall with: udtk run -android",
        release_apk.display(),
        size_mb
    ))
}

/// Proves the stripped library still exports `JNI_OnLoad`, the one symbol ART needs to start the
/// Rune host. It lives in `.dynstr`, so it must survive `llvm-strip --strip-unneeded`; a library
/// that lost it loads and then never starts, which is a blank screen with no error.
fn ensure_jni_on_load(library: &Path) -> Result<(), String> {
    const JNI_ON_LOAD: &[u8] = b"JNI_OnLoad";
    let bytes = std::fs::read(library).map_err(|e| format!("{}: {e}", library.display()))?;
    if !bytes.windows(JNI_ON_LOAD.len()).any(|window| window == JNI_ON_LOAD) {
        return Err(format!(
            "{} no longer names JNI_OnLoad after stripping: ART would load it and never start the host",
            library.display()
        ));
    }
    Ok(())
}

// ---- APK packaging ----

const ZIP_LOCAL_HEADER: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
const ZIP_CENTRAL_HEADER: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const ZIP_END_RECORD: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];

/// One entry of a zip central directory: how it is packed and where its bytes start.
struct ZipEntry {
    name: String,
    /// 0 = stored, 8 = deflated.
    method: u16,
    size: u64,
    compressed_size: u64,
    data_offset: u64,
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    bytes
        .get(at..at + 2)
        .map(|slice| u16::from_le_bytes([slice[0], slice[1]]))
        .ok_or_else(|| format!("truncated zip: no u16 at {at}"))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
        .ok_or_else(|| format!("truncated zip: no u32 at {at}"))
}

/// Reads every central-directory entry of a zip archive.
///
/// The build owns the packaging (`jar`, then `zipalign`), so the only way to know what the
/// installer will see is to read the archive back: this parses the end record, the central
/// directory, and each local header for the real payload offset.
fn zip_entries(bytes: &[u8]) -> Result<Vec<ZipEntry>, String> {
    let end = (0..=bytes.len().saturating_sub(ZIP_END_RECORD.len()))
        .rev()
        .find(|&at| bytes[at..].starts_with(&ZIP_END_RECORD))
        .ok_or("no zip end-of-central-directory record")?;
    let count = u16_at(bytes, end + 10)? as usize;
    let mut offset = u32_at(bytes, end + 16)? as usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if !bytes.get(offset..).is_some_and(|tail| tail.starts_with(&ZIP_CENTRAL_HEADER)) {
            return Err(format!("no zip central directory entry at {offset}"));
        }
        let method = u16_at(bytes, offset + 10)?;
        let compressed_size = u32_at(bytes, offset + 20)? as u64;
        let size = u32_at(bytes, offset + 24)? as u64;
        let name_len = u16_at(bytes, offset + 28)? as usize;
        let extra_len = u16_at(bytes, offset + 30)? as usize;
        let comment_len = u16_at(bytes, offset + 32)? as usize;
        let local = u32_at(bytes, offset + 42)? as usize;
        let name = String::from_utf8_lossy(
            bytes
                .get(offset + 46..offset + 46 + name_len)
                .ok_or("truncated zip entry name")?,
        )
        .to_string();
        if !bytes.get(local..).is_some_and(|tail| tail.starts_with(&ZIP_LOCAL_HEADER)) {
            return Err(format!("{name}: no zip local header at {local}"));
        }
        // The payload starts past the local header's own name and extra field, not the central
        // one's: a stored entry is only 4-byte aligned if this offset is.
        let data_offset = (local + 30 + u16_at(bytes, local + 26)? as usize + u16_at(bytes, local + 28)? as usize) as u64;
        entries.push(ZipEntry { name, method, size, compressed_size, data_offset });
        offset += 46 + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

/// The packaging Android actually refuses or accepts, checked on the entries themselves.
///
/// Android 11+ will not install an APK whose `resources.arsc` is compressed or not 4-byte
/// aligned; the dex and the native libraries are the entries worth deflating, because they are
/// half the download and the installer unpacks them anyway (`extractNativeLibs="true"`).
fn check_packaging(entries: &[ZipEntry]) -> Result<String, String> {
    let arsc = entries
        .iter()
        .find(|entry| entry.name == "resources.arsc")
        .ok_or("resources.arsc is missing from the APK")?;
    if arsc.method != 0 {
        return Err("resources.arsc is compressed; Android 11+ refuses to install such an APK".into());
    }
    if arsc.data_offset % 4 != 0 {
        return Err(format!(
            "resources.arsc sits at offset {}, which is not 4-byte aligned",
            arsc.data_offset
        ));
    }
    let mut deflated = 0usize;
    let mut packed = 0u64;
    let mut unpacked = 0u64;
    for entry in entries {
        if entry.method == 8 {
            deflated += 1;
        }
        packed += entry.compressed_size;
        unpacked += entry.size;
        // `jar` writes `lib/` and `lib/arm64-v8a/` as stored directory entries with no payload.
        if entry.name.ends_with('/') {
            continue;
        }
        let loadable = (entry.name.starts_with("classes") && entry.name.ends_with(".dex"))
            || entry.name.starts_with("lib/");
        if loadable && entry.method != 8 {
            return Err(format!(
                "{} is stored uncompressed ({:.1} MB); `jar ufM` should have deflated it",
                entry.name,
                entry.size as f64 / (1024.0 * 1024.0)
            ));
        }
    }
    Ok(format!(
        "packaging: resources.arsc stored at offset {} (4-byte aligned), {deflated} deflated entries, {:.1} MB packed from {:.1} MB",
        arsc.data_offset,
        packed as f64 / (1024.0 * 1024.0),
        unpacked as f64 / (1024.0 * 1024.0)
    ))
}

/// Reads an APK back and gives the packaging verdict, so a bad archive fails here instead of on
/// the tablet.
fn verify_apk_packaging(apk: &Path) -> Result<String, String> {
    let bytes = std::fs::read(apk).map_err(|e| format!("{}: {e}", apk.display()))?;
    check_packaging(&zip_entries(&bytes)?)
}

/// Generates the debug keystore once (`target/android/debug.keystore`), reused
/// for every later signing run.
fn ensure_keystore(keystore: &Path) -> Result<(), String> {
    if keystore.is_file() {
        return Ok(());
    }
    if let Some(parent) = keystore.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    run(
        Command::new(keytool()?)
            .args(["-genkeypair", "-keystore"])
            .arg(keystore)
            .args([
                "-alias", "androiddebugkey",
                "-keyalg", "RSA",
                "-keysize", "2048",
                "-validity", "10000",
                "-storepass", "android",
                "-keypass", "android",
                "-dname", "CN=UniDTK Debug,O=UniDTK,C=US",
            ]),
        "keytool -genkeypair",
    )?;
    Ok(())
}

/// `udtk run -android` — install the signed APK and start the launcher.
pub fn run_android() -> Result<String, String> {
    let adb = adb()?;
    let apk = default_apk();
    run(&mut Command::new(&adb).args(["install", "-r"]).arg(&apk), "adb install -r")?;
    run(
        &mut Command::new(&adb).args(["shell", "am", "start", "-n", "com.unidtk.launcher/.UniDtkLauncherActivity"]),
        "adb shell am start",
    )?;
    Ok(format!("installed {} and started the launcher", apk.display()))
}

/// `udtk logs -android` — dump the device log filtered to the app's tags.
///
/// The tag filter is the fast path. When it comes back empty — a renamed tag, or a ROM that
/// silences an app's own tag — the launcher's process id is resolved and its lines are dumped
/// instead, so the command never answers with an empty page while the application is logging.
pub fn logs_android(limit: u64) -> Result<String, String> {
    let adb = adb()?;
    let tagged = run(
        Command::new(&adb).args([
            "logcat", "-d", "-t", &limit.to_string(), "-s",
            "Rune:V", "UniDTK:V", "UniDtkBridge:V", "UniDtkVpnService:V",
            "UniDtkMediaService:V", "AndroidRuntime:E",
        ]),
        "adb logcat",
    )?;
    if tagged.lines().any(|line| !line.trim().is_empty()) {
        return Ok(tagged);
    }
    let pid = run(
        Command::new(&adb).args(["shell", "pidof", "com.unidtk.launcher"]),
        "adb shell pidof",
    )
    .map(|out| out.trim().to_string())
    .unwrap_or_default();
    if pid.is_empty() {
        return Ok(tagged);
    }
    let by_pid = run(
        Command::new(&adb).args(["logcat", "-d", "-t", &limit.to_string(), "--pid", &pid]),
        "adb logcat --pid",
    )?;
    if by_pid.lines().any(|line| !line.trim().is_empty()) {
        return Ok(by_pid);
    }
    Ok(format!(
        "no log records for com.unidtk.launcher (pid {pid}) in the current buffers.\n\
         The device log rotates fast and clears on reboot: start the launcher, then read again —\n\
         `adb logcat -c` wipes it, `udtk logs -android --limit 2000` reads more."
    ))
}

/// `udtk shot -android` — capture the device screen over adb into a PNG.
/// Argument parsing mirrors the native host shot: an optional positional path
/// (or `--output path`), plus `--json` / `-q` switches; `args[0]` is skipped.
pub fn shot_android(args: &[String]) -> Result<String, String> {
    let adb = adb()?;
    let (path, json) = parse_shot_args(args)?;
    let mut dest = path.unwrap_or_else(|| {
        crate::resolve_screenshot_dir().join(format!("unidtk-android-{}.png", crate::local_timestamp_string()))
    });
    if dest.extension().is_none() {
        dest.set_extension("png");
    }
    if dest.is_relative() {
        dest = std::env::current_dir().map_err(|e| e.to_string())?.join(dest);
    }
    let out = Command::new(&adb)
        .args(["exec-out", "screencap", "-p"])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("adb exec-out screencap -p: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "adb exec-out screencap -p failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if !out.stdout.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Err(format!("adb returned {} bytes that are not a PNG (is the device screen on?)", out.stdout.len()));
    }
    std::fs::write(&dest, &out.stdout).map_err(|e| format!("{}: {e}", dest.display()))?;
    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "platform": "android",
            "path": dest.display().to_string(),
            "bytes": out.stdout.len(),
        }))
        .map_err(|e| e.to_string());
    }
    Ok(dest.display().to_string())
}

/// Shot argument walk shared by the parser and its tests: an optional output
/// path (`--output path` or one positional), plus `--json` / `-q` switches.
fn parse_shot_args(args: &[String]) -> Result<(Option<PathBuf>, bool), String> {
    let mut path: Option<PathBuf> = None;
    let mut json = false;
    let mut index = 1; // args[0] is the `shot` command itself
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "-q" | "--quiet" => {}
            "--output" | "-o" => {
                index += 1;
                path = args.get(index).map(PathBuf::from);
            }
            option if option.starts_with('-') => return Err(format!("unknown shot option: {option}")),
            value => {
                if path.replace(PathBuf::from(value)).is_some() {
                    return Err("shot accepts one output path".into());
                }
            }
        }
        index += 1;
    }
    Ok((path, json))
}

/// The APK produced by `udtk build -android`, relative to the checkout.
fn default_apk() -> PathBuf {
    match crate::find_repo_root() {
        Some(root) => root.join("target/android/release/unidtk-android.apk"),
        None => PathBuf::from("target/android/release/unidtk-android.apk"),
    }
}

/// Recursive `.kt` collector.
fn collect_kt(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_kt(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("kt") {
            out.push(path);
        }
    }
}

/// `where.exe` lookup for a tool on PATH.
fn from_path(tool: &str) -> Option<PathBuf> {
    let out = Command::new("where.exe")
        .arg(tool)
        .creation_flags(NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_key_orders_numerically() {
        assert!(version_key("9.0") < version_key("10.0"));
        assert_eq!(version_key("34.0.0"), vec![34, 0, 0]);
        assert_eq!(version_key("26.1.10909125"), vec![26, 1, 10909125]);
    }

    #[test]
    fn newest_versioned_dir_picks_the_highest_version() {
        let base = std::env::temp_dir().join(format!("udtk-ndk-test-{}", std::process::id()));
        for name in ["7.0.1", "12.4.0", "9.9.9"] {
            std::fs::create_dir_all(base.join(name)).unwrap();
        }
        let newest = newest_versioned_dir(&base).unwrap();
        assert_eq!(newest.file_name().unwrap().to_string_lossy(), "12.4.0");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shot_args_parse_path_output_and_json() {
        let s = |list: &[&str]| list.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let (path, json) = parse_shot_args(&s(&["shot", "--json", "-o", "out.png"])).unwrap();
        assert_eq!(path.as_deref(), Some(Path::new("out.png")));
        assert!(json);
        let (path, json) = parse_shot_args(&s(&["shot", "raw.png"])).unwrap();
        assert_eq!(path.as_deref(), Some(Path::new("raw.png")));
        assert!(!json);
        let (path, json) = parse_shot_args(&s(&["shot"])).unwrap();
        assert!(path.is_none() && !json);
        assert!(parse_shot_args(&s(&["shot", "--unknown"])).is_err());
        assert!(parse_shot_args(&s(&["shot", "a.png", "b.png"])).is_err());
    }

    /// A minimal zip with one local header per entry (a 3-byte extra field forces the payload
    /// offset away from the plain header size, as a real `aapt2` archive does).
    fn build_zip(entries: &[(&str, u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        let mut central = Vec::new();
        for (name, method, data) in entries {
            let local = body.len() as u32;
            body.extend_from_slice(&ZIP_LOCAL_HEADER);
            body.extend_from_slice(&[20, 0, 0, 0]); // version needed, flags
            body.extend_from_slice(&method.to_le_bytes());
            body.extend_from_slice(&[0; 8]); // time, date, crc
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            body.extend_from_slice(&(name.len() as u16).to_le_bytes());
            body.extend_from_slice(&3u16.to_le_bytes());
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(&[1, 2, 3]);
            body.extend_from_slice(data);
            central.extend_from_slice(&ZIP_CENTRAL_HEADER);
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0]); // made by, needed, flags
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 8]); // time, date, crc
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&3u16.to_le_bytes()); // extra length
            central.extend_from_slice(&0u16.to_le_bytes()); // comment length
            central.extend_from_slice(&0u16.to_le_bytes()); // first disk
            central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
            central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
            central.extend_from_slice(&local.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
            central.extend_from_slice(&[1, 2, 3]);
        }
        let central_offset = body.len() as u32;
        let central_size = central.len() as u32;
        body.extend_from_slice(&central);
        body.extend_from_slice(&ZIP_END_RECORD);
        body.extend_from_slice(&[0, 0, 0, 0]); // this disk, central directory disk
        body.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        body.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        body.extend_from_slice(&central_size.to_le_bytes());
        body.extend_from_slice(&central_offset.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes()); // comment length
        body
    }

    #[test]
    fn zip_entries_reads_methods_and_payload_offsets() {
        let zip = build_zip(&[("resources.arsc", 0, &[0u8; 16]), ("classes.dex", 8, &[1, 2, 3, 4])]);
        let entries = zip_entries(&zip).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!((entries[0].name.as_str(), entries[0].method), ("resources.arsc", 0));
        assert_eq!((entries[1].name.as_str(), entries[1].method), ("classes.dex", 8));
        // 30 header bytes + 14 name bytes + 3 extra bytes: the payload of the first entry.
        assert_eq!(entries[0].data_offset, 47);
        assert_eq!(entries[1].size, 4);
        assert!(zip_entries(&zip[..40]).is_err(), "a truncated archive is an error, not an empty list");
    }

    #[test]
    fn packaging_rejects_a_compressed_or_misaligned_arsc_and_a_stored_dex() {
        let entry = |name: &str, method: u16, data_offset: u64| ZipEntry {
            name: name.to_string(),
            method,
            size: 1024,
            compressed_size: 512,
            data_offset,
        };
        let good = [entry("resources.arsc", 0, 4096), entry("classes.dex", 8, 0), entry("lib/arm64-v8a/a.so", 8, 0)];
        assert!(check_packaging(&good).unwrap().contains("4-byte aligned"));
        // `jar` writes the `lib/` directories stored and payload-free; that must not be a failure.
        let with_dirs = [
            entry("resources.arsc", 0, 4096),
            entry("classes.dex", 8, 0),
            entry("lib/", 0, 0),
            entry("lib/arm64-v8a/", 0, 0),
            entry("lib/arm64-v8a/a.so", 8, 0),
        ];
        assert!(check_packaging(&with_dirs).is_ok());
        let compressed = [entry("resources.arsc", 8, 4096), entry("classes.dex", 8, 0)];
        assert!(check_packaging(&compressed).is_err());
        let misaligned = [entry("resources.arsc", 0, 4097), entry("classes.dex", 8, 0)];
        assert!(check_packaging(&misaligned).is_err());
        let stored_dex = [entry("resources.arsc", 0, 4096), entry("classes.dex", 0, 0)];
        assert!(check_packaging(&stored_dex).is_err());
        assert!(check_packaging(&[entry("classes.dex", 8, 0)]).is_err(), "a missing resources.arsc is an error");
    }
}
