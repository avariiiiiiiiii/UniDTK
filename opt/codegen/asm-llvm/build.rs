use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn newest_dir(parent: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.pop()
}

fn find_ndk_bin() -> Result<PathBuf, String> {
    let mut roots = Vec::new();
    if let Ok(h) = env::var("ANDROID_HOME") {
        roots.push(PathBuf::from(h));
    }
    if let Ok(l) = env::var("LOCALAPPDATA") {
        roots.push(PathBuf::from(l).join("Android").join("Sdk"));
    }
    if let Ok(p) = env::var("USERPROFILE") {
        roots.push(PathBuf::from(p).join("_devhome").join("android-build").join("sdk"));
    }
    for sdk in roots {
        if let Some(ndk) = newest_dir(&sdk.join("ndk")) {
            let bin = ndk
                .join("toolchains")
                .join("llvm")
                .join("prebuilt")
                .join("windows-x86_64")
                .join("bin");
            if bin.join("clang.exe").is_file() && bin.join("llvm-ar.exe").is_file() {
                return Ok(bin);
            }
        }
    }
    Err("Could not locate clang.exe / llvm-ar.exe in Android NDK (set ANDROID_HOME)".into())
}

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let asm_dir = Path::new("asm");
    println!("cargo:rerun-if-changed=asm");

    let sources = ["ir_opt.S", "regalloc.S", "emit_x64.S", "emit_arm64.S"];
    for s in &sources {
        println!("cargo:rerun-if-changed=asm/{s}");
    }

    let existing: Vec<PathBuf> = sources
        .iter()
        .map(|s| asm_dir.join(s))
        .filter(|p| p.is_file())
        .collect();

    if existing.is_empty() {
        return;
    }

    let ndk_bin = find_ndk_bin().expect("NDK bin directory required to assemble .S files");
    let clang = ndk_bin.join("clang.exe");
    let llvm_ar = ndk_bin.join("llvm-ar.exe");

    let mut objs = Vec::new();
    for src in &existing {
        let stem = src.file_stem().unwrap().to_string_lossy();
        let obj = out_dir.join(format!("{stem}.obj"));
        let status = Command::new(&clang)
            .args(["--target=x86_64-pc-windows-msvc", "-x", "assembler", "-c"])
            .arg(src)
            .arg("-o")
            .arg(&obj)
            .status()
            .expect("invoke clang assembler");
        assert!(
            status.success(),
            "assembling {} failed with {:?}",
            src.display(),
            status.code()
        );
        objs.push(obj);
    }

    let lib = out_dir.join("uasm_core.lib");
    let _ = std::fs::remove_file(&lib);
    let mut ar = Command::new(&llvm_ar);
    ar.arg("rcs").arg(&lib);
    for obj in &objs {
        ar.arg(obj);
    }
    let status = ar.status().expect("invoke llvm-ar");
    assert!(status.success(), "llvm-ar failed with {:?}", status.code());

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=uasm_core");
}
