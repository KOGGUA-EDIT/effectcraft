//! Display-time translations for effect & plug-in parameter names, subgroup labels, and popup options.
//!
//! Parameters keep their original names in the project tree, scripts, expressions, and automation
//! ids; only what the panels draw goes through this translator.
//!
//! Lookup order (first match wins):
//! 1. External translation pack at `<settings>/Plug-ins/translations/<language>.json` — supports
//!    both flat `{"Source": "Target"}` objects and structured
//!    `{"common": {...}, "plugins": {"<effect_id>": {...}}}` overrides.
//! 2. Built-in high-frequency VFX / After Effects glossary (`zh-hans`, `zh-hant`, `ja`, plus
//!    reverse CJK → `en` so Chinese-authored plug-ins display in English under an English UI).
//! 3. Safe normalized matching: case-insensitive whitespace folding, preserved trailing numbers /
//!    units / parenthesized tags (e.g. `Color 1` → `颜色 1`, `Radius (px)` → `半径 (px)`), and
//!    curated 2-part modifier + noun composition (e.g. `Horizontal Radius` → `水平半径`,
//!    `Mask Feather` → `遮罩羽化`, `模糊半径` → `Blur Radius`).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use effectcraft_engine::config::ConfigStore;
use serde_json::Value;

use super::ui::current;

/// Refuse external packs above this size instead of reading an arbitrarily large settings file.
const MAX_PACK_BYTES: usize = 1 << 20;

/// Reserved key inside a per-plugin override object to translate the plug-in's own display name.
const PLUGIN_NAME_KEY: &str = "_name";

/// Parsed contents of `<settings>/Plug-ins/translations/<language>.json`.
#[derive(Default, Debug, Clone)]
pub(crate) struct ExternalPack {
    /// Global exact matches (`source` -> `translated`).
    common_exact: BTreeMap<String, String>,
    /// Global normalized matches (`normalize(source)` -> `translated`).
    common_norm: HashMap<String, String>,
    /// Per-effect / per-plug-in exact matches (`effect_id` -> (`source` -> `translated`)).
    plugins_exact: HashMap<String, BTreeMap<String, String>>,
    /// Per-effect / per-plug-in normalized matches (`effect_id` -> (`normalize(source)` -> `translated`)).
    plugins_norm: HashMap<String, HashMap<String, String>>,
}

impl ExternalPack {
    pub(crate) fn is_empty(&self) -> bool {
        self.common_exact.is_empty() && self.plugins_exact.is_empty()
    }

    fn parse(text: &str) -> Option<Self> {
        let root: Value = serde_json::from_str(text).ok()?;
        let obj = root.as_object()?;
        let mut pack = Self::default();
        let mut insert_common = |k: &str, v: &str| {
            if !k.is_empty() && !v.is_empty() {
                pack.common_exact.insert(k.to_string(), v.to_string());
                pack.common_norm.entry(normalize(k)).or_insert_with(|| v.to_string());
            }
        };
        for (key, val) in obj {
            match (key.as_str(), val) {
                ("common", Value::Object(map)) => {
                    for (src, dst) in map {
                        if let Some(s) = dst.as_str() {
                            insert_common(src, s);
                        }
                    }
                }
                ("plugins", Value::Object(plugins)) => {
                    for (pid, pval) in plugins {
                        let Some(pmap) = pval.as_object() else { continue };
                        let exact = pack.plugins_exact.entry(pid.clone()).or_default();
                        let norm = pack.plugins_norm.entry(pid.clone()).or_default();
                        for (src, dst) in pmap {
                            if let Some(s) = dst.as_str()
                                && !src.is_empty()
                                && !s.is_empty()
                            {
                                exact.insert(src.clone(), s.to_string());
                                norm.entry(normalize(src)).or_insert_with(|| s.to_string());
                            }
                        }
                    }
                }
                (_, Value::String(s)) => insert_common(key, s),
                _ => {}
            }
        }
        Some(pack)
    }

    fn lookup_exact_or_norm(&self, effect_id: Option<&str>, raw: &str, norm: &str) -> Option<&str> {
        if let Some(eid) = effect_id {
            if let Some(s) = self.plugins_exact.get(eid).and_then(|m| m.get(raw)) {
                return Some(s.as_str());
            }
            if let Some(s) = self.plugins_norm.get(eid).and_then(|m| m.get(norm)) {
                return Some(s.as_str());
            }
        }
        if let Some(s) = self.common_exact.get(raw) {
            return Some(s.as_str());
        }
        self.common_norm.get(norm).map(String::as_str)
    }

    fn lookup_effect_name(&self, effect_id: &str, raw: &str) -> Option<&str> {
        if let Some(s) = self.plugins_exact.get(effect_id).and_then(|m| m.get(PLUGIN_NAME_KEY)) {
            return Some(s.as_str());
        }
        let norm = normalize(raw);
        self.lookup_exact_or_norm(Some(effect_id), raw, &norm)
    }
}

/// Active language's external translation pack, cached on `EffectcraftApp` and mirrored to the
/// UI thread's thread-local slot alongside [`super::ui::set_current`].
#[derive(Default)]
pub(crate) struct Translations {
    cache: RefCell<Option<Cached>>,
}

struct Cached {
    language: &'static str,
    hash: Option<u64>,
    pack: Arc<ExternalPack>,
}

thread_local! {
    static ACTIVE_PACK: RefCell<Option<(&'static str, Arc<ExternalPack>)>> = const { RefCell::new(None) };
}

fn hash_bytes(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

impl Translations {
    /// Load (or reuse cached) external pack for `language` and publish it to the UI thread-local.
    pub(crate) fn sync_current(&self, language: &'static str, config: Option<&dyn ConfigStore>) {
        let pack = self.for_language(language, config);
        set_active_pack(language, pack);
    }

    /// Drop the cached pack so the next sync re-reads and re-parses from disk.
    pub(crate) fn clear_cache(&self) {
        self.cache.borrow_mut().take();
    }

    /// The parsed pack for `language`, or an empty pack when missing or invalid.
    pub(crate) fn for_language(&self, language: &'static str, config: Option<&dyn ConfigStore>) -> Arc<ExternalPack> {
        let Some(config) = config else {
            let empty = Arc::new(ExternalPack::default());
            *self.cache.borrow_mut() = Some(Cached { language, hash: None, pack: Arc::clone(&empty) });
            return empty;
        };
        let name = format!("Plug-ins/translations/{language}.json");
        let text = match config.read_bounded(&name, MAX_PACK_BYTES) {
            Ok(Some(text)) => Some(text),
            Ok(None) => None,
            Err(error) => {
                log::warn!("could not read plug-in translation pack {name}: {error}");
                let mut cache = self.cache.borrow_mut();
                if let Some(cached) = cache.as_ref()
                    && cached.language == language
                {
                    return Arc::clone(&cached.pack);
                }
                let empty = Arc::new(ExternalPack::default());
                *cache = Some(Cached { language, hash: None, pack: Arc::clone(&empty) });
                return empty;
            }
        };
        let hash = text.as_deref().map(hash_bytes);
        {
            let cache = self.cache.borrow();
            if let Some(cached) = cache.as_ref()
                && cached.language == language
                && cached.hash == hash
            {
                return Arc::clone(&cached.pack);
            }
        }
        let pack = match text {
            Some(text) => match ExternalPack::parse(&text) {
                Some(pack) => Arc::new(pack),
                None => {
                    log::warn!("plug-in translation pack {name} is not a valid JSON translation object");
                    Arc::new(ExternalPack::default())
                }
            },
            None => Arc::new(ExternalPack::default()),
        };
        *self.cache.borrow_mut() = Some(Cached { language, hash, pack: Arc::clone(&pack) });
        pack
    }
}

pub(crate) fn set_active_pack(language: &'static str, pack: Arc<ExternalPack>) {
    ACTIVE_PACK.with(|slot| *slot.borrow_mut() = Some((language, pack)));
}

#[cfg(test)]
pub(crate) fn clear_active_pack() {
    ACTIVE_PACK.with(|slot| *slot.borrow_mut() = None);
}

fn active_pack(language: &str) -> Option<Arc<ExternalPack>> {
    ACTIVE_PACK.with(|slot| slot.borrow().as_ref().filter(|(lang, _)| *lang == language).map(|(_, p)| Arc::clone(p)))
}

// ---------------------------------------------------------------------------------------------
// Public display-time entry points

/// Translate an effect/plug-in parameter name, subgroup name, or popup option into the active
/// interface language. Returns `Cow::Borrowed(raw)` when no translation applies.
pub(crate) fn label<'a>(effect_id: Option<&str>, raw: &'a str) -> Cow<'a, str> {
    let lang = current();
    let pack = active_pack(lang);
    translate_with(lang, effect_id, raw, pack.as_deref())
}

