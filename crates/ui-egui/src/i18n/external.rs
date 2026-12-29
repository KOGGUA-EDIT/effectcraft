//! External UI language packs (`<settings>/Translations/<lang>.json`) and template export.
//!
//! A pack overrides any subset of `ui`, `menus`, `effects`, `effectCategories`, and
//! `effectParams` without recompiling EffectCraft. Values are interned once per unique file hash
//! so existing `&str`-returning translation helpers (`tr`, `label`, …) keep their signatures.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock, RwLock};

use effectcraft_engine::config::ConfigStore;
use serde_json::Value;

const MAX_PACK_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct ExternalUiPack {
    ui: HashMap<&'static str, &'static str>,
    menus_exact: HashMap<(&'static str, &'static str), &'static str>,
    menus_any: HashMap<&'static str, &'static str>,
    effects: HashMap<&'static str, &'static str>,
    effect_categories: HashMap<&'static str, &'static str>,
    effect_params: HashMap<&'static str, &'static str>,
    chars: Vec<char>,
}

impl ExternalUiPack {
    pub(crate) fn is_empty(&self) -> bool {
        self.ui.is_empty()
            && self.menus_exact.is_empty()
            && self.menus_any.is_empty()
            && self.effects.is_empty()
            && self.effect_categories.is_empty()
            && self.effect_params.is_empty()
    }
}

thread_local! {
    static ACTIVE_PACK: RefCell<Option<Arc<ExternalUiPack>>> = const { RefCell::new(None) };
}

fn cache() -> &'static RwLock<HashMap<String, (u64, Arc<ExternalUiPack>)>> {
    static CACHE: OnceLock<RwLock<HashMap<String, (u64, Arc<ExternalUiPack>)>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn intern_str(s: &str) -> &'static str {
    static POOL: OnceLock<RwLock<HashMap<String, &'static str>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(r) = pool.read()
        && let Some(&existing) = r.get(s)
    {
        return existing;
    }
    if let Ok(mut w) = pool.write() {
        if let Some(&existing) = w.get(s) {
            return existing;
        }
        let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
        w.insert(s.to_owned(), leaked);
        return leaked;
    }
    Box::leak(s.to_owned().into_boxed_str())
}

