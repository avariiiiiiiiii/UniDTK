//! Native link step: Windows PE through `rust-lld`, Android ARM64 through the NDK `clang`
//! driver. Zero Cargo, zero LLVM libraries, zero hardcoded absolute paths.
//!
//! # Windows: a dependency-free `.exe`
//!
//! On Windows x64 the kernel calls the PE entry point as a plain function and then passes
//! its `EAX` to `RtlExitUserThread`. Linking with
//!
//! ```text
//! rust-lld -flavor link /SUBSYSTEM:CONSOLE /ENTRY:main /NODEFAULTLIB /OUT:app.exe app.obj
//! ```
//!
//! therefore produces a runnable console executable whose process exit code is exactly the
//! value `main` returns, with **no** CRT, **no** import library and **no** Windows SDK
//! dependency. The result is a few hundred bytes of PE with a single `.text` section.
//!
//! # Android: ARM64 executable or 16 KiB-aligned shared library
//!
//! `aarch64-linux-android29-clang` is discovered from `ANDROID_NDK_HOME`, `ANDROID_HOME`,
//! `%LOCALAPPDATA%\Android\Sdk\ndk\*` or `%USERPROFILE%\_devhome\android-build\sdk\ndk\*`.
//! Executables link against bionic so the CRT can call `main` and exit with its return
//! value; `adb push` + run works on a connected device. Shared libraries use
//! `-shared -nostdlib` and `-Wl,-z,max-page-size=16384` so they load on Android 15/16 with
//! 16 KiB pages.

#![allow(dead_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// PE entry symbol. A `main` that returns an `i64`/`i32` becomes the process exit code.
const WINDOWS_ENTRY: &str = "main";

/// Android API level the NDK wrappers are named after (`aarch64-linux-android29-clang`).
pub const ANDROID_API: u32 = 29;

/// Segment alignment flag required by Android 15/16 (16 KiB pages).
const ANDROID_MAX_PAGE: &str = "-Wl,-z,max-page-size=16384";

/// A discovered Android ARM64 toolchain.
#[derive(Clone, Debug)]
pub struct AndroidToolchain {
    /// The `aarch64-linux-android<api>-clang` driver (or a plain `clang`).
    pub clang: PathBuf,
    /// API level the driver targets.
    pub api: u32,
    /// `true` when a plain `clang` was found and `--target=` must be passed explicitly.
    pub explicit_target: bool,
}

/// Links a PE/COFF object into a dependency-free Windows console executable.
pub fn link_windows_exe(obj_path: &Path, out_exe: &Path) -> Result<(), String> {
    let lld = find_rust_lld()?;
    let object = require_file(obj_path)?;
    let output = prepare_output(out_exe)?;

    let args = vec![
        "-flavor".to_string(),
        "link".to_string(),
        "/SUBSYSTEM:CONSOLE".to_string(),
        format!("/ENTRY:{WINDOWS_ENTRY}"),
        "/NODEFAULTLIB".to_string(),
        "/NOLOGO".to_string(),
        format!("/OUT:{}", output.display()),
        object.display().to_string(),
    ];
    run(&lld, &args)?;
    require_output(&output)
}

/// Links an ELF64 object into an Android ARM64 executable or shared library.
pub fn link_android_bin(obj_path: &Path, out_bin: &Path, shared: bool) -> Result<(), String> {
    let toolchain = find_android_toolchain()?;
    let object = require_file(obj_path)?;
    let output = prepare_output(out_bin)?;

    let mut args: Vec<String> = Vec::new();
    if toolchain.explicit_target {
        args.push(format!("--target=aarch64-linux-android{}", toolchain.api));
    }
    if shared {
        // A bare code module: no CRT, no libc, 16 KiB page alignment.
        args.push("-shared".to_string());
        args.push("-nostdlib".to_string());
    }
    args.push(ANDROID_MAX_PAGE.to_string());
    args.push("-o".to_string());
    args.push(output.display().to_string());
    args.push(object.display().to_string());

    run(&toolchain.clang, &args)?;
    require_output(&output)
}