/// Optional external-pack override for a third-party plug-in's display name (used as a fallback
/// when `i18n::effects` has no built-in row for `effect_id`).
pub(crate) fn external_effect_name(effect_id: &str, raw: &str) -> Option<String> {
    let lang = current();
    let pack = active_pack(lang)?;
    if pack.is_empty() {
        return None;
    }
    pack.lookup_effect_name(effect_id, raw).map(str::to_string)
}

/// Does a parameter / subgroup / option match a lowercased search query `q` in either its raw
/// name or its translated display label?
pub(crate) fn matches(effect_id: Option<&str>, raw: &str, query_lower: &str) -> bool {
    if raw.to_lowercase().contains(query_lower) {
        return true;
    }
    let shown = label(effect_id, raw);
    shown.as_ref() != raw && shown.to_lowercase().contains(query_lower)
}

/// Characters used by the built-in glossary for `language`, so the font probe covers them.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn characters(language: &str) -> Vec<char> {
    let mut out = Vec::new();
    match language {
        "zh-hans" => {
            for (_, zh, _, _) in COMMON_TERMS {
                out.extend(zh.chars());
            }
            for (_, zh, _, _) in EN_MODIFIERS {
                out.extend(zh.chars());
            }
            for (_, zh) in super::effect_params_builtin::BUILTIN_ZH_HANS {
                out.extend(zh.chars());
            }
        }
        "zh-hant" => {
            for (_, _, tw, _) in COMMON_TERMS {
                out.extend(tw.chars());
            }
            for (_, _, tw, _) in EN_MODIFIERS {
                out.extend(tw.chars());
            }
        }
        "ja" => {
            for (_, _, _, ja) in COMMON_TERMS {
                out.extend(ja.chars());
            }
            for (_, _, _, ja) in EN_MODIFIERS {
                out.extend(ja.chars());
            }
        }
        _ => {}
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Core bidirectional smart translation engine

pub(crate) fn translate_with<'a>(lang: &str, effect_id: Option<&str>, raw: &'a str, pack: Option<&ExternalPack>) -> Cow<'a, str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Cow::Borrowed(raw);
    }
    let norm = normalize(trimmed);

    // 1. External pack exact / normalized match on the full string (wins in every language).
    if let Some(p) = pack
        && !p.is_empty()
        && let Some(hit) = p.lookup_exact_or_norm(effect_id, trimmed, &norm)
    {
        return Cow::Owned(hit.to_string());
    }
    if let Some(hit) = super::external::lookup_effect_param(trimmed) {
        return Cow::Borrowed(hit);
    }

    // 2. Built-in glossary exact / normalized match on the full string.
    if let Some(hit) = lookup_builtin(lang, trimmed, &norm) {
        return Cow::Owned(hit.to_string());
    }

    // 3. Preserve trailing index / axis / unit / parenthesized tag and translate the base phrase.
    if let Some((base, suffix)) = split_suffix(trimmed) {
        let base_norm = normalize(base);
        if let Some(p) = pack
            && !p.is_empty()
            && let Some(hit) = p.lookup_exact_or_norm(effect_id, base, &base_norm)
        {
            return Cow::Owned(format!("{hit}{suffix}"));
        }
        if let Some(hit) = super::external::lookup_effect_param(base) {
            return Cow::Owned(format!("{hit}{suffix}"));
        }
        if let Some(hit) = lookup_builtin(lang, base, &base_norm) {
            return Cow::Owned(format!("{hit}{suffix}"));
        }
        if let Some(hit) = compose_compound(lang, base, &base_norm) {
            return Cow::Owned(format!("{hit}{suffix}"));
        }
    }

    // 4. Safe 2-part modifier + noun composition on the full string.
    if let Some(hit) = compose_compound(lang, trimmed, &norm) {
        return Cow::Owned(hit);
    }

    Cow::Borrowed(raw)
}

/// Normalize whitespace and ASCII case for fuzzy-free dictionary matching.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() || ch == '_' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for low in ch.to_lowercase() {
                out.push(low);
            }
            prev_space = false;
        }
    }
    out
}

fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF))
}

fn contains_ascii_alpha(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Split a trailing unit (` %`, ` px`, ` ms`, ` dB`, ` sec`), parenthesized tag (` (px)`, ` (X)`),
/// or numeric/single-letter index (` 1`, ` 2`, ` A`, ` B`, ` X`, ` Y`, ` Z`) so the base term can
/// be translated cleanly and the suffix reattached verbatim.
fn split_suffix(s: &str) -> Option<(&str, &str)> {
    // Trailing parenthesized tag: "Radius (px)", "模糊半径 (px)", "Scale (X/Y)"
    if s.ends_with(')')
        && let Some(open) = s.rfind('(')
        && open > 0
    {
        let before = &s[..open];
        let base = before.trim_end();
        if !base.is_empty() {
            let suffix_start = base.len();
            return Some((base, &s[suffix_start..]));
        }
    }
    // Trailing whitespace-delimited unit, number, or single-letter axis/tag.
    if let Some(pos) = s.rfind(char::is_whitespace) {
        let base = s[..pos].trim_end();
        let tail = s[pos..].trim();
        if !base.is_empty() && !tail.is_empty() && is_preservable_tail(tail) {
            return Some((base, &s[base.len()..]));
        }
    }
    // Trailing '%' directly attached without space: "羽化%" -> ("羽化", "%")
    if let Some(base) = s.strip_suffix('%') {
        let base = base.trim_end();
        if !base.is_empty() {
            return Some((base, &s[base.len()..]));
        }
    }
    None
}

fn is_preservable_tail(tail: &str) -> bool {
    if tail.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if matches!(tail, "%" | "px" | "ms" | "sec" | "s" | "dB" | "Hz" | "deg" | "°") {
        return true;
    }
    // Single uppercase index/axis letter ("Point A", "Point B", "Radius X", "Scale Y").
    tail.len() == 1 && matches!(tail.as_bytes()[0], b'A'..=b'D' | b'X' | b'Y' | b'Z')
}

/// Direct lookup in the built-in glossary tables for `lang`.
pub(crate) fn builtin_glossary_pairs(lang: &str) -> Vec<(&'static str, &'static str)> {
    let mut out: Vec<(&'static str, &'static str)> = COMMON_TERMS
        .iter()
        .map(|&(en, zh, tw, ja)| {
            let val = match lang {
                "zh-hans" => zh,
                "zh-hant" => tw,
                "ja" => ja,
                _ => en,
            };
            (en, val)
        })
        .collect();
    if lang == "zh-hans" {
        let mut seen: std::collections::HashSet<&'static str> = out.iter().map(|(en, _)| *en).collect();
        for &(en, zh) in super::effect_params_builtin::BUILTIN_ZH_HANS {
            if seen.insert(en) {
                out.push((en, zh));
            }
        }
    }
    out
}

fn lookup_builtin(lang: &str, raw: &str, norm: &str) -> Option<&'static str> {
    match lang {
        "en" => {
            if !contains_cjk(raw) {
                return None;
            }
            zh_to_en_index().get(norm).copied()
        }
        "zh-hans" | "zh-hant" | "ja" => {
            if contains_cjk(raw) || !contains_ascii_alpha(raw) {
                return None;
            }
            if let Some(&(zh, tw, ja)) = en_to_locale_index().get(norm) {
                return match lang {
                    "zh-hans" => Some(zh),
                    "zh-hant" => Some(tw),
                    "ja" => Some(ja),
                    _ => None,
                };
            }
            if lang == "zh-hans" {
                return en_to_zh_hans_builtin_index().get(norm).copied();
            }
            None
        }
        _ => None,
    }
}

/// Safe 2-part modifier + noun composition when both pieces belong to curated vocabularies.
fn compose_compound(lang: &str, raw: &str, norm: &str) -> Option<String> {
    match lang {
        "zh-hans" | "zh-hant" | "ja" => {
            if contains_cjk(raw) || !contains_ascii_alpha(raw) {
                return None;
            }
            let (first, rest) = norm.split_once(' ')?;
            let (m_zh, m_tw, m_ja) = en_modifiers_index().get(first).copied()?;
            if let Some(&(h_zh, h_tw, h_ja)) = en_to_locale_index().get(rest) {
                let (m, h) = match lang {
                    "zh-hans" => (m_zh, h_zh),
                    "zh-hant" => (m_tw, h_tw),
                    "ja" => (m_ja, h_ja),
                    _ => return None,
                };
                return Some(format!("{m}{h}"));
            }
            if lang == "zh-hans"
                && let Some(&h_zh) = en_to_zh_hans_builtin_index().get(rest)
            {
                return Some(format!("{m_zh}{h_zh}"));
            }
            None
        }
        "en" => {
            if !contains_cjk(raw) {
                return None;
            }
            // Strip spaces inside CJK compound phrases before matching modifier + head.
            let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
            for &(zh_mod, en_mod) in ZH_MODIFIERS {
                if let Some(rest) = compact.strip_prefix(zh_mod)
                    && !rest.is_empty()
                    && let Some(en_head) = zh_to_en_index().get(rest).copied()
                {
                    return Some(format!("{en_mod} {en_head}"));
                }
            }
            None
        }
        _ => None,
    }
}