fn hash_bytes(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

fn placeholders_match(source: &str, translated: &str) -> bool {
    source.matches("{}").count() == translated.matches("{}").count()
}

fn parse_pack(text: &str) -> Arc<ExternalUiPack> {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(text) else {
        return Arc::new(ExternalUiPack::default());
    };
    let mut pack = ExternalUiPack::default();
    let mut chars = BTreeSet::new();
    let mut record_chars = |v: &str| {
        for c in v.chars() {
            chars.insert(c);
        }
    };

    let insert_ui = |pack: &mut ExternalUiPack, record_chars: &mut dyn FnMut(&str), k: &str, v: &str| {
        if !k.is_empty() && !v.is_empty() && placeholders_match(k, v) {
            pack.ui.insert(intern_str(k), intern_str(v));
            record_chars(v);
        }
    };

    for (k, v) in &root {
        match (k.as_str(), v) {
            ("ui", Value::Object(map)) => {
                for (ek, ev) in map {
                    if let Some(sv) = ev.as_str() {
                        insert_ui(&mut pack, &mut record_chars, ek, sv);
                    }
                }
            }
            ("menus", Value::Object(map)) => {
                for (ek, ev) in map {
                    if let Some(sv) = ev.as_str()
                        && !ek.is_empty()
                        && !sv.is_empty()
                    {
                        if let Some((cmd, label)) = ek.split_once("::") {
                            if placeholders_match(label, sv) {
                                pack.menus_exact.insert((intern_str(cmd), intern_str(label)), intern_str(sv));
                                record_chars(sv);
                            }
                        } else if placeholders_match(ek, sv) {
                            pack.menus_any.insert(intern_str(ek), intern_str(sv));
                            record_chars(sv);
                        }
                    }
                }
            }
            ("effects", Value::Object(map)) => {
                for (ek, ev) in map {
                    if let Some(sv) = ev.as_str()
                        && !ek.is_empty()
                        && !sv.is_empty()
                    {
                        pack.effects.insert(intern_str(ek), intern_str(sv));
                        record_chars(sv);
                    }
                }
            }
            ("effectCategories", Value::Object(map)) => {
                for (ek, ev) in map {
                    if let Some(sv) = ev.as_str()
                        && !ek.is_empty()
                        && !sv.is_empty()
                    {
                        pack.effect_categories.insert(intern_str(ek), intern_str(sv));
                        record_chars(sv);
                    }
                }
            }
            ("effectParams", Value::Object(map)) => {
                for (ek, ev) in map {
                    if let Some(sv) = ev.as_str()
                        && !ek.is_empty()
                        && !sv.is_empty()
                    {
                        pack.effect_params.insert(intern_str(ek), intern_str(sv));
                        record_chars(sv);
                    }
                }
            }
            (_, Value::String(sv)) => {
                insert_ui(&mut pack, &mut record_chars, k, sv);
            }
            _ => {}
        }
    }
    pack.chars = chars.into_iter().collect();
    Arc::new(pack)
}

pub(crate) fn load_pack(language: &str, config: Option<&dyn ConfigStore>) -> Arc<ExternalUiPack> {
    let Some(config) = config else {
        return Arc::new(ExternalUiPack::default());
    };
    let name = format!("Translations/{language}.json");
    let text = match config.read_bounded(&name, MAX_PACK_BYTES) {
        Ok(Some(text)) => text,
        Ok(None) => {
            if let Ok(mut w) = cache().write() {
                w.remove(language);
            }
            return Arc::new(ExternalUiPack::default());
        }
        Err(error) => {
            log::warn!("could not read translation pack {name}: {error}");
            return Arc::new(ExternalUiPack::default());
        }
    };
    let h = hash_bytes(&text);
    if let Ok(r) = cache().read()
        && let Some((cached_h, pack)) = r.get(language)
        && *cached_h == h
    {
        return Arc::clone(pack);
    }
    let pack = parse_pack(&text);
    if let Ok(mut w) = cache().write() {
        w.insert(language.to_string(), (h, Arc::clone(&pack)));
    }
    pack
}

/// Synchronize the active thread-local external language pack for `language`.
pub(crate) fn sync_current(language: &'static str, config: Option<&dyn ConfigStore>) {
    let pack = load_pack(language, config);
    ACTIVE_PACK.with(|cell| {
        *cell.borrow_mut() = if pack.is_empty() { None } else { Some(pack) };
    });
}

/// Clear cached external UI packs so the next sync re-reads and re-parses from disk.
pub(crate) fn clear_cache() {
    if let Ok(mut w) = cache().write() {
        w.clear();
    }
    ACTIVE_PACK.with(|cell| *cell.borrow_mut() = None);
}

fn with_active<R>(f: impl FnOnce(&ExternalUiPack) -> Option<R>) -> Option<R> {
    ACTIVE_PACK.with(|cell| cell.borrow().as_ref().and_then(|p| f(p)))
}

pub(crate) fn lookup_ui(text: &str) -> Option<&'static str> {
    with_active(|p| p.ui.get(text).copied())
}

pub(crate) fn lookup_menu(command: &str, source: &str) -> Option<&'static str> {
    with_active(|p| p.menus_exact.get(&(command, source)).copied().or_else(|| p.menus_any.get(source).copied()))
}

pub(crate) fn lookup_effect(id: &str, english: &str) -> Option<&'static str> {
    with_active(|p| p.effects.get(id).copied().or_else(|| p.effects.get(english).copied()))
}

pub(crate) fn lookup_effect_category(source: &str) -> Option<&'static str> {
    with_active(|p| p.effect_categories.get(source).copied())
}

pub(crate) fn lookup_effect_param(raw: &str) -> Option<&'static str> {
    with_active(|p| p.effect_params.get(raw).copied())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn characters(language: &str) -> Vec<char> {
    if let Ok(r) = cache().read()
        && let Some((_, pack)) = r.get(language)
    {
        return pack.chars.clone();
    }
    Vec::new()
}

