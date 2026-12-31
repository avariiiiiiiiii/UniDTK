//! The module table `toolchain/build.rs` generates from `modules/*/metadata.json` and
//! `icon.svg` (`OUT_DIR/modules.json`), parsed by `unidtk_api::modules`. The entry point
//! (`core/kernel/main.rs` on Windows, `core/desktop/android_main.rs` on Android) embeds
//! that generated JSON and passes it to [`install`] before the kernel boots; unit tests
//! fall back to reading `modules/` directly. `r[modules.metadata]`.

use std::sync::OnceLock;

use serde_json::Value;
pub use unidtk_api::modules::ModuleInfo;

static TABLE: OnceLock<Vec<ModuleInfo>> = OnceLock::new();

/// Installs the build-generated `modules.json` table; the first call wins.
pub fn install(table: &str) {
    let _ = TABLE.set(unidtk_api::modules::parse(table));
}

/// Every module with a readable `metadata.json`, sorted by id; `explorer` included.
pub fn modules() -> &'static [ModuleInfo] {
    TABLE.get_or_init(|| {
        if cfg!(test) {
            unidtk_api::modules::read_dir(
                &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules"),
            )
        } else {
            Vec::new()
        }
    })
}

/// `getDefaultWidgetConfig`: the first layout from the modules' default placements.
pub fn default_layout() -> Value {
    unidtk_api::modules::default_layout(modules())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_table_holds_every_module_with_its_metadata_and_icon() {
        let ids: Vec<&str> = modules().iter().map(|m| m.id.as_str()).collect();
        for id in ["clock", "glyph-bar", "micrographics", "mp3-player", "telegram", "vpn"] {
            assert!(ids.contains(&id), "{id} missing from {ids:?}");
        }
        let clock = modules().iter().find(|m| m.id == "clock").unwrap();
        assert_eq!(clock.meta["name"], "Часы");
        assert!(clock.icon.contains("<svg"), "the clock's icon.svg is in the table");
        assert!(unidtk_api::modules::desk_modules(modules()).all(|m| m.id != "explorer"));
    }

    #[test]
    fn the_default_layout_is_the_pages_first_run() {
        let layout = default_layout();
        assert_eq!(layout["positions"]["clock"]["version"], "rings");
        assert_eq!(layout["nested"]["clock"], json!(["vpn"]), "vpn's defaultParent");
        assert_eq!(layout["migrations"]["vpnNested"], true);
        assert_eq!(layout["hidden"], json!([]));
    }
}