fn en_to_locale_index() -> &'static HashMap<String, (&'static str, &'static str, &'static str)> {
    static IDX: OnceLock<HashMap<String, (&'static str, &'static str, &'static str)>> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut m = HashMap::with_capacity(COMMON_TERMS.len());
        for &(en, zh, tw, ja) in COMMON_TERMS {
            m.insert(normalize(en), (zh, tw, ja));
        }
        m
    })
}

fn en_to_zh_hans_builtin_index() -> &'static HashMap<String, &'static str> {
    static IDX: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut m = HashMap::with_capacity(super::effect_params_builtin::BUILTIN_ZH_HANS.len());
        for &(en, zh) in super::effect_params_builtin::BUILTIN_ZH_HANS {
            m.entry(normalize(en)).or_insert(zh);
        }
        m
    })
}

fn en_modifiers_index() -> &'static HashMap<String, (&'static str, &'static str, &'static str)> {
    static IDX: OnceLock<HashMap<String, (&'static str, &'static str, &'static str)>> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut m = HashMap::with_capacity(EN_MODIFIERS.len());
        for &(en, zh, tw, ja) in EN_MODIFIERS {
            m.insert(normalize(en), (zh, tw, ja));
        }
        m
    })
}

fn zh_to_en_index() -> &'static HashMap<String, &'static str> {
    static IDX: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut m = HashMap::with_capacity(COMMON_TERMS.len() * 2 + ZH_ALIASES.len() + super::effect_params_builtin::BUILTIN_ZH_HANS.len());
        // Explicit aliases go first so canonical English choices win when multiple English words
        // share a Chinese translation (e.g. "强度" -> "Strength", "颜色" -> "Color").
        for &(zh, en) in ZH_ALIASES {
            m.insert(normalize(zh), en);
        }
        for &(en, zh, tw, _) in COMMON_TERMS {
            m.entry(normalize(zh)).or_insert(en);
            m.entry(normalize(tw)).or_insert(en);
        }
        for &(en, zh) in super::effect_params_builtin::BUILTIN_ZH_HANS {
            m.entry(normalize(zh)).or_insert(en);
        }
        m
    })
}

// ---------------------------------------------------------------------------------------------
// Curated high-frequency VFX / After Effects / plug-in vocabulary
// Format: (English, Simplified Chinese, Traditional Chinese, Japanese)

