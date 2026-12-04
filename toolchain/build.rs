use std::path::{Path, PathBuf};

fn module_meta_path(mod_dir: &Path) -> Option<PathBuf> {
    let direct = mod_dir.join("metadata.json");
    if direct.is_file() {
        return Some(direct);
    }
    let legacy = mod_dir.join("ui").join("metadata.json");
    if legacy.is_file() {
        return Some(legacy);
    }
    None
}

fn module_icon_path(mod_dir: &Path) -> Option<PathBuf> {
    let direct = mod_dir.join("icon.svg");
    if direct.is_file() {
        return Some(direct);
    }
    let legacy = mod_dir.join("ui").join("icon.svg");
    if legacy.is_file() {
        return Some(legacy);
    }
    None
}

fn copy_native_binaries(target_dir: &Path) {
    let _ = std::fs::remove_file(target_dir.join("DirectML.dll"));
    let opt_dirs = [
        Path::new("../opt/tdlib-native/win32-x64"),
        Path::new("../opt/libmpv"),
        Path::new("../opt/onnxruntime"),
        Path::new("../opt/singbox"),
        Path::new("../opt/byedpi"),
    ];
    for opt_dir in &opt_dirs {
        if let Ok(entries) = std::fs::read_dir(opt_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("exe") {
                        if let Some(file_name) = path.file_name() {
                            let dest_name = if file_name
                                .to_string_lossy()
                                .eq_ignore_ascii_case("sing-box.exe")
                            {
                                let _ = std::fs::remove_file(target_dir.join("sing-box.exe"));
                                std::ffi::OsStr::new("unidtk-vpn-core.exe")
                            } else {
                                file_name
                            };
                            let dest = target_dir.join(dest_name);
                            let need_copy =
                                match (std::fs::metadata(&path), std::fs::metadata(&dest)) {
                                    (Ok(src_meta), Ok(dst_meta)) => {
                                        src_meta.len() != dst_meta.len()
                                            || src_meta
                                                .modified()
                                                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
                                                > dst_meta
                                                    .modified()
                                                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
                                    }
                                    (Ok(_), Err(_)) => true,
                                    _ => false,
                                };
                            if need_copy {
                                let _ = std::fs::copy(&path, &dest);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn lint_modules_integrity() {
    println!("cargo:rerun-if-changed=../core/kernel/registry.rs");
    println!("cargo:rerun-if-changed=../core/desktop/main.rs");
    let modules_dir = Path::new("../modules");
    let Ok(entries) = std::fs::read_dir(modules_dir) else {
        return;
    };

    let registry_content =
        std::fs::read_to_string("../core/kernel/registry.rs").unwrap_or_default();
    let toolchain_cargo = std::fs::read_to_string("Cargo.toml").unwrap_or_default();
    let desktop_main = std::fs::read_to_string("../core/desktop/main.rs").unwrap_or_default();
    let declares = |manifest: &str, krate: &str| {
        manifest
            .lines()
            .any(|line| line.trim_start().starts_with(&format!("{krate} =")))
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let cargo_toml = path.join("rust").join("Cargo.toml");
        if cargo_toml.is_file() {
            if !registry_content.contains(&format!("\"{id}\"")) {
                panic!(
                    "BUILD INTEGRITY ERROR: Rust module '{id}' found at {} is missing from core/kernel/registry.rs (ALL_MODULE_IDS)!",
                    cargo_toml.display()
                );
            }
            let dep_name = format!("unidtk-mod-{id}");
            if !declares(&toolchain_cargo, &dep_name) {
                panic!(
                    "BUILD INTEGRITY ERROR: Rust module '{id}' crate '{dep_name}' is missing from toolchain/Cargo.toml!"
                );
            }
        }
        let native_toml = path.join("native").join("Cargo.toml");
        if native_toml.is_file() {
            let dep_name = format!("unidtk-native-{id}");
            if !declares(&toolchain_cargo, &dep_name) {
                panic!(
                    "BUILD INTEGRITY ERROR: Native module '{id}' crate '{dep_name}' is missing from toolchain/Cargo.toml!"
                );
            }
            let rust_name = dep_name.replace('-', "_");
            if !desktop_main.contains(&format!("&{rust_name}::WIDGET")) {
                panic!(
                    "BUILD INTEGRITY ERROR: Native module '{id}' is missing `&{rust_name}::WIDGET` in core/desktop/main.rs!"
                );
            }
        }
    }
}

fn lint_module_contracts() {
    let modules_dir = Path::new("../modules");
    let Ok(entries) = std::fs::read_dir(modules_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(meta_path) = module_meta_path(&path) else {
            continue;
        };
        println!("cargo:rerun-if-changed={}", meta_path.display());
        let text = std::fs::read_to_string(&meta_path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", meta_path.display()));
        let meta: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", meta_path.display()));
        if !meta.is_object() {
            panic!("CONTRACT ERROR: {} must be a JSON object", meta_path.display());
        }
        if let Some(id) = meta.get("id").and_then(|v| v.as_str()) {
            let folder = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if id != folder {
                panic!(
                    "CONTRACT ERROR: {} declares id `{id}`, expected folder name `{folder}`",
                    meta_path.display()
                );
            }
        }
    }
}

/// Emits `OUT_DIR/modules.json` (`[{"id", "meta", "icon"}]`, sorted by id) for both
/// `unidtk` (kernel) and `unidtk-desktop` (native Rune host).
fn generate_module_table() {
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let mut modules = Vec::new();
    if let Ok(entries) = std::fs::read_dir("../modules") {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(meta_path) = module_meta_path(&path) else {
                continue;
            };
            println!("cargo:rerun-if-changed={}", meta_path.display());
            let icon = match module_icon_path(&path) {
                Some(icon_path) => {
                    println!("cargo:rerun-if-changed={}", icon_path.display());
                    std::fs::read_to_string(&icon_path).unwrap_or_default()
                }
                None => String::new(),
            };
            let Ok(text) = std::fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            let id = entry.file_name().to_string_lossy().into_owned();
            modules.push(serde_json::json!({ "id": id, "meta": meta, "icon": icon }));
        }
    }
    modules.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let table = serde_json::to_string(&modules).expect("module table serializes");
    std::fs::write(Path::new(&out_dir).join("modules.json"), table)
        .expect("write OUT_DIR/modules.json");
}

fn embed_dotenv() {
    println!("cargo:rerun-if-changed=../.env");
    let Ok(text) = std::fs::read_to_string("../.env") else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"');
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        println!("cargo:rustc-env={key}={value}");
    }
}

/// Embeds the Windows application manifest (PerMonitorV2 DPI, asInvoker, Common-Controls 6)
/// directly via MSVC link.exe — zero Tauri build-script dependency.
fn embed_windows_manifest() {
    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        return;
    };
    let manifest_path = Path::new(&out_dir).join("unidtk.exe.manifest");
    const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0"
          xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/PM</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{e2011457-1546-43c5-a5fe-008deee3d3f0}" />
      <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}" />
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}" />
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}" />
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}" />
    </application>
  </compatibility>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#;
    std::fs::write(&manifest_path, MANIFEST).expect("write windows manifest");
    for bin in ["unidtk", "unidtk-desktop"] {
        println!("cargo:rustc-link-arg-bin={bin}=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin={bin}=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}

fn main() {
    lint_modules_integrity();
    lint_module_contracts();
    generate_module_table();
    embed_dotenv();
    embed_windows_manifest();
    println!("cargo:rerun-if-changed=../opt/tdlib-native/win32-x64");
    println!("cargo:rerun-if-changed=../opt/libmpv");
    println!("cargo:rerun-if-changed=../opt/onnxruntime");
    println!("cargo:rerun-if-changed=../opt/singbox");
    println!("cargo:rerun-if-changed=../opt/byedpi");

    if let Ok(out_dir) = std::env::var("OUT_DIR") {
        let out_path = Path::new(&out_dir);
        if let Some(target_dir) = out_path.ancestors().nth(3) {
            copy_native_binaries(target_dir);
        }
    }
}
