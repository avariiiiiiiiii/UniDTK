//! A module's selectable widget appearances and their bindings to themes.
//! The metadata, layout and the `desk_apply` operation form one contract for
//! every host (`r[theme.widget-variants]`).

use serde_json::{json, Value};
use crate::modules::ModuleInfo;

/// The module's declared variants, in presentation order.
pub fn options(meta: &Value) -> Vec<(String, String)> {
    let Some(spec) = meta.get("variants") else { return Vec::new() };
    let Some(items) = spec.get("options").and_then(Value::as_array) else { return Vec::new() };
    let mut out = Vec::new();
    for item in items {
        let (Some(id), Some(label)) = (item["id"].as_str(), item["label"].as_str()) else { return Vec::new() };
        if !valid_id(id) || label.trim().is_empty() || out.iter().any(|(seen, _)| seen == id) { return Vec::new(); }
        out.push((id.to_string(), label.to_string()));
    }
    if out.len() < 2 || !spec["default"].as_str().is_some_and(|default| out.iter().any(|(id, _)| id == default)) {
        return Vec::new();
    }
    out
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && !["__proto__", "prototype", "constructor"].contains(&id)
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

/// Resolve an explicit theme binding, an instance's older setting, or the module default.
pub fn resolve(meta: &Value, config: &Value, module: &str, instance: &str, theme: &str) -> Option<String> {
    let choices = options(meta);
    if choices.is_empty() { return None; }
    let valid = |value: Option<&str>| value.filter(|id| choices.iter().any(|(known, _)| known.as_str() == *id)).map(str::to_string);
    let bound = config.get("widgetVariants").and_then(|v| v.get(theme)).and_then(|v| v.get(module)).and_then(Value::as_str);
    let legacy = meta["variants"]["legacyPositionField"].as_str()
        .and_then(|field| config.get("positions").and_then(|p| p.get(instance)).and_then(|r| r.get(field)).and_then(Value::as_str)
            .or_else(|| (instance == module).then(|| meta["defaultPlacement"][field].as_str()).flatten()));
    valid(bound).or_else(|| valid(legacy)).or_else(|| valid(meta["variants"]["default"].as_str()))
}

/// Record the appearance that material-dependent widgets had before this contract existed.
/// Existing bindings always win; later material changes cannot change the stored choice.
pub fn migrate(config: &mut Value, modules: &[ModuleInfo]) -> bool {
    if !config.is_object() { return false; }
    if config.get("widgetVariants").is_some_and(|v| !v.is_object()) { return false; }
    let mut updates = Vec::new();
    for module in modules {
        let choices = options(&module.meta);
        if choices.is_empty() { continue; }
        let spec = &module.meta["variants"];
        let mut defaults = std::collections::BTreeMap::<String, String>::new();
        for (theme, value) in spec["themeDefaults"].as_object().into_iter().flatten() {
            if valid_id(theme) {
                if let Some(id) = value.as_str().filter(|id| choices.iter().any(|(known, _)| known.as_str() == *id)) {
                    defaults.insert(theme.clone(), id.to_string());
                }
            }
        }
        for theme in config["customPresets"].as_array().into_iter().flatten().chain(std::iter::once(&config["theme"])) {
            let Some(id) = theme["id"].as_str() else { continue };
            let legacy_material = theme["material"].as_str().or_else(|| match theme["cardColorMode"].as_str() {
                Some("single") => Some("flat"),
                Some("palette") => Some("jelly"),
                _ => None,
            });
            let Some(material) = legacy_material else { continue };
            if !valid_id(id) { continue; }
            if let Some(variant) = spec["legacyMaterialDefaults"][material].as_str().filter(|v| choices.iter().any(|(known, _)| known.as_str() == *v)) {
                defaults.insert(id.to_string(), variant.to_string());
            }
        }
        for (theme, variant) in defaults {
            let row = config["widgetVariants"].get(theme.as_str());
            if row.is_some_and(|row| !row.is_object()) { continue; }
            if row.and_then(|v| v.get(module.id.as_str())).is_none() {
                updates.push((theme, module.id.clone(), variant));
            }
        }
    }
    if updates.is_empty() { return false; }
    let root = config.as_object_mut().expect("checked");
    let bindings = root.entry("widgetVariants").or_insert_with(|| json!({})).as_object_mut().expect("checked");
    for (theme, module, variant) in updates {
        let row = bindings.entry(theme).or_insert_with(|| json!({}));
        if let Some(row) = row.as_object_mut() { row.insert(module, json!(variant)); }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bindings_migrate_once_and_override_only_their_own_theme() {
        let modules = vec![ModuleInfo { id: "bar".into(), icon: String::new(), meta: json!({"variants": {
            "default": "led", "themeDefaults": {"dark":"led", "sea":"slider"},
            "legacyMaterialDefaults": {"flat":"led", "jelly":"slider"},
            "options": [{"id":"led","label":"LED"},{"id":"slider","label":"Slider"}]
        }}) }];
        let mut config = json!({"theme":{"id":"custom-1","material":"jelly"},"positions":{"bar":{"x":5}}});
        assert!(migrate(&mut config, &modules));
        assert_eq!(resolve(&modules[0].meta, &config, "bar", "bar", "custom-1").as_deref(), Some("slider"));
        config["theme"]["material"] = json!("flat");
        assert!(!migrate(&mut config, &modules));
        assert_eq!(resolve(&modules[0].meta, &config, "bar", "bar", "custom-1").as_deref(), Some("slider"));
        assert_eq!(config["positions"]["bar"]["x"], 5);
    }
}