const COMMON_TERMS: &[(&str, &str, &str, &str)] = &[
    // Core spatial / numeric / general parameters
    ("Amount", "幅度", "幅度", "量"),
    ("Size", "大小", "大小", "サイズ"),
    ("Position", "位置", "位置", "位置"),
    ("Center", "中心", "中心", "中心"),
    ("Center Point", "中心点", "中心點", "中心点"),
    ("Radius", "半径", "半徑", "半径"),
    ("Radius X", "X 半径", "X 半徑", "半径 X"),
    ("Radius Y", "Y 半径", "Y 半徑", "半径 Y"),
    ("Strength", "强度", "強度", "強さ"),
    ("Intensity", "强度", "強度", "強度"),
    ("Opacity", "不透明度", "不透明度", "不透明度"),
    ("Scale", "缩放", "縮放", "スケール"),
    ("Scaling", "缩放", "縮放", "スケーリング"),
    ("Rotation", "旋转", "旋轉", "回転"),
    ("Rotation X", "X 旋转", "X 旋轉", "X 回転"),
    ("Rotation Y", "Y 旋转", "Y 旋轉", "Y 回転"),
    ("Rotation Z", "Z 旋转", "Z 旋轉", "Z 回転"),
    ("Angle", "角度", "角度", "角度"),
    ("Direction", "方向", "方向", "方向"),
    ("Offset", "偏移", "偏移", "オフセット"),
    ("Distance", "距离", "距離", "距離"),
    ("Width", "宽度", "寬度", "幅"),
    ("Height", "高度", "高度", "高さ"),
    ("Depth", "深度", "深度", "深度"),
    ("Length", "长度", "長度", "長さ"),
    ("Thickness", "粗细", "粗細", "太さ"),
    ("Count", "数量", "數量", "数"),
    ("Density", "密度", "密度", "密度"),
    ("Quality", "质量", "品質", "品質"),
    ("Mode", "模式", "模式", "モード"),
    ("Style", "样式", "樣式", "スタイル"),
    ("Type", "类型", "類型", "種類"),
    ("Method", "方法", "方法", "方式"),
    ("Shape", "形状", "形狀", "シェイプ"),
    ("View", "视图", "檢視", "ビュー"),
    ("Viewing Mode", "查看模式", "檢視模式", "表示モード"),
    ("Render", "渲染", "算圖", "レンダリング"),
    ("Output", "输出", "輸出", "出力"),
    ("Source", "源", "來源", "ソース"),
    ("Layer", "图层", "圖層", "レイヤー"),
    ("Source Layer", "源图层", "來源圖層", "ソースレイヤー"),
    ("Custom Layer", "自定义图层", "自訂圖層", "カスタムレイヤー"),
    ("Back Layer", "背面图层", "背面圖層", "背面レイヤー"),
    ("Gradient Layer", "渐变图层", "漸層圖層", "グラデーションレイヤー"),
    ("Mask", "遮罩", "遮罩", "マスク"),
    ("Masks", "遮罩", "遮罩", "マスク"),
    ("Mask Source", "蒙版来源", "遮罩來源", "マスクソース"),
    ("Mask Input", "遮罩输入", "遮罩輸入", "マスク入力"),
    ("Mask Channel", "遮罩通道", "遮罩色版", "マスクチャンネル"),
    ("Mask Style", "遮罩样式", "遮罩樣式", "マスクスタイル"),
    ("Mask Expansion", "遮罩扩展", "遮罩擴張", "マスクの拡張"),
    ("Invert Mask", "反转遮罩", "反轉遮罩", "マスクを反転"),
    ("Show Mask", "显示遮罩", "顯示遮罩", "マスクを表示"),
    ("Property", "属性", "屬性", "プロパティ"),
    ("Configuration", "配置", "設定", "構成"),
    ("Display Options", "显示选项", "顯示選項", "表示オプション"),
    ("Extra", "附加", "附加", "追加"),
    ("Transform", "变换", "變換", "トランスフォーム"),
    ("Animation", "动画", "動畫", "アニメーション"),
    ("Start", "起点", "起點", "開始"),
    ("End", "终点", "終點", "終了"),
    ("Start Point", "起点", "起點", "開始点"),
    ("End Point", "终点", "終點", "終了点"),
    ("Point", "点", "點", "ポイント"),
    ("Point A", "点 A", "點 A", "ポイント A"),
    ("Point B", "点 B", "點 B", "ポイント B"),
    ("From", "从", "從", "開始"),
    ("To", "到", "到", "終了"),
    ("Top", "顶部", "頂部", "上"),
    ("Bottom", "底部", "底部", "下"),
    ("Left", "左侧", "左側", "左"),
    ("Right", "右侧", "右側", "右"),
    ("Rows", "行", "列", "行"),
    ("Columns", "列", "欄", "列"),
    ("Border", "边界", "邊界", "境界"),
    ("Grid Spacing", "网格间距", "格線間距", "グリッド間隔"),
    ("Completion", "完成度", "完成度", "完了"),
    ("Transition Completion", "过渡完成", "轉場完成", "変換終了"),
    ("Reverse Transition", "反转过渡", "反轉轉場", "トランジションを反転"),
    ("Tracking", "追踪", "追蹤", "トラッキング"),
    ("Detailed Analysis", "详细分析", "詳細分析", "詳細分析"),
    ("Brush Size", "画笔大小", "筆刷大小", "ブラシサイズ"),
    ("Use GPU", "使用 GPU", "使用 GPU", "GPU を使用"),
    // Turbulence / Noise / Fractal / Motion / Particles
    ("Turbulence", "湍流", "湍流", "タービュランス"),
    ("Turbulence Field", "湍流场", "湍流場", "タービュランスフィールド"),
    ("Fractal", "分形", "碎形", "フラクタル"),
    ("Fractal Type", "分形类型", "碎形類型", "フラクタルの種類"),
    ("Fractal Noise", "分形杂色", "碎形雜訊", "フラクタルノイズ"),
    ("Noise", "杂色", "雜訊", "ノイズ"),
    ("Noise Type", "杂色类型", "雜訊類型", "ノイズの種類"),
    ("Evolution", "演化", "演化", "展開"),
    ("Evolution Options", "演化选项", "演化選項", "展開オプション"),
    ("Cycle Evolution", "循环演化", "循環演化", "サイクル展開"),
    ("Cycle (in Revolutions)", "循环(以周为单位)", "循環(以圈為單位)", "サイクル (回転数)"),
    ("Random Seed", "随机种子", "隨機種子", "ランダムシード"),
    ("Seed", "种子", "種子", "シード"),
    ("Complexity", "复杂度", "複雜度", "複雑度"),
    ("Sub Settings", "子设置", "子設定", "サブ設定"),
    ("Sub Influence", "子影响", "子影響", "サブの影響"),
    ("Sub Scaling", "子缩放", "子縮放", "サブのスケール"),
    ("Sub Rotation", "子旋转", "子旋轉", "サブの回転"),
    ("Sub Offset", "子偏移", "子偏移", "サブのオフセット"),
    ("Phase", "相位", "相位", "位相"),
    ("Frequency", "频率", "頻率", "周波数"),
    ("Amplitude", "振幅", "振幅", "振幅"),
    ("Speed", "速度", "速度", "速度"),
    ("Velocity", "速率", "速率", "速度"),
    ("Wavelength", "波长", "波長", "波長"),
    ("Wave Height", "波浪高度", "波浪高度", "波の高さ"),
    ("Wave Width", "波浪宽度", "波浪寬度", "波の幅"),
    ("Wave Speed", "波浪速度", "波浪速度", "波の速度"),
    ("Flow Speed", "流速", "流速", "流速"),
    ("Gravity", "重力", "重力", "重力"),
    ("Resistance", "阻力", "阻力", "抵抗"),
    ("Birth Rate", "产生速率", "產生速率", "発生率"),
    ("Longevity (sec)", "寿命(秒)", "壽命(秒)", "寿命 (秒)"),
    ("Scatter", "散布", "散佈", "散布"),
    ("Shutter Angle", "快门角度", "快門角度", "シャッター角度"),
    ("Shutter Phase", "快门相位", "快門相位", "シャッター位相"),
    ("Motion Blur", "运动模糊", "動態模糊", "モーションブラー"),
    ("Samples", "采样数", "取樣數", "サンプル数"),
    ("Sampling", "采样", "取樣", "サンプリング"),
    ("Iterations", "迭代次数", "疊代次數", "反復回数"),
    ("Smooth", "平滑", "平滑", "滑らか"),
    ("Smoothness", "平滑度", "平滑度", "滑らかさ"),
    ("Smoothing", "平滑", "平滑", "スムージング"),
    // Blur / Feather / Glow / Shadow / Light
    ("Blur", "模糊", "模糊", "ブラー"),
    ("Blurriness", "模糊度", "模糊度", "ブラー"),
    ("Blur Radius", "模糊半径", "模糊半徑", "ブラー半径"),
    ("Blur Size", "模糊大小", "模糊大小", "ブラーサイズ"),
    ("Blur Dimensions", "模糊维度", "模糊維度", "ブラーの方向"),
    ("Max Blur", "最大模糊", "最大模糊", "最大ブラー"),
    ("Blur Start", "模糊起点", "模糊起點", "ブラー開始"),
    ("Blur End", "模糊终点", "模糊終點", "ブラー終了"),
    ("Repeat Edge Pixels", "重复边缘像素", "重複邊緣像素", "エッジピクセルを繰り返す"),
    ("Feather", "羽化", "羽化", "ぼかし"),
    ("Edge Feather", "边缘羽化", "邊緣羽化", "エッジのぼかし"),
    ("Feather Curve", "羽化曲线", "羽化曲線", "ぼかしカーブ"),
    ("Feather Basis", "羽化基准", "羽化基準", "ぼかし基準"),
    ("Softness", "柔和度", "柔和度", "柔らかさ"),
    ("Edge Softness", "边缘柔和度", "邊緣柔和度", "エッジの柔らかさ"),
    ("Edge Fade", "边缘淡出", "邊緣淡出", "エッジフェード"),
    ("Edge Thickness", "边缘厚度", "邊緣厚度", "エッジの太さ"),
    ("Edge Thin", "边缘变薄", "邊緣變薄", "エッジの縮小"),
    ("Edge Threshold", "边缘阈值", "邊緣閾值", "エッジしきい値"),
    ("Edge Curvature", "边缘曲率", "邊緣曲率", "エッジ曲率"),
    ("Shift Edge", "移动边缘", "移動邊緣", "エッジをシフト"),
    ("Sharpness", "锐度", "銳利度", "シャープネス"),
    ("Glow", "发光", "發光", "グロー"),
    ("Glow Threshold", "发光阈值", "發光閾值", "グローしきい値"),
    ("Glow Radius", "发光半径", "發光半徑", "グロー半径"),
    ("Glow Intensity", "发光强度", "發光強度", "グロー強度"),
    ("Threshold", "阈值", "閾值", "しきい値"),
    ("Threshold (dB)", "阈值(dB)", "閾值(dB)", "しきい値 (dB)"),
    ("Attack (ms)", "启动(毫秒)", "啟動(毫秒)", "アタック (ms)"),
    ("Release (ms)", "释放(毫秒)", "釋放(毫秒)", "リリース (ms)"),
    ("Modulation Rate", "调制速率", "調變速率", "モジュレーションレート"),
    ("Waveform Options", "波形选项", "波形選項", "波形オプション"),
    ("Shadow", "阴影", "陰影", "シャドウ"),
    ("Shadows", "阴影", "陰影", "シャドウ"),
    ("Shadow Color", "阴影颜色", "陰影顏色", "シャドウカラー"),
    ("Shadow Source", "阴影源", "陰影來源", "シャドウソース"),
    ("Shadow Only", "只显示阴影", "僅顯示陰影", "シャドウのみ"),
    ("Shadow Behind Layer", "阴影在图层后", "陰影在圖層後", "レイヤー背後にシャドウ"),
    ("Light", "灯光", "燈光", "ライト"),
    ("Light Type", "灯光类型", "燈光類型", "ライトの種類"),
    ("Light Color", "灯光颜色", "燈光顏色", "ライトカラー"),
    ("Light Intensity", "灯光强度", "燈光強度", "ライト強度"),
    ("Light Direction", "灯光方向", "燈光方向", "ライトの方向"),
    ("Light Angle", "光照角度", "光照角度", "ライト角度"),
    ("Light Height", "灯光高度", "燈光高度", "ライトの高さ"),
    ("Light Position", "灯光位置", "燈光位置", "ライトの位置"),
    ("Ambient", "环境光", "環境光", "アンビエント"),
    ("Diffuse", "漫射", "漫射", "拡散"),
    ("Specular", "高光", "高光", "スペキュラー"),
    ("Highlight", "高光", "高光", "ハイライト"),
    ("Highlights", "高光", "高光", "ハイライト"),
    ("Midtones", "中间调", "中間調", "ミッドトーン"),
    ("Rim Light", "边缘光", "邊緣光", "リムライト"),
    ("Roughness", "粗糙度", "粗糙度", "粗さ"),
    ("Metal", "金属", "金屬", "メタル"),
    ("Fade", "淡出", "淡出", "フェード"),
    ("Fade Start", "淡出起点", "淡出起點", "フェード開始"),
    ("Fade End", "淡出终点", "淡出終點", "フェード終了"),
    // Distort / Warp / Optics
    ("Distortion", "扭曲", "扭曲", "ディストーション"),
    ("Displacement", "置换", "置換", "ディスプレイスメント"),
    ("Displace", "置换", "置換", "ディスプレイス"),
    ("Bend", "弯曲", "彎曲", "ベンド"),
    ("Smooth Bend", "平滑弯折", "平滑彎折", "スムーズベンド"),
    ("Bend Point", "弯折点", "彎折點", "ベンドポイント"),
    ("Warp", "变形", "變形", "ワープ"),
    ("Warp Style", "变形样式", "變形樣式", "ワープスタイル"),
    ("Pinch", "收缩", "收縮", "ピンチ"),
    ("Bulge", "凸出", "凸出", "バルジ"),
    ("Refraction", "折射", "折射", "屈折"),
    ("Dispersion", "色散", "色散", "分散"),
    ("Chromatic Aberration", "色差", "色差", "色収差"),
    ("Magnification", "放大倍率", "放大倍率", "倍率"),
    ("Aspect Ratio", "宽高比", "寬高比", "アスペクト比"),
    ("Falloff", "衰减", "衰減", "フォールオフ"),
    ("Falloff Mode", "衰减模式", "衰減模式", "フォールオフモード"),
    ("Falloff Curve", "衰减曲线", "衰減曲線", "フォールオフカーブ"),
    ("Curve", "曲线", "曲線", "カーブ"),
    ("Horizontal", "水平", "水平", "水平"),
    ("Vertical", "垂直", "垂直", "垂直"),
    ("Horizontal Scale", "水平缩放", "水平縮放", "水平スケール"),
    ("Vertical Scale", "垂直缩放", "垂直縮放", "垂直スケール"),
    ("Horizontal Radius", "水平半径", "水平半徑", "水平半径"),
    ("Vertical Radius", "垂直半径", "垂直半徑", "垂直半径"),
    ("Pinning", "固定", "固定", "ピン留め"),
    ("Edge", "边缘", "邊緣", "エッジ"),
    ("Edges", "边缘", "邊緣", "エッジ"),
    ("Edge Mode", "边缘模式", "邊緣模式", "エッジモード"),
    ("Resize Layer", "调整图层大小", "調整圖層大小", "レイヤーをリサイズ"),
    ("Ring Spacing", "环距", "環距", "リング間隔"),
    ("Influence", "影响范围", "影響範圍", "影響"),
    ("Corner Radius", "圆角", "圓角", "角丸"),
    ("Roundness", "圆度", "圓度", "丸み"),
    ("Lens Size", "镜片大小", "鏡片大小", "レンズサイズ"),
    ("Baseline Start", "基线起点", "基線起點", "ベースライン開始"),
    ("Baseline End", "基线终点", "基線終點", "ベースライン終了"),
    ("Direction / Length", "方向/长度", "方向/長度", "方向 / 長さ"),
    ("Chain to Baseline", "基线联动", "基線連動", "ベースラインに連動"),
    ("Far-End Expand", "远端放大", "遠端放大", "遠端拡大"),
    // Color / Keying / Compositing
    ("Color", "颜色", "顏色", "カラー"),
    ("Colors", "颜色", "顏色", "カラー"),
    ("Colorize", "着色", "著色", "カラー化"),
    ("Color Opacity", "颜色不透明度", "顏色不透明度", "カラー不透明度"),
    ("Fill Color", "填充颜色", "填滿顏色", "塗りカラー"),
    ("Stroke Color", "描边颜色", "描邊顏色", "線カラー"),
    ("Stroke Width", "描边宽度", "描邊寬度", "線幅"),
    ("Inside Color", "内部颜色", "內部顏色", "内側カラー"),
    ("Outside Color", "外部颜色", "外部顏色", "外側カラー"),
    ("Background", "背景", "背景", "背景"),
    ("Background Color", "背景颜色", "背景顏色", "背景色"),
    ("Background Blur", "背景模糊", "背景模糊", "背景ブラー"),
    ("Scale Background", "缩放背景", "縮放背景", "背景をスケール"),
    ("Foreground", "前景", "前景", "前景"),
    ("Foreground Color", "前景颜色", "前景顏色", "前景色"),
    ("Tint", "色调", "色調", "色合い"),
    ("Tint Color", "染色颜色", "染色顏色", "着色カラー"),
    ("Tint Amount", "染色量", "染色量", "着色量"),
    ("Key Color", "键颜色", "去背顏色", "キーカラー"),
    ("Brightness", "亮度", "亮度", "明るさ"),
    ("Contrast", "对比度", "對比度", "コントラスト"),
    ("Saturation", "饱和度", "飽和度", "彩度"),
    ("Hue", "色相", "色相", "色相"),
    ("Lightness", "明度", "明度", "明度"),
    ("Exposure", "曝光", "曝光", "露光量"),
    ("Gamma", "伽马", "伽瑪", "ガンマ"),
    ("Gain", "增益", "增益", "ゲイン"),
    ("Black Point", "黑场", "黑場", "黒レベル"),
    ("White Point", "白场", "白場", "白レベル"),
    ("Levels", "色阶", "色階", "レベル"),
    ("Channel", "通道", "色版", "チャンネル"),
    ("Channels", "通道", "色版", "チャンネル"),
    ("Red", "红", "紅", "赤"),
    ("Green", "绿", "綠", "緑"),
    ("Blue", "蓝", "藍", "青"),
    ("Alpha", "Alpha", "Alpha", "アルファ"),
    ("RGB", "RGB", "RGB", "RGB"),
    ("Luminance", "亮度", "亮度", "輝度"),
    ("Chroma", "色度", "色度", "クロマ"),
    ("Tolerance", "容差", "容差", "許容値"),
    ("Matching Tolerance", "匹配容差", "匹配容差", "一致の許容値"),
    ("Matching Softness", "匹配柔和度", "匹配柔和度", "一致の柔らかさ"),
    ("Reduce Chatter", "减少颤动", "減少顫動", "ちらつきを軽減"),
    ("Invert", "反转", "反轉", "反転"),
    ("Invert Alpha", "反转 Alpha", "反轉 Alpha", "アルファを反転"),
    ("Invert Phase", "反转相位", "反轉相位", "位相を反転"),
    ("Invert Bands", "反转色带", "反轉色帶", "バンドを反転"),
    ("Operate On Alpha Channel", "对 Alpha 通道操作", "對 Alpha 色版操作", "アルファチャンネルに適用"),
    ("Keep Original Opacity", "保留原不透明度", "保留原不透明度", "元の不透明度を保持"),
    ("Blend", "混合", "混合", "ブレンド"),
    ("Mix", "混合", "混合", "ミックス"),
    ("Blending Mode", "混合模式", "混合模式", "描画モード"),
    ("Blend Mode", "混合模式", "混合模式", "描画モード"),
    ("Transfer Mode", "混合模式", "混合模式", "描画モード"),
    ("Blend With Original", "与原始图像混合", "與原始影像混合", "元の画像とブレンド"),
    ("Blend w. Original", "与原始图像混合", "與原始影像混合", "元の画像とブレンド"),
    ("Composite On Original", "在原始图像上合成", "在原始影像上合成", "元の画像に合成"),
    ("Overflow", "溢出", "溢位", "オーバーフロー"),
    // Common popup / dropdown options & blend modes
    ("None", "无", "無", "なし"),
    ("All", "全部", "全部", "すべて"),
    ("Auto", "自动", "自動", "自動"),
    ("Automatic", "自动", "自動", "自動"),
    ("Manual", "手动", "手動", "手動"),
    ("Custom", "自定义", "自訂", "カスタム"),
    ("Default", "默认", "預設", "デフォルト"),
    ("Standard", "标准", "標準", "標準"),
    ("Fast", "快速", "快速", "高速"),
    ("Faster", "更快", "更快", "より高速"),
    ("Draft", "草稿", "草稿", "ドラフト"),
    ("Low", "低", "低", "低"),
    ("Medium", "中", "中", "中"),
    ("High", "高", "高", "高"),
    ("High Quality", "高质量", "高品質", "高品質"),
    ("Best", "最佳", "最佳", "最高"),
    ("Full", "完整", "完整", "フル"),
    ("On", "开", "開", "オン"),
    ("Off", "关", "關", "オフ"),
    ("Yes", "是", "是", "はい"),
    ("No", "否", "否", "いいえ"),
    ("Linear", "线性", "線性", "リニア"),
    ("Ease In", "缓入", "緩入", "イーズイン"),
    ("Ease Out", "缓出", "緩出", "イーズアウト"),
    ("Ease In Out", "缓入缓出", "緩入緩出", "イーズインアウト"),
    ("Sine", "正弦", "正弦", "サイン"),
    ("Triangle", "三角", "三角", "三角"),
    ("Square", "方形", "方形", "正方形"),
    ("Circle", "圆形", "圓形", "円"),
    ("Ellipse", "椭圆", "橢圓", "楕円"),
    ("Polygon", "多边形", "多邊形", "多角形"),
    ("Star", "星星", "星形", "星"),
    ("Heart", "心形", "心形", "ハート"),
    ("Round", "圆形", "圓形", "丸"),
    ("Ramp Up", "向上斜坡", "向上斜坡", "上りランプ"),
    ("Ramp Down", "向下斜坡", "向下斜坡", "下りランプ"),
    ("Bounce", "弹跳", "彈跳", "バウンス"),
    ("Elastic", "弹性", "彈性", "エラスティック"),
    ("Back", "回弹", "回彈", "バック"),
    ("Expo", "指数", "指數", "指数"),
    ("Wave", "波浪", "波浪", "波"),
    ("Reverse Shape", "反转曲线", "反轉曲線", "カーブを反転"),
    ("Curve Frequency", "曲线频率", "曲線頻率", "カーブ周波数"),
    ("Curve Strength", "曲线强度", "曲線強度", "カーブ強度"),
    ("Curve Decay", "曲线衰减", "曲線衰減", "カーブ減衰"),
    ("Sharp", "尖锐", "尖銳", "シャープ"),
    ("Bilinear", "双线性", "雙線性", "バイリニア"),
    ("Bicubic", "双三次", "雙三次", "バイキュービック"),
    ("Nearest", "最近邻", "最近鄰", "ニアレスト"),
    ("Horizontal and Vertical", "水平和垂直", "水平和垂直", "水平および垂直"),
    ("Minimum", "最小", "最小", "最小"),
    ("Maximum", "最大", "最大", "最大"),
    ("Min", "最小", "最小", "最小"),
    ("Max", "最大", "最大", "最大"),
    ("Normal", "正常", "正常", "通常"),
    ("Add", "相加", "相加", "加算"),
    ("Subtract", "相减", "相減", "減算"),
    ("Multiply", "正片叠底", "色彩增值", "乗算"),
    ("Screen", "滤色", "濾色", "スクリーン"),
    ("Overlay", "叠加", "覆蓋", "オーバーレイ"),
    ("Soft Light", "柔光", "柔光", "ソフトライト"),
    ("Hard Light", "强光", "強光", "ハードライト"),
    ("Lighten", "变亮", "變亮", "比較 (明)"),
    ("Darken", "变暗", "變暗", "比較 (暗)"),
    ("Difference", "差值", "差異化", "差の絶対値"),
    ("Exclusion", "排除", "排除", "除外"),
    ("Composite", "合成", "合成", "合成"),
    ("Final Output", "最终输出", "最終輸出", "最終出力"),
    ("Source Only", "仅源", "僅來源", "ソースのみ"),
    ("Matte Only", "仅遮罩", "僅遮罩", "マットのみ"),
    ("Matte", "遮罩", "遮罩", "マット"),
    ("Transparent", "透明", "透明", "透明"),
    ("Wrap", "环绕", "環繞", "ラップ"),
    ("Wrap Back", "向后环绕", "向後環繞", "折り返し"),
    ("Repeat", "重复", "重複", "繰り返し"),
    ("Mirror", "镜像", "鏡像", "ミラー"),
    ("Clamp", "钳制", "鉗制", "クランプ"),
    ("Clip", "裁剪", "裁切", "クリップ"),
    ("Stretch", "拉伸", "拉伸", "ストレッチ"),
    ("Stretch Edge", "拉伸边缘", "拉伸邊緣", "エッジをストレッチ"),
    ("Stretch to Fit", "拉伸以适应", "拉伸以符合", "画面に合わせて伸縮"),
    ("Static", "静态", "靜態", "静的"),
    ("Discrete", "离散", "離散", "離散"),
    ("Pixel Motion", "像素运动", "像素動態", "ピクセルモーション"),
    ("Point Light", "点光源", "點光源", "ポイントライト"),
    ("Distant Light", "平行光", "平行光", "平行ライト"),
    ("Using RGB", "使用 RGB", "使用 RGB", "RGB を使用"),
    ("Using Hue", "使用色相", "使用色相", "色相を使用"),
    ("Using Chroma", "使用色度", "使用色度", "クロマを使用"),
    ("Original Layer Color", "原图层颜色", "原圖層顏色", "元のレイヤーカラー"),
    ("Layer Mask", "图层蒙版", "圖層遮罩", "レイヤーマスク"),
    ("Alpha Channel", "Alpha 通道", "Alpha 色版", "アルファチャンネル"),
    ("Gradient", "渐变", "漸層", "グラデーション"),
    ("Glow Only", "仅光晕", "僅光暈", "グローのみ"),
    ("Effects & Masks", "效果和遮罩", "效果與遮罩", "エフェクトとマスク"),
    ("Object ID", "对象 ID", "物件 ID", "オブジェクト ID"),
    ("Material ID", "材质 ID", "材質 ID", "マテリアル ID"),
    // Text layers, selectors, Path Options, More Options, and Inter-Character Blending.
    ("Text", "文本", "文字", "テキスト"),
    ("Path Options", "路径选项", "路徑選項", "パスオプション"),
    ("More Options", "更多选项", "更多選項", "その他のオプション"),
    ("Animators", "动画器", "動畫器", "アニメーター"),
    ("Animator", "动画器", "動畫器", "アニメーター"),
    ("Selectors", "选择器", "選擇器", "セレクター"),
    ("Properties", "属性", "屬性", "プロパティ"),
    ("Range Selector", "范围选择器", "範圍選擇器", "範囲セレクター"),
    ("Wiggly Selector", "摆动选择器", "擺動選擇器", "ウィグリーセレクター"),
    ("Expression Selector", "表达式选择器", "運算式選擇器", "エクスプレッションセレクター"),
    ("Advanced", "高级", "進階", "高度"),
    ("Units", "单位", "單位", "単位"),
    ("Based On", "依据", "依據", "基準"),
    ("Ease High", "缓和度高", "緩和度高", "イーズ高い"),
    ("Ease Low", "缓和度低", "緩和度低", "イーズ低い"),
    ("Randomize Order", "随机排序", "隨機排序", "順序をランダム化"),
    ("Percentage", "百分比", "百分比", "パーセント"),
    ("Index", "索引", "索引", "インデックス"),
    ("Characters", "字符", "字元", "文字"),
    ("Characters Excluding Spaces", "不含空格的字符", "不含空格的字元", "スペースを除く文字"),
    ("Words", "字", "字詞", "単語"),
    ("Lines", "行", "行", "行"),
    ("Intersect", "相交", "相交", "交差"),
    ("Max Amount", "最大数量", "最大數量", "最大量"),
    ("Min Amount", "最小数量", "最小數量", "最小量"),
    ("Wiggles/Second", "摆动/秒", "擺動/秒", "ウィグル/秒"),
    ("Correlation", "相关性", "相關性", "相関"),
    ("Temporal Phase", "时间相位", "時間相位", "時間位相"),
    ("Spatial Phase", "空间相位", "空間相位", "空間位相"),
    ("Lock Dimensions", "锁定维度", "鎖定維度", "次元を固定"),
    ("Source Text", "源文本", "來源文字", "ソーステキスト"),
    ("Path", "路径", "路徑", "パス"),
    ("Reverse Path", "反转路径", "反轉路徑", "パスを反転"),
    ("Perpendicular To Path", "垂直于路径", "垂直於路徑", "パスに対して垂直"),
    ("Force Alignment", "强制对齐", "強制對齊", "強制整列"),
    ("First Margin", "首边距", "首邊距", "最初のマージン"),
    ("Last Margin", "末边距", "末邊距", "最後のマージン"),
    ("Anchor Point Grouping", "锚点分组", "錨點分組", "アンカーポイントのグループ化"),
    ("Character", "字符", "字元", "文字"),
    ("Word", "字", "字詞", "単語"),
    ("Line", "行", "行", "行"),
    ("Grouping Alignment", "分组对齐", "分組對齊", "グループの整列"),
    ("Fill & Stroke", "填充和描边", "填色與筆畫", "塗りと線"),
    ("Per Character Palette", "按字符面板", "依字元面板", "文字ごとのパレット"),
    ("All Fills Over All Strokes", "所有填充在描边之上", "所有填色在筆畫之上", "すべての塗りを線の上に"),
    ("All Strokes Over All Fills", "所有描边在填充之上", "所有筆畫在填色之上", "すべての線を塗りの上に"),
    ("Inter-Character Blending", "字符间混合", "字元間混合", "文字間の描画モード"),
    ("Anchor Point", "锚点", "錨點", "アンカーポイント"),
    ("Skew", "倾斜", "傾斜", "傾斜"),
    ("Skew Axis", "倾斜轴", "傾斜軸", "傾斜軸"),
    ("X Rotation", "X 旋转", "X 旋轉", "X 回転"),
    ("Y Rotation", "Y 旋转", "Y 旋轉", "Y 回転"),
    ("Z Rotation", "Z 旋转", "Z 旋轉", "Z 回転"),
    ("Line Anchor", "行锚点", "行錨點", "行アンカー"),
    ("Line Spacing", "行间距", "行間距", "行間隔"),
    ("Character Offset", "字符偏移", "字元偏移", "文字オフセット"),
    ("Character Value", "字符值", "字元值", "文字値"),
    ("Character Alignment", "字符对齐", "字元對齊", "文字の整列"),
    ("Left or Top", "左或顶", "左或頂", "左または上"),
    ("Right or Bottom", "右或底", "右或底", "右または下"),
    ("Adjust Kerning", "调整字距微调", "調整字距微調", "カーニングを調整"),
    ("Character Range", "字符范围", "字元範圍", "文字範囲"),
    ("Preserve Case & Digits", "保留大小写和数字", "保留大小寫與數字", "大文字・小文字と数字を維持"),
    ("Full Unicode", "完整 Unicode", "完整 Unicode", "完全な Unicode"),
    ("Fill Hue", "填充色相", "填色色相", "塗りの色相"),
    ("Fill Saturation", "填充饱和度", "填色飽和度", "塗りの彩度"),
    ("Fill Brightness", "填充亮度", "填色亮度", "塗りの明度"),
    ("Fill Opacity", "填充不透明度", "填色不透明度", "塗りの不透明度"),
    ("Stroke Hue", "描边色相", "筆畫色相", "線の色相"),
    ("Stroke Saturation", "描边饱和度", "筆畫飽和度", "線の彩度"),
    ("Stroke Brightness", "描边亮度", "筆畫亮度", "線の明度"),
    ("Stroke Opacity", "描边不透明度", "筆畫不透明度", "線の不透明度"),
    ("Front Color", "正面颜色", "正面顏色", "フロントカラー"),
    ("Bevel Color", "斜面颜色", "斜面顏色", "ベベルカラー"),
    ("Side Color", "侧面颜色", "側面顏色", "サイドカラー"),
    ("Back Color", "背面颜色", "背面顏色", "バックカラー"),
    ("Tracking Type", "字距类型", "字距類型", "トラッキングの種類"),
    ("Before & After", "前后", "前後", "前後"),
    ("Before", "之前", "之前", "前"),
    ("After", "之后", "之後", "後"),
    ("Tracking Amount", "字距数量", "字距數量", "トラッキング量"),
    ("Color Burn", "颜色加深", "色彩加深", "焼き込みカラー"),
    ("Linear Burn", "线性加深", "線性加深", "焼き込み (リニア)"),
    ("Darker Color", "深色", "深色", "カラー比較 (暗)"),
    ("Color Dodge", "颜色减淡", "色彩減淡", "覆い焼きカラー"),
    ("Lighter Color", "浅色", "淺色", "カラー比較 (明)"),
    ("Linear Light", "线性光", "線性光", "リニアライト"),
    ("Vivid Light", "亮光", "亮光", "ビビッドライト"),
    ("Pin Light", "点光", "點光", "ピンライト"),
    ("Hard Mix", "实色混合", "實色混合", "ハードミックス"),
    ("Divide", "划分", "分割", "除算"),
    ("Luminosity", "明度", "明度", "輝度"),
];

