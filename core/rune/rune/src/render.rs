//! Compatibility shim re-exporting [`rune_host::render`] and mounting retained
//! host-integrated unit tests.

#[allow(unused_imports, ambiguous_glob_reexports)]
pub use rune_host::render::*;
#[cfg(target_arch = "wasm32")]
#[cfg(test)]
#[doc(hidden)]
#[path = "render"]
pub mod device {
    #[allow(unused_imports, ambiguous_glob_reexports)]
    pub use rune_host::render::device::*;
    #[allow(unused_imports)]
    use std::sync::atomic::{AtomicBool, Ordering};
}
#[cfg(target_arch = "wasm32")]
#[cfg(test)]
#[doc(hidden)]
#[path = "render"]
pub mod loss_latch {
    #[allow(unused_imports, ambiguous_glob_reexports)]
    pub use rune_host::render::loss_latch::*;
    #[allow(unused_imports)]
    use std::sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    };
    #[allow(unused_imports)]
    use crate::machine::Effects;
}
#[cfg(target_arch = "wasm32")]
#[cfg(test)]
#[doc(hidden)]
#[path = "render"]
pub mod cpu_boot {
    #[allow(unused_imports, ambiguous_glob_reexports)]
    pub use rune_host::render::cpu_boot::*;
}
#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) fn lock_prewarm_for_test() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
