//! `libunidtk_android.so`: thin single-process Android launcher entry point sitting beside
//! `core/desktop/main.rs`.
//!
//! Combines the shared `unidtk-kernel` library (in-process `redb`, `LogStore`, `Registry`,
//! `events`, `IpcServer`) with the native Rune desktop shell (`unidtk-shell`) and the single
//! generated `WIDGETS` table (`OUT_DIR/widgets.rs`). Compiles empty on non-Android targets so
//! `toolchain/Cargo.toml` stays a single unified manifest without linking the kernel into
//! Windows helper binaries.

#![cfg_attr(not(target_os = "android"), allow(dead_code, unused_imports))]

#[cfg(target_os = "android")]
include!(concat!(env!("OUT_DIR"), "/widgets.rs"));

#[cfg(target_os = "android")]
const MODULE_TABLE: &str = include_str!(concat!(env!("OUT_DIR"), "/modules.json"));

#[cfg(target_os = "android")]
pub fn android_entry() {
    unidtk_kernel::boot_android(MODULE_TABLE, |hooks| {
        unidtk_shell::install_inprocess_kernel(hooks.dispatch, hooks.subscribe, hooks.set_interest);
    });
    unidtk_shell::run_android(MODULE_TABLE, WIDGETS);
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn JNI_OnLoad(
    vm: *mut std::ffi::c_void,
    _reserved: *mut std::ffi::c_void,
) -> i32 {
    unsafe { unidtk_kernel::init_jni(vm) };
    rune::__android::jni_on_load(vm, android_entry)
}
