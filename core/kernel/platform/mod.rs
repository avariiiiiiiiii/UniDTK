//! Target-OS dispatch for `unidtk-kernel` (`r[kernel.core-invisible]`).
//!
//! Mirrors `core/desktop/platform/` and `toolchain/{windows,android}/`: one explicit
//! `#[cfg]` switch selects the platform backend with zero `#[path]` aliasing.

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    cli_bridge, entry, host_supervisor, hotkeys, input, kernel_app, layout, network, shutdown,
    start_menu, touchpad, updater, weather_location, ws,
};

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
pub(crate) use android::{
    entry, host_supervisor, hotkeys, jni_bridge, kernel_app, start_menu, updater,
    weather_location, ws,
};