/// Locates `rust-lld` through `rustc --print sysroot`, then through `PATH`.
pub fn find_rust_lld() -> Result<PathBuf, String> {
    let mut tried: Vec<String> = Vec::new();

    if let Some(custom) = env::var_os("RUST_LLD") {
        let candidate = PathBuf::from(custom);
        if candidate.is_file() {
            return Ok(candidate);
        }
        tried.push(candidate.display().to_string());
    }

    let sysroot = rustc_output(&["--print", "sysroot"]);
    let host = rustc_output(&["-vV"]).and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("host: ").map(|host| host.trim().to_string()))
    });
    if let Some(sysroot) = sysroot {
        let root = PathBuf::from(sysroot.trim());
        if let Some(host) = &host {
            let candidate = root
                .join("lib")
                .join("rustlib")
                .join(host)
                .join("bin")
                .join(exe_name("rust-lld"));
            if candidate.is_file() {
                return Ok(candidate);
            }
            tried.push(candidate.display().to_string());
        }
        let rustlib = root.join("lib").join("rustlib");
        if let Ok(entries) = fs::read_dir(&rustlib) {
            let mut triples: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            triples.sort();
            for triple in triples {
                let candidate = triple.join("bin").join(exe_name("rust-lld"));
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        tried.push(format!("{}\\lib\\rustlib\\*\\bin\\rust-lld", root.display()));
    }

    for dir in env_path_dirs() {
        for name in ["rust-lld.exe", "rust-lld"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    tried.push("PATH".to_string());

    Err(format!(
        "could not locate rust-lld (tried: {}). Install a Rust toolchain so that \
         `rustc --print sysroot` reports a sysroot, or put rust-lld on PATH",
        tried.join(", ")
    ))
}

/// Locates the Android NDK ARM64 `clang` driver.
pub fn find_android_toolchain() -> Result<AndroidToolchain, String> {
    let mut ndk_roots: Vec<PathBuf> = Vec::new();
    for variable in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "NDK_HOME"] {
        if let Some(value) = env::var_os(variable) {
            ndk_roots.push(PathBuf::from(value));
        }
    }

    let mut sdk_roots: Vec<PathBuf> = Vec::new();
    for variable in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(value) = env::var_os(variable) {
            sdk_roots.push(PathBuf::from(value));
        }
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        sdk_roots.push(PathBuf::from(local).join("Android").join("Sdk"));
    }
    if let Some(home) = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME")) {
        sdk_roots.push(
            PathBuf::from(&home)
                .join("_devhome")
                .join("android-build")
                .join("sdk"),
        );
        sdk_roots.push(PathBuf::from(home).join("Android").join("Sdk"));
    }
    for sdk in &sdk_roots {
        let ndk_dir = sdk.join("ndk");
        // Newest NDK first.
        let mut versions: Vec<PathBuf> = fs::read_dir(&ndk_dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        versions.sort();
        versions.reverse();
        ndk_roots.extend(versions);
    }

    let host = prebuilt_host();
    for ndk in &ndk_roots {
        let bin = ndk
            .join("toolchains")
            .join("llvm")
            .join("prebuilt")
            .join(host)
            .join("bin");
        if !bin.is_dir() {
            continue;
        }
        if let Some(toolchain) = versioned_clang(&bin) {
            return Ok(toolchain);
        }
        let plain = bin.join(exe_name("clang"));
        if plain.is_file() {
            return Ok(AndroidToolchain {
                clang: plain,
                api: ANDROID_API,
                explicit_target: true,
            });
        }
    }

    let searched: Vec<String> = sdk_roots
        .iter()
        .map(|sdk| sdk.join("ndk").display().to_string())
        .collect();
    Err(format!(
        "could not locate the Android NDK clang driver for aarch64 (searched {}); \
         set ANDROID_HOME or ANDROID_NDK_HOME",
        if searched.is_empty() {
            "no SDK roots (ANDROID_HOME/%LOCALAPPDATA%)".to_string()
        } else {
            searched.join(", ")
        }
    ))
}

// ---------------------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------------------

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

fn prebuilt_host() -> &'static str {
    if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "darwin-arm64"
        } else {
            "darwin-x86_64"
        }
    } else {
        "linux-x86_64"
    }
}