/// Curated leading modifiers for safe 2-part English → CJK compound translation
/// (e.g. "Horizontal" + "Radius" -> "水平半径", "Mask" + "Feather" -> "遮罩羽化").
const EN_MODIFIERS: &[(&str, &str, &str, &str)] = &[
    ("Horizontal", "水平", "水平", "水平"),
    ("Vertical", "垂直", "垂直", "垂直"),
    ("Inner", "内", "內", "内側"),
    ("Outer", "外", "外", "外側"),
    ("Primary", "主", "主", "メイン"),
    ("Secondary", "副", "副", "サブ"),
    ("Min", "最小", "最小", "最小"),
    ("Minimum", "最小", "最小", "最小"),
    ("Max", "最大", "最大", "最大"),
    ("Maximum", "最大", "最大", "最大"),
    ("Start", "起始", "起始", "開始"),
    ("End", "结束", "結束", "終了"),
    ("Global", "全局", "全域", "グローバル"),
    ("Master", "总", "總", "マスター"),
    ("Custom", "自定义", "自訂", "カスタム"),
    ("Mask", "遮罩", "遮罩", "マスク"),
    ("Edge", "边缘", "邊緣", "エッジ"),
    ("Blur", "模糊", "模糊", "ブラー"),
    ("Glow", "发光", "發光", "グロー"),
    ("Shadow", "阴影", "陰影", "シャドウ"),
    ("Light", "灯光", "燈光", "ライト"),
    ("Color", "颜色", "顏色", "カラー"),
    ("Background", "背景", "背景", "背景"),
    ("Foreground", "前景", "前景", "前景"),
    ("Source", "源", "來源", "ソース"),
    ("Target", "目标", "目標", "ターゲット"),
    ("Layer", "图层", "圖層", "レイヤー"),
    ("Alpha", "Alpha ", "Alpha ", "アルファ"),
    ("Noise", "杂色", "雜訊", "ノイズ"),
    ("Wave", "波浪", "波浪", "波"),
    ("Invert", "反转", "反轉", "反転"),
    ("Enable", "启用", "啟用", "有効"),
    ("Show", "显示", "顯示", "表示"),
    ("Use", "使用", "使用", "使用"),
];

