//! Target-OS dispatch for `unidtk-shell` (`r[shell.widget-contract]`).
//!
//! Mirrors the in-repo `core/rune/*/platform/` and `toolchain/{windows,android}/` layout:
//! one explicit `#[cfg]` switch selects the platform backend instead of scattering `#[path]`
//! aliases at the crate root.

/// Embedded shell fonts shared by the Windows and Android Rune hosts: Rune's bundled Inter
/// (kept as the sans slot) plus the theme's own Ndot (`fontDisplay`) and Geist (`fontBody`).
pub(crate) const FONTS: &[&[u8]] = &[
    include_bytes!("../../rune/rune-text-fonts/assets/Inter-Regular.ttf"),
    include_bytes!("../../rune/rune-text-fonts/assets/Inter-Medium.ttf"),
    include_bytes!("../../rune/rune-text-fonts/assets/Inter-SemiBold.ttf"),
    include_bytes!("../../../assets/fonts/Ndot 55/Ndot 55.ttf"),
    include_bytes!("../../../assets/fonts/Geist/Geist[wght].ttf"),
];

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{desktop_host, host, ws_client};

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
pub(crate) use android::{app_drawer, desktop_host, host, ws_client};