/// Export a complete editable language pack JSON template (containing all `ui`, `menus`,
/// `effects`, `effectCategories`, and `effectParams` keys, pre-filled with `language`'s built-in
/// translations when available, or English fallback).
pub(crate) fn export_template_json(language: &str) -> String {
    let mut ui_map = BTreeMap::new();
    for en in super::ui::english_keys() {
        let val = super::ui::lookup_builtin(language, en).unwrap_or(en);
        ui_map.insert(en.to_string(), val.to_string());
    }

    let mut menus_map = BTreeMap::new();
    for (cmd, en) in super::menu_english_keys() {
        let key = if cmd.is_empty() { en.to_string() } else { format!("{cmd}::{en}") };
        let val = super::lookup_builtin_menu(language, cmd, en).unwrap_or(en);
        menus_map.insert(key, val.to_string());
    }

    let mut effects_map = BTreeMap::new();
    for spec in effectcraft_engine::effects::registry() {
        let val = super::effects::lookup_builtin_name(language, spec.id).unwrap_or(spec.name);
        effects_map.insert(spec.id.to_string(), val.to_string());
    }

    let mut cats_map = BTreeMap::new();
    for cat in effectcraft_engine::effects::CATEGORIES {
        let val = super::effects::lookup_builtin_category(language, cat).unwrap_or(cat);
        cats_map.insert((*cat).to_string(), val.to_string());
    }

    let mut params_map = BTreeMap::new();
    for (en, zh) in super::effect_params::builtin_glossary_pairs(language) {
        params_map.insert(en.to_string(), zh.to_string());
    }

    let doc = serde_json::json!({
        "_meta": {
            "language": language,
            "note": "Place edited file at <settings>/Translations/<lang>.json. Keys are English source strings (or command::English for menus). Keep {} placeholder counts identical."
        },
        "ui": ui_map,
        "menus": menus_map,
        "effects": effects_map,
        "effectCategories": cats_map,
        "effectParams": params_map
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use effectcraft_engine::config::MemoryConfig;

    #[test]
    fn loads_flat_and_sectioned_packs_and_rejects_bad_placeholders() {
        let config = MemoryConfig::default();
        config
            .write(
                "Translations/zh-hans.json",
                r#"{
                    "Layer Name": "图层名称自定义",
                    "Object {}": "坏占位符",
                    "ui": {
                        "Parent & Link": "父级与链接自定义"
                    },
                    "menus": {
                        "file.newProject::New Project...": "新建工程..."
                    },
                    "effects": {
                        "ec.blur.gaussian": "自定义高斯模糊"
                    },
                    "effectCategories": {
                        "Stylize": "风格化自定义"
                    },
                    "effectParams": {
                        "Radius": "半径自定义"
                    }
                }"#,
            )
            .unwrap();

        sync_current("zh-hans", Some(&config));
        assert_eq!(lookup_ui("Layer Name"), Some("图层名称自定义"));
        assert_eq!(lookup_ui("Parent & Link"), Some("父级与链接自定义"));
        assert_eq!(lookup_ui("Object {}"), None, "mismatched placeholder count must be rejected");
        assert_eq!(lookup_menu("file.newProject", "New Project..."), Some("新建工程..."));
        assert_eq!(lookup_effect("ec.blur.gaussian", "Gaussian Blur"), Some("自定义高斯模糊"));
        assert_eq!(lookup_effect_category("Stylize"), Some("风格化自定义"));
        assert_eq!(lookup_effect_param("Radius"), Some("半径自定义"));
        assert!(characters("zh-hans").contains(&'自'));

        sync_current("en", None);
        assert_eq!(lookup_ui("Layer Name"), None);
    }

    #[test]
    fn export_template_produces_valid_json_with_all_sections() {
        let raw = export_template_json("zh-hans");
        let parsed: Value = serde_json::from_str(&raw).expect("valid template JSON");
        assert!(parsed.get("ui").and_then(Value::as_object).is_some_and(|m| !m.is_empty()));
        assert!(parsed.get("menus").and_then(Value::as_object).is_some_and(|m| !m.is_empty()));
        assert!(parsed.get("effects").and_then(Value::as_object).is_some_and(|m| !m.is_empty()));
        assert!(parsed.get("effectCategories").and_then(Value::as_object).is_some_and(|m| !m.is_empty()));
    }
}