/// Curated leading modifiers for safe 2-part Chinese → English compound translation
/// (longest prefixes first so "自定义" matches before "自", etc.).
const ZH_MODIFIERS: &[(&str, &str)] = &[
    ("自定义", "Custom"),
    ("自訂", "Custom"),
    ("水平", "Horizontal"),
    ("垂直", "Vertical"),
    ("背景", "Background"),
    ("前景", "Foreground"),
    ("遮罩", "Mask"),
    ("蒙版", "Mask"),
    ("边缘", "Edge"),
    ("邊緣", "Edge"),
    ("模糊", "Blur"),
    ("发光", "Glow"),
    ("發光", "Glow"),
    ("阴影", "Shadow"),
    ("陰影", "Shadow"),
    ("灯光", "Light"),
    ("燈光", "Light"),
    ("光照", "Light"),
    ("颜色", "Color"),
    ("顏色", "Color"),
    ("杂色", "Noise"),
    ("雜訊", "Noise"),
    ("波浪", "Wave"),
    ("湍流", "Turbulence"),
    ("图层", "Layer"),
    ("圖層", "Layer"),
    ("最大", "Max"),
    ("最小", "Min"),
    ("起始", "Start"),
    ("结束", "End"),
    ("結束", "End"),
    ("全局", "Global"),
    ("反转", "Invert"),
    ("反轉", "Invert"),
    ("启用", "Enable"),
    ("啟用", "Enable"),
    ("显示", "Show"),
    ("顯示", "Show"),
    ("使用", "Use"),
    ("内部", "Inner"),
    ("內部", "Inner"),
    ("外部", "Outer"),
    ("内", "Inner"),
    ("內", "Inner"),
    ("外", "Outer"),
    ("主", "Primary"),
    ("副", "Secondary"),
    ("总", "Master"),
    ("總", "Master"),
];

