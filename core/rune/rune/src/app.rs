//! Compatibility shim re-exporting [`rune_host::app`] and mounting retained
//! host-integrated unit tests.

#[allow(unused_imports, ambiguous_glob_reexports)]
pub use rune_host::app::*;
#[cfg(target_arch = "wasm32")]
#[cfg(test)]
#[doc(hidden)]
#[path = "app"]
pub mod dev_state {
    #[allow(unused_imports, ambiguous_glob_reexports)]
    pub use rune_host::app::dev_state::*;
}