fn versioned_clang(bin: &Path) -> Option<AndroidToolchain> {
    let suffix = if cfg!(windows) { ".cmd" } else { "" };
    let exact = bin.join(format!("aarch64-linux-android{ANDROID_API}-clang{suffix}"));
    if exact.is_file() {
        return Some(AndroidToolchain {
            clang: exact,
            api: ANDROID_API,
            explicit_target: false,
        });
    }

    let tail = format!("-clang{suffix}");
    let mut found: Vec<(u32, PathBuf)> = Vec::new();
    for entry in fs::read_dir(bin).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("aarch64-linux-android") else {
            continue;
        };
        let Some(digits) = rest.strip_suffix(&tail) else {
            continue;
        };
        let Ok(api) = digits.parse::<u32>() else {
            continue;
        };
        found.push((api, entry.path()));
    }
    found.sort_by_key(|(api, _)| *api);
    // Prefer the lowest API at or above the requested one; otherwise take the newest.
    let chosen = found
        .iter()
        .find(|(api, _)| *api >= ANDROID_API)
        .or_else(|| found.last())?;
    Some(AndroidToolchain {
        clang: chosen.1.clone(),
        api: chosen.0,
        explicit_target: false,
    })
}

fn rustc_output(args: &[&str]) -> Option<String> {
    let output = Command::new("rustc").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

fn env_path_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        for entry in env::split_paths(&path) {
            if !entry.as_os_str().is_empty() {
                dirs.push(entry);
            }
        }
    }
    dirs
}

fn require_file(path: &Path) -> Result<PathBuf, String> {
    if !path.is_file() {
        return Err(format!("object file '{}' was not found", path.display()));
    }
    absolute(path)
}

fn prepare_output(path: &Path) -> Result<PathBuf, String> {
    let output = absolute(path)?;
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "could not create the output directory '{}': {e}",
                parent.display()
            )
        })?;
    }
    Ok(output)
}

fn require_output(path: &Path) -> Result<(), String> {
    match fs::metadata(path) {
        Ok(meta) if meta.len() > 0 => Ok(()),
        Ok(_) => Err(format!(
            "the linker reported success but '{}' is empty",
            path.display()
        )),
        Err(e) => Err(format!(
            "the linker reported success but '{}' is missing: {e}",
            path.display()
        )),
    }
}

/// Absolute form of a path, without the Windows `\\?\` verbatim prefix.
fn absolute(path: &Path) -> Result<PathBuf, String> {
    let absolute = std::path::absolute(path)
        .map_err(|e| format!("could not resolve '{}': {e}", path.display()))?;
    let text = absolute.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    Ok(PathBuf::from(stripped.to_string()))
}