/// Preferred reverse mappings & common Chinese synonyms -> canonical English.
const ZH_ALIASES: &[(&str, &str)] = &[
    ("幅度", "Amount"),
    ("强度", "Strength"),
    ("力度", "Strength"),
    ("大小", "Size"),
    ("尺寸", "Size"),
    ("位置", "Position"),
    ("中心", "Center"),
    ("中心点", "Center Point"),
    ("半径", "Radius"),
    ("颜色", "Color"),
    ("背景色", "Background Color"),
    ("前景色", "Foreground Color"),
    ("蒙版", "Mask"),
    ("遮罩", "Mask"),
    ("遮罩羽化", "Mask Feather"),
    ("反转蒙版", "Invert Mask"),
    ("蒙版扩展", "Mask Expansion"),
    ("弯折", "Bend"),
    ("弯曲", "Bend"),
    ("启用模糊", "Blur"),
    ("启用淡出", "Fade"),
    ("启用弯折", "Bend"),
    ("只显示阴影", "Shadow Only"),
    ("混合", "Mix"),
    ("染色", "Tint Amount"),
    ("来源模式", "Source Mode"),
    ("提取方式", "Extract Mode"),
    ("反转提取", "Invert Extract"),
    ("折射强度", "Refraction"),
    ("色散强度", "Dispersion"),
    ("高光强度", "Highlight"),
    ("磨砂", "Frost"),
    ("玻璃雾气", "Fog"),
    ("下落流速", "Flow Speed"),
    ("总置换强度", "Master Displacement"),
    ("镜内模糊", "Inner Blur"),
    ("蒙版渐变", "Mask Gradient"),
    ("距边缘", "From Edge"),
    ("蒙版区域过渡", "Mask Region Transition"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use effectcraft_engine::config::MemoryConfig;

    #[test]
    fn translates_common_terms_to_chinese_and_japanese() {
        assert_eq!(translate_with("zh-hans", None, "Amount", None), "幅度");
        assert_eq!(translate_with("zh-hans", None, "Size", None), "大小");
        assert_eq!(translate_with("zh-hans", None, "Position", None), "位置");
        assert_eq!(translate_with("zh-hans", None, "Turbulence Field", None), "湍流场");
        assert_eq!(translate_with("zh-hans", None, "  turbulence   field ", None), "湍流场");
        assert_eq!(translate_with("zh-hans", None, "Blend With Original", None), "与原始图像混合");
        assert_eq!(translate_with("zh-hant", None, "Turbulence Field", None), "湍流場");
        assert_eq!(translate_with("ja", None, "Turbulence Field", None), "タービュランスフィールド");
    }

    #[test]
    fn translates_chinese_plugin_params_to_english_when_ui_is_english() {
        assert_eq!(translate_with("en", None, "幅度", None), "Amount");
        assert_eq!(translate_with("en", None, "大小", None), "Size");
        assert_eq!(translate_with("en", None, "位置", None), "Position");
        assert_eq!(translate_with("en", None, "湍流场", None), "Turbulence Field");
        assert_eq!(translate_with("en", None, "模糊大小", None), "Blur Size");
        assert_eq!(translate_with("en", None, "反转蒙版", None), "Invert Mask");
        assert_eq!(translate_with("en", None, "羽化 %", None), "Feather %");
        assert_eq!(translate_with("en", None, "边缘曲率 px", None), "Edge Curvature px");
        // English labels remain untouched in English UI.
        assert_eq!(translate_with("en", None, "Turbulence Field", None), "Turbulence Field");
        assert_eq!(translate_with("en", None, "Blurriness", None), "Blurriness");
    }

    #[test]
    fn preserves_trailing_indices_units_and_parenthesized_tags() {
        assert_eq!(translate_with("zh-hans", None, "Color 1", None), "颜色 1");
        assert_eq!(translate_with("zh-hans", None, "Color 2", None), "颜色 2");
        assert_eq!(translate_with("zh-hans", None, "Radius (px)", None), "半径 (px)");
        assert_eq!(translate_with("zh-hans", None, "Refraction %", None), "折射 %");
        assert_eq!(translate_with("zh-hans", None, "Scale X", None), "缩放 X");
        assert_eq!(translate_with("en", None, "颜色 1", None), "Color 1");
        assert_eq!(translate_with("en", None, "模糊半径 (px)", None), "Blur Radius (px)");
    }

    #[test]
    fn composes_curated_modifier_plus_noun_and_leaves_unknowns_alone() {
        assert_eq!(translate_with("zh-hans", None, "Inner Glow", None), "内发光");
        assert_eq!(translate_with("zh-hans", None, "Outer Radius", None), "外半径");
        assert_eq!(translate_with("zh-hans", None, "Mask Feather", None), "遮罩羽化");
        assert_eq!(translate_with("zh-hans", None, "Shadow Offset", None), "阴影偏移");
        assert_eq!(translate_with("en", None, "遮罩羽化", None), "Mask Feather");
        assert_eq!(translate_with("en", None, "水平半径", None), "Horizontal Radius");
        // Unknown / brand terms must never be half-translated into gibberish.
        assert_eq!(translate_with("zh-hans", None, "Turbulence Frobnitz", None), "Turbulence Frobnitz");
        assert_eq!(translate_with("zh-hans", None, "mos_blur", None), "mos_blur");
        assert_eq!(translate_with("en", None, "莫斯专属特效", None), "莫斯专属特效");
    }

    #[test]
    fn external_pack_supports_flat_common_and_per_plugin_overrides() {
        let config = MemoryConfig::default();
        config
            .write(
                "Plug-ins/translations/zh-hans.json",
                r#"{
                    "Custom Knob": "自定义旋钮",
                    "common": {
                        "Amount": "全局幅度"
                    },
                    "plugins": {
                        "mos.blur": {
                            "_name": "mos_模糊",
                            "Amount": "模糊强度"
                        }
                    }
                }"#,
            )
            .unwrap();
        let store = Translations::default();
        let pack = store.for_language("zh-hans", Some(&config));
        assert_eq!(translate_with("zh-hans", None, "Custom Knob", Some(&pack)), "自定义旋钮");
        assert_eq!(translate_with("zh-hans", Some("other.fx"), "Amount", Some(&pack)), "全局幅度");
        assert_eq!(translate_with("zh-hans", Some("mos.blur"), "Amount", Some(&pack)), "模糊强度");
        assert_eq!(pack.lookup_effect_name("mos.blur", "mos_blur"), Some("mos_模糊"));
    }

    #[test]
    fn missing_or_invalid_external_pack_falls_back_to_builtin_glossary() {
        let config = MemoryConfig::default();
        config.write("Plug-ins/translations/zh-hans.json", "not json").unwrap();
        let store = Translations::default();
        let pack = store.for_language("zh-hans", Some(&config));
        assert!(pack.is_empty());
        assert_eq!(translate_with("zh-hans", None, "Turbulence Field", Some(&pack)), "湍流场");
    }

    #[test]
    fn sync_current_drives_thread_local_label_search_and_effect_name() {
        let config = MemoryConfig::default();
        config.write("Plug-ins/translations/zh-hans.json", r#"{"plugins":{"mos.blur":{"_name":"mos_模糊","Amount":"模糊强度"}}}"#).unwrap();
        let store = Translations::default();
        super::super::ui::set_current("zh-hans");
        store.sync_current("zh-hans", Some(&config));
        assert_eq!(label(Some("mos.blur"), "Amount"), "模糊强度");
        assert_eq!(label(Some("other.fx"), "Turbulence Field"), "湍流场");
        assert_eq!(external_effect_name("mos.blur", "mos_blur").as_deref(), Some("mos_模糊"));
        assert!(matches(Some("other.fx"), "Turbulence Field", "湍流"));
        assert!(matches(Some("other.fx"), "Turbulence Field", "turbulence"));
        clear_active_pack();
        super::super::ui::set_current("en");
    }

    #[test]
    fn text_selector_labels_and_indexed_names_translate_in_zh_hans() {
        let cases = [
            ("Units", "单位"),
            ("Based On", "依据"),
            ("Ease High", "缓和度高"),
            ("Randomize Order", "随机排序"),
            ("Percentage", "百分比"),
            ("Characters Excluding Spaces", "不含空格的字符"),
            ("Bounce", "弹跳"),
            ("Wave", "波浪"),
            ("Reverse Shape", "反转曲线"),
            ("Curve Frequency", "曲线频率"),
            ("Curve Strength", "曲线强度"),
            ("Curve Decay", "曲线衰减"),
            ("Range Selector 1", "范围选择器 1"),
            ("Animator 1", "动画器 1"),
        ];
        for (raw, expected) in cases {
            assert_eq!(translate_with("zh-hans", None, raw, None), expected, "{raw}");
            assert_eq!(translate_with("en", None, raw, None), raw, "{raw} in en");
        }
    }

    #[test]
    fn reloads_pack_when_file_content_changes() {
        let config = MemoryConfig::default();
        config.write("Plug-ins/translations/zh-hans.json", r#"{"Custom Knob":"旧译文"}"#).unwrap();
        let store = Translations::default();
        let first = store.for_language("zh-hans", Some(&config));
        assert_eq!(translate_with("zh-hans", None, "Custom Knob", Some(&first)), "旧译文");

        config.write("Plug-ins/translations/zh-hans.json", r#"{"Custom Knob":"新译文"}"#).unwrap();
        let second = store.for_language("zh-hans", Some(&config));
        assert_eq!(translate_with("zh-hans", None, "Custom Knob", Some(&second)), "新译文");

        config.remove("Plug-ins/translations/zh-hans.json").unwrap();
        let removed = store.for_language("zh-hans", Some(&config));
        assert!(removed.is_empty());
    }

    #[test]
    fn every_builtin_effect_string_is_translated_in_zh_hans() {
        use effectcraft_engine::project::build::Ids;
        use effectcraft_engine::project::{Node, ParamUi, PropGroup};
        use std::collections::BTreeSet;

        /// Technical acronyms, color-space IDs, axis orders, and math formulas intentionally kept
        /// verbatim in Simplified Chinese.
        const VERBATIM: &[&str] = &[
            "1x",
            "2x",
            "3x",
            "4x",
            "ACES2065-1",
            "ACEScct",
            "ACEScg",
            "ARGB",
            "ASC CDL v1.2",
            "Alpha",
            "Alpha 1",
            "Alpha 2",
            "CCC ID",
            "CIE-XYZ-D65",
            "CryptoAsset",
            "CryptoMaterial",
            "CryptoObject",
            "Display P3",
            "FOV",
            "H",
            "HDTV (Rec. 709)",
            "HLS",
            "ID",
            "L",
            "LUT",
            "Lab",
            "NTSC",
            "PAL",
            "RGB",
            "RGBA",
            "Rec. 2020",
            "Rec.1886 Rec.709",
            "Rec.2100-PQ",
            "S",
            "SMPTE HH:MM:SS:FF",
            "UnMult",
            "X",
            "X, Y, Z",
            "X, Z, Y",
            "XY",
            "XYZ",
            "XZ",
            "XZY",
            "Y",
            "Y, X, Z",
            "Y, Z, X",
            "YIQ",
            "YUV",
            "YXZ",
            "YZ",
            "YZX",
            "Z",
            "Z, X, Y",
            "Z, Y, X",
            "ZXY",
            "ZYX",
            "sRGB",
            "sRGB IEC61966-2.1",
            "z = z^2 + c",
            "z = z^3 + c",
            "z = z^4 + c",
        ];

        fn walk(g: &PropGroup, all: &mut BTreeSet<String>, is_root: bool) {
            if !is_root && !g.name.is_empty() {
                all.insert(g.name.clone());
            }
            for c in &g.children {
                match c {
                    Node::Prop(pr) => {
                        if matches!(pr.ui, ParamUi::Hidden) {
                            continue;
                        }
                        if !pr.name.is_empty() {
                            all.insert(pr.name.clone());
                        }
                        if let ParamUi::Popup { options } = &pr.ui {
                            for o in options {
                                if !o.is_empty() {
                                    all.insert(o.clone());
                                }
                            }
                        }
                    }
                    Node::Group(sg) => walk(sg, all, false),
                }
            }
        }

        let mut all = BTreeSet::new();
        for &opt in &effectcraft_engine::effects::LAYER_SOURCE_OPTIONS {
            all.insert(opt.to_string());
        }
        let mut next_id = 1u64;
        let mut ids = Ids(&mut next_id);
        for spec in effectcraft_engine::effects::registry() {
            let g = effectcraft_engine::effects::instantiate(spec, &mut ids, spec.name, [1920.0, 1080.0]);
            walk(&g, &mut all, true);
        }
        let verbatim: BTreeSet<&str> = VERBATIM.iter().copied().collect();
        let untranslated: Vec<String> = all
            .into_iter()
            .filter(|s| contains_ascii_alpha(s) && !verbatim.contains(s.as_str()) && translate_with("zh-hans", None, s, None).as_ref() == s.as_str())
            .collect();
        assert!(untranslated.is_empty(), "untranslated built-in effect strings ({}): {untranslated:#?}", untranslated.len());
    }
}
