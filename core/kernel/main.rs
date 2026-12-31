#![windows_subsystem = "windows"]
//! `unidtk`: thin Windows kernel binary entry point.
//!
//! Embeds the build-generated module table (`OUT_DIR/modules.json`) and hands execution
//! to the unified `unidtk-kernel` library (`core/kernel/lib.rs`).

fn main() {
    unidtk_kernel::run_windows(include_str!(concat!(env!("OUT_DIR"), "/modules.json")));
}