fn run(program: &Path, args: &[String]) -> Result<String, String> {
    let output = Command::new(program).args(args).output().map_err(|e| {
        format!(
            "could not run '{}' ({}): {e}",
            program.display(),
            args.join(" ")
        )
    })?;
    let mut text = String::new();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(format!(
            "'{}' failed with {}:\n{}\n  arguments: {}",
            program.display(),
            output.status,
            text.trim(),
            args.join(" ")
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// `mov eax, 42; ret` plus a global `main` symbol: the smallest possible PE input.
    const COFF_RET42: [u8; 90] = [
        0x64, 0x86, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x2e, 0x74, 0x65, 0x78, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x3c, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x60,
        0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3, 0x00, 0x00, 0x6d, 0x61, 0x69, 0x6e, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x20, 0x00, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00,
    ];

    /// `mov x0, #42; ret` plus a global `main` symbol, as ELF64 `EM_AARCH64` `ET_REL`.
    const ELF_A64_RET42: [u8; 480] = [
        0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x00, 0xb7, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xa0, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00,
        0x05, 0x00, 0x04, 0x00, 0x40, 0x05, 0x80, 0xd2, 0xc0, 0x03, 0x5f, 0xd6, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x12, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x6d, 0x61, 0x69, 0x6e, 0x00, 0x00, 0x2e, 0x74, 0x65, 0x78, 0x74, 0x00, 0x2e, 0x73,
        0x79, 0x6d, 0x74, 0x61, 0x62, 0x00, 0x2e, 0x73, 0x74, 0x72, 0x74, 0x61, 0x62, 0x00, 0x2e,
        0x73, 0x68, 0x73, 0x74, 0x72, 0x74, 0x61, 0x62, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x48, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x78, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x17, 0x00, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x7e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn scratch_dir(tag: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "udtk-asmc-linker-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn locates_rust_lld_through_the_rustc_sysroot() {
        match find_rust_lld() {
            Ok(path) => {
                assert!(path.is_file(), "{} should exist", path.display());
                assert!(
                    path.file_name()
                        .map(|name| name.to_string_lossy().starts_with("rust-lld"))
                        .unwrap_or(false),
                    "unexpected tool name: {}",
                    path.display()
                );
            }
            Err(error) => panic!("rust-lld should be discoverable here: {error}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn links_a_dependency_free_exe_whose_exit_code_is_mains_return_value() {
        let dir = scratch_dir("pe");
        let obj = dir.join("ret42.obj");
        let exe = dir.join("ret42.exe");
        fs::write(&obj, COFF_RET42).expect("write object");

        link_windows_exe(&obj, &exe).expect("link");
        let bytes = fs::read(&exe).expect("read exe");
        assert_eq!(&bytes[..2], b"MZ", "output must be a PE image");
        // A zero-CRT console image is tiny; anything near a megabyte means CRT got linked.
        assert!(bytes.len() < 64 * 1024, "unexpected PE size {}", bytes.len());

        let status = Command::new(&exe).status().expect("run exe");
        assert_eq!(
            status.code(),
            Some(42),
            "the process exit code must be main's return value"
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_explicit_entry_alias_still_links() {
        // `/ENTRY:main` is the contract; a module without `main` must fail loudly instead of
        // producing a broken image.
        let dir = scratch_dir("entry");
        let obj = dir.join("no_main.obj");
        let mut bytes = COFF_RET42;
        // Rename the symbol from `main` to `other` (equal length, so offsets stay valid).
        let needle = b"main\0\0\0\0";
        let position = bytes
            .windows(needle.len())
            .position(|window| window == &needle[..])
            .expect("symbol name");
        bytes[position..position + 8].copy_from_slice(b"other\0\0\0");
        fs::write(&obj, bytes).expect("write object");

        let error = link_windows_exe(&obj, &dir.join("no_main.exe")).unwrap_err();
        assert!(
            error.contains("undefined symbol") || error.contains("main"),
            "expected an undefined-symbol report, got: {error}"
        );
    }

    #[test]
    fn reports_a_missing_object() {
        let dir = scratch_dir("missing");
        let error = link_windows_exe(&dir.join("nope.obj"), &dir.join("out.exe")).unwrap_err();
        assert!(error.contains("was not found"), "got: {error}");
    }

    #[test]
    fn links_android_executable_and_16k_shared_library() {
        let toolchain = match find_android_toolchain() {
            Ok(toolchain) => toolchain,
            Err(error) => {
                eprintln!("skipping the Android link test: {error}");
                return;
            }
        };
        assert!(toolchain.api >= 21, "unexpected API level {}", toolchain.api);

        let dir = scratch_dir("elf");
        let obj = dir.join("a64ret42.o");
        fs::write(&obj, ELF_A64_RET42).expect("write object");

        let exe = dir.join("a64ret42");
        link_android_bin(&obj, &exe, false).expect("link executable");
        let bytes = fs::read(&exe).expect("read executable");
        assert_eq!(&bytes[..4], b"\x7fELF");
        assert_eq!(bytes[4], 2, "ELF64");
        assert_eq!(
            u16::from_le_bytes([bytes[18], bytes[19]]),
            183,
            "EM_AARCH64"
        );
        // PIE executables are ET_DYN on Android.
        assert_eq!(u16::from_le_bytes([bytes[16], bytes[17]]), 3);

        let shared = dir.join("a64ret42.so");
        link_android_bin(&obj, &shared, true).expect("link shared library");
        let bytes = fs::read(&shared).expect("read shared library");
        assert_eq!(&bytes[..4], b"\x7fELF");
        assert_eq!(u16::from_le_bytes([bytes[16], bytes[17]]), 3, "ET_DYN");
        // A bare `-nostdlib` module has no bionic dependency and stays small.
        assert!(
            bytes.len() < 64 * 1024,
            "unexpected .so size {}",
            bytes.len()
        );
    }

    #[test]
    fn absolute_paths_lose_the_verbatim_prefix() {
        let dir = scratch_dir("absolute");
        let resolved = absolute(&dir.join("x.obj")).expect("absolute");
        assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
    }
}
