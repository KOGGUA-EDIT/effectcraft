//! Effect Manager: standalone dockable 3-level effect & preset organizer.
//!
//! Replicates the Effects & Presets look and feel while adding:
//! 1. **Auto Categories** mode: built-in categories stay flat at Level 1, while third-party
//!    plug-ins sharing a suite/vendor prefix (e.g. `BCC *`, `Sapphire *`, `Red Giant *`) are
//!    automatically grouped under a Level-1 vendor folder with customizable order, rename, hide,
//!    category overrides, and JSON layout import/export.
//! 2. **Custom** mode: a 3-level user-defined folder tree where effects and presets can be
//!    organized, renamed, reordered, and dragged in freely.

use std::collections::{BTreeMap, BTreeSet};

use egui::{Align2, Color32, Rect, Sense, Stroke, pos2, vec2};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::a11y;
use crate::i18n::tr;
use crate::icons::{self, Icon};
use crate::panels::effects_presets::{depth_keeps, match_range, push_recent};
use crate::panels::{DragPayload, PresetRef};
use crate::theme::Tokens;
use crate::{EffectcraftApp, widgets};

const ROW_H: f32 = 21.0;
const MAX_CUSTOM_DEPTH: usize = 3;
const CONFIG_KEY: &str = "effect_manager.json";

const BUILTIN_CATEGORIES: &[&str] = &[
    "3D Channel",
    "Audio",
    "Blur & Sharpen",
    "Channel",
    "Color Correction",
    "Distort",
    "Expression Controls",
    "Generate",
    "Immersive Video",
    "Keying",
    "Matte",
    "Noise & Grain",
    "Obsolete",
    "Paint",
    "Perspective",
    "Simulation",
    "Stylize",
    "Text",
    "Time",
    "Transition",
    "Utility",
    "Video",
];

const MULTI_WORD_VENDORS: &[&str] =
    &["Red Giant", "Magic Bullet", "Video Copilot", "Boris FX", "RE:Vision", "NewBlue", "FilmConvert", "Deep Glow", "Optical Flares"];

const SINGLE_TOKEN_VENDORS: &[&str] =
    &["BCC", "Sapphire", "S_", "RG", "Universe", "OFX", "Twixtor", "Trapcode", "VFX", "Dehancer", "Rowbyte", "HitFilm", "GenArts", "KBar"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerMode {
    #[default]
    Auto,
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomItem {
    Effect { id: String },
    Preset { name: String, path: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomFolder {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub children: Vec<CustomFolder>,
    #[serde(default)]
    pub items: Vec<CustomItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectManagerConfig {
    #[serde(default)]
    pub mode: ManagerMode,
    #[serde(default)]
    pub vendor_order: Vec<String>,
    #[serde(default)]
    pub hidden_vendors: Vec<String>,
    #[serde(default)]
    pub show_hidden: bool,
    #[serde(default)]
    pub vendor_renames: BTreeMap<String, String>,
    #[serde(default)]
    pub extra_vendors: Vec<String>,
    #[serde(default)]
    pub category_overrides: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub custom_folders: Vec<CustomFolder>,
    #[serde(default = "default_next_id")]
    pub next_folder_id: u64,
}

fn default_next_id() -> u64 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VendorMove<'a> {
    Top,
    Up,
    Down,
    Before(&'a str),
}

impl EffectManagerConfig {
    pub fn load_from(config: &dyn effectcraft_engine::config::ConfigStore) -> Self {
        match config.read_bounded(CONFIG_KEY, 2 * 1024 * 1024) {
            Ok(Some(text)) => serde_json::from_str::<Self>(&text).unwrap_or_default(),
            _ => Self::default(),
        }
    }

    pub fn save_to(&self, config: &dyn effectcraft_engine::config::ConfigStore) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = config.write(CONFIG_KEY, &text);
        }
    }

    pub fn alloc_folder_id(&mut self) -> String {
        let id = self.next_folder_id.max(1);
        self.next_folder_id = id + 1;
        format!("cf-{id}")
    }

    pub fn add_custom_folder(&mut self, parent_id: Option<&str>, name: &str) -> Result<String, &'static str> {
        let trimmed = name.trim();
        let label = if trimmed.is_empty() { "New Folder" } else { trimmed };
        let new_id = self.alloc_folder_id();
        let folder = CustomFolder { id: new_id.clone(), name: label.to_string(), children: Vec::new(), items: Vec::new() };
        let Some(pid) = parent_id else {
            self.custom_folders.push(folder);
            return Ok(new_id);
        };
        if insert_subfolder(&mut self.custom_folders, pid, 1, folder)? { Ok(new_id) } else { Err("Parent folder not found") }
    }

    pub fn rename_custom_folder(&mut self, id: &str, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(f) = find_folder_mut(&mut self.custom_folders, id) {
            f.name = trimmed.to_string();
            true
        } else {
            false
        }
    }

    pub fn delete_custom_folder(&mut self, id: &str) -> bool {
        delete_folder_rec(&mut self.custom_folders, id)
    }

    pub fn move_custom_folder(&mut self, id: &str, delta: isize) -> bool {
        move_folder_rec(&mut self.custom_folders, id, delta)
    }

    pub fn add_item_to_folder(&mut self, folder_id: &str, item: CustomItem) -> bool {
        let Some(f) = find_folder_mut(&mut self.custom_folders, folder_id) else {
            return false;
        };
        if !f.items.contains(&item) {
            f.items.push(item);
        }
        true
    }

    pub fn remove_item_from_folder(&mut self, folder_id: &str, idx: usize) -> bool {
        let Some(f) = find_folder_mut(&mut self.custom_folders, folder_id) else {
            return false;
        };
        if idx < f.items.len() {
            f.items.remove(idx);
            true
        } else {
            false
        }
    }

    pub fn move_item_in_folder(&mut self, folder_id: &str, idx: usize, delta: isize) -> bool {
        let Some(f) = find_folder_mut(&mut self.custom_folders, folder_id) else {
            return false;
        };
        let Some(target) = idx.checked_add_signed(delta) else {
            return false;
        };
        if idx < f.items.len() && target < f.items.len() {
            f.items.swap(idx, target);
            true
        } else {
            false
        }
    }

    pub fn ensure_vendor_in_order(&mut self, all_vendors: &[String]) {
        for v in all_vendors {
            if !self.vendor_order.contains(v) {
                self.vendor_order.push(v.clone());
            }
        }
    }

    pub fn move_vendor(&mut self, vendor: &str, op: VendorMove<'_>, all_vendors: &[String]) {
        self.ensure_vendor_in_order(all_vendors);
        let Some(pos) = self.vendor_order.iter().position(|v| v == vendor) else {
            return;
        };
        match op {
            VendorMove::Top => {
                let item = self.vendor_order.remove(pos);
                self.vendor_order.insert(0, item);
            }
            VendorMove::Up => {
                if pos > 0 {
                    self.vendor_order.swap(pos, pos - 1);
                }
            }
            VendorMove::Down => {
                if pos + 1 < self.vendor_order.len() {
                    self.vendor_order.swap(pos, pos + 1);
                }
            }
            VendorMove::Before(target) => {
                if vendor == target {
                    return;
                }
                let item = self.vendor_order.remove(pos);
                let tpos = self.vendor_order.iter().position(|v| v == target).unwrap_or(self.vendor_order.len());
                self.vendor_order.insert(tpos, item);
            }
        }
    }
}

fn insert_subfolder(list: &mut Vec<CustomFolder>, parent_id: &str, depth: usize, child: CustomFolder) -> Result<bool, &'static str> {
    for f in list.iter_mut() {
        if f.id == parent_id {
            if depth >= MAX_CUSTOM_DEPTH {
                return Err("Maximum folder depth is 3");
            }
            f.children.push(child);
            return Ok(true);
        }
        if insert_subfolder(&mut f.children, parent_id, depth + 1, child.clone())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn find_folder_mut<'a>(list: &'a mut [CustomFolder], id: &str) -> Option<&'a mut CustomFolder> {
    for f in list.iter_mut() {
        if f.id == id {
            return Some(f);
        }
        if let Some(found) = find_folder_mut(&mut f.children, id) {
            return Some(found);
        }
    }
    None
}

fn delete_folder_rec(list: &mut Vec<CustomFolder>, id: &str) -> bool {
    if let Some(pos) = list.iter().position(|f| f.id == id) {
        list.remove(pos);
        return true;
    }
    list.iter_mut().any(|f| delete_folder_rec(&mut f.children, id))
}

fn move_folder_rec(list: &mut [CustomFolder], id: &str, delta: isize) -> bool {
    if let Some(pos) = list.iter().position(|f| f.id == id) {
        if let Some(target) = pos.checked_add_signed(delta)
            && target < list.len()
        {
            list.swap(pos, target);
            return true;
        }
        return false;
    }
    list.iter_mut().any(|f| move_folder_rec(&mut f.children, id, delta))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubCategoryEntry {
    pub raw_category: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorGroup {
    pub key: String,
    pub display_name: String,
    pub hidden: bool,
    pub subcategories: Vec<SubCategoryEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorLayout {
    pub vendors: Vec<VendorGroup>,
    pub flat_categories: Vec<String>,
}

pub fn is_builtin_category(cat: &str) -> bool {
    BUILTIN_CATEGORIES.iter().any(|b| b.eq_ignore_ascii_case(cat))
}

fn starts_with_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if !text.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, rest) = text.split_at(prefix.len());
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    if prefix.ends_with('_') {
        return Some(rest);
    }
    if rest.is_empty() || matches!(rest.chars().next(), Some(' ' | '-' | '_' | ':' | '/')) { Some(rest) } else { None }
}

fn strip_vendor_prefix(cat: &str, vendor: &str) -> String {
    if let Some(rest) = starts_with_prefix_ci(cat, vendor) {
        let trimmed = rest.trim_start_matches([' ', '-', '_', ':', '/']);
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    cat.to_string()
}

fn first_token(cat: &str) -> Option<&str> {
    let tok = cat.split([' ', '-', '_', ':', '/']).next().unwrap_or("").trim();
    (tok.chars().count() >= 2 && tok.len() < cat.len()).then_some(tok)
}

fn detect_known_vendor(cat: &str) -> Option<String> {
    for p in MULTI_WORD_VENDORS {
        if starts_with_prefix_ci(cat, p).is_some() {
            return Some((*p).to_string());
        }
    }
    for p in SINGLE_TOKEN_VENDORS {
        if starts_with_prefix_ci(cat, p).is_some() {
            return Some(p.trim_end_matches('_').to_string());
        }
    }
    None
}

pub fn detect_vendor_groups(categories: &[&str], config: &EffectManagerConfig) -> VendorLayout {
    let mut dynamic_counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for &cat in categories {
        if config.category_overrides.contains_key(cat) || is_builtin_category(cat) || detect_known_vendor(cat).is_some() {
            continue;
        }
        if let Some(tok) = first_token(cat) {
            let key = tok.to_ascii_lowercase();
            let entry = dynamic_counts.entry(key).or_insert_with(|| (tok.to_string(), 0));
            entry.1 += 1;
        }
    }

    let mut grouped: BTreeMap<String, Vec<SubCategoryEntry>> = BTreeMap::new();
    for v in &config.extra_vendors {
        grouped.entry(v.clone()).or_default();
    }
    let mut flat_categories = Vec::new();

    for &cat in categories {
        let vendor = if let Some(ov) = config.category_overrides.get(cat) {
            ov.clone()
        } else if is_builtin_category(cat) {
            None
        } else if let Some(known) = detect_known_vendor(cat) {
            Some(known)
        } else if let Some(tok) = first_token(cat)
            && let Some((shared, count)) = dynamic_counts.get(&tok.to_ascii_lowercase())
            && *count >= 2
        {
            Some(shared.clone())
        } else {
            None
        };

        if let Some(v) = vendor {
            let display_name = strip_vendor_prefix(cat, &v);
            grouped.entry(v).or_default().push(SubCategoryEntry { raw_category: cat.to_string(), display_name });
        } else {
            flat_categories.push(cat.to_string());
        }
    }

    for subs in grouped.values_mut() {
        subs.sort_by_key(|s| s.display_name.to_lowercase());
    }

    let mut keys: Vec<String> = grouped.keys().cloned().collect();
    keys.sort_by(|a, b| {
        let ia = config.vendor_order.iter().position(|x| x == a).unwrap_or(usize::MAX);
        let ib = config.vendor_order.iter().position(|x| x == b).unwrap_or(usize::MAX);
        ia.cmp(&ib).then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });

    let vendors = keys
        .into_iter()
        .map(|key| {
            let subcategories = grouped.remove(&key).unwrap_or_default();
            let display_name = config.vendor_renames.get(&key).cloned().unwrap_or_else(|| key.clone());
            let hidden = config.hidden_vendors.contains(&key);
            VendorGroup { key, display_name, hidden, subcategories }
        })
        .collect();

    VendorLayout { vendors, flat_categories }
}

#[derive(Clone)]
enum Apply {
    Effect(String),
    Preset(PresetRef),
}

#[derive(Clone)]
enum EmDrag {
    Vendor(String),
    Category(String),
}

#[derive(Clone)]
enum PendingDialog {
    NewVendor { cat_to_move: Option<String> },
    RenameVendor(String),
    NewCustomFolder { parent_id: Option<String> },
    RenameCustomFolder(String),
    AddEffectToFolder(String),
}

#[derive(Clone, Default)]
struct EmRuntime {
    config: Option<EffectManagerConfig>,
    search: String,
    open: BTreeSet<String>,
    dialog: Option<PendingDialog>,
    dialog_text: String,
    dialog_filter: String,
    dialog_just_opened: bool,
}

fn load_runtime(app: &EffectcraftApp, ctx: &egui::Context) -> EmRuntime {
    let id = egui::Id::unique("em-runtime");
    let mut rt = ctx.data(|d| d.get_temp::<EmRuntime>(id)).unwrap_or_default();
    if rt.config.is_none() {
        let cfg = app.session.config.as_deref().map(EffectManagerConfig::load_from).unwrap_or_default();
        rt.config = Some(cfg);
    }
    rt
}

fn store_runtime(app: &EffectcraftApp, ctx: &egui::Context, rt: EmRuntime, save: bool) {
    if save
        && let Some(cfg) = &rt.config
        && let Some(store) = app.session.config.as_deref()
    {
        cfg.save_to(store);
    }
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("em-runtime"), rt));
}

fn highlighted(p: &egui::Painter, pos: egui::Pos2, name: &str, query: &str, t: &Tokens) {
    if let Some(m) = match_range(name, query) {
        let pre = p.layout_no_wrap(name[..m.start].to_string(), Tokens::ui(12.0), t.text).size().x;
        let hit = p.layout_no_wrap(name[m.clone()].to_string(), Tokens::ui(12.0), t.text).size().x;
        let r = Rect::from_min_size(pos2(pos.x + pre - 1.0, pos.y - 8.0), vec2(hit + 2.0, 16.0));
        p.rect_filled(r, 2.0, t.accent.gamma_multiply(0.45));
    }
    p.text(pos, Align2::LEFT_CENTER, name, Tokens::ui(12.0), t.text);
}

fn filled_star(p: &egui::Painter, c: egui::Pos2, r: f32, fill: Option<Color32>, stroke: Color32) {
    let pts: Vec<egui::Pos2> = (0..10)
        .map(|i| {
            let a = std::f32::consts::PI * i as f32 / 5.0 - std::f32::consts::FRAC_PI_2;
            let rr = if i % 2 == 0 { r } else { r * 0.45 };
            c + vec2(a.cos(), a.sin()) * rr
        })
        .collect();
    if let Some(f) = fill {
        for i in 0..5 {
            let tri = vec![pts[2 * i], pts[(2 * i + 1) % 10], pts[(2 * i + 9) % 10]];
            p.add(egui::Shape::convex_polygon(tri, f, Stroke::NONE));
        }
        let inner: Vec<egui::Pos2> = (0..5).map(|i| pts[2 * i + 1]).collect();
        p.add(egui::Shape::convex_polygon(inner, f, Stroke::NONE));
    }
    p.add(egui::Shape::closed_line(pts, Stroke::new(1.0, stroke)));
}

#[allow(clippy::too_many_arguments)]
fn draw_folder_row(
    ui: &mut egui::Ui,
    lp: &egui::Painter,
    list: Rect,
    y: &mut f32,
    open_set: &mut BTreeSet<String>,
    key: &str,
    shown: &str,
    level: usize,
    forced_open: bool,
    dimmed: bool,
    t: &Tokens,
    badge: Option<&str>,
) -> (bool, egui::Response, Rect) {
    let open = forced_open || open_set.contains(key);
    let r = Rect::from_min_size(pos2(list.min.x, *y), vec2(list.width(), ROW_H));
    let id = egui::Id::unique(("em-folder", key));
    *y += ROW_H;
    let indent = (level.saturating_sub(1) as f32) * 14.0;
    let resp = ui.interact(r.intersect(list), id, Sense::click_and_drag());
    if r.max.y >= list.min.y && r.min.y <= list.max.y {
        if resp.hovered() {
            lp.rect_filled(r, 0.0, t.hover);
        }
        let tw = Rect::from_center_size(pos2(r.min.x + 12.0 + indent, r.center().y), vec2(12.0, 12.0));
        icons::paint(lp, tw, if open { Icon::ChevronDown } else { Icon::ChevronRight }, t.text_dim);
        let ic = Rect::from_center_size(pos2(r.min.x + 28.0 + indent, r.center().y), vec2(13.0, 13.0));
        let folder_col = if dimmed { t.text_faint } else { Color32::from_rgb(0xc8, 0xb0, 0x58) };
        icons::paint(lp, ic, Icon::Folder, folder_col);
        let text_col = if dimmed { t.text_faint } else { t.text };
        lp.text(pos2(r.min.x + 40.0 + indent, r.center().y), Align2::LEFT_CENTER, shown, Tokens::ui(12.0), text_col);
        if let Some(b) = badge {
            lp.text(pos2(r.max.x - 10.0, r.center().y), Align2::RIGHT_CENTER, b, Tokens::ui(10.0), t.text_faint);
        }
        a11y::tree_item(&resp, shown, false, level, Some(open));
    }
    if resp.clicked() && !forced_open {
        if open {
            open_set.remove(key);
        } else {
            open_set.insert(key.to_string());
        }
    }
    (open, resp, r)
}

#[allow(clippy::too_many_arguments)]
fn draw_effect_row(
    app: &mut EffectcraftApp,
    ui: &mut egui::Ui,
    lp: &egui::Painter,
    list: Rect,
    y: &mut f32,
    e: &'static effectcraft_engine::effects::EffectSpec,
    level: usize,
    query: &str,
    key_prefix: &str,
    apply: &mut Option<Apply>,
) -> egui::Response {
    let t = app.tokens;
    let ctx = ui.ctx().clone();
    let r = Rect::from_min_size(pos2(list.min.x, *y), vec2(list.width(), ROW_H));
    let id = egui::Id::unique(("em-fx", key_prefix, e.id));
    let star_id = egui::Id::unique(("em-fx-star", key_prefix, e.id));
    *y += ROW_H;
    let indent = (level.saturating_sub(2) as f32) * 14.0;
    let resp = ui.interact(r.intersect(list), id, Sense::click_and_drag());
    if r.max.y < list.min.y || r.min.y > list.max.y {
        return resp;
    }
    let star = Rect::from_center_size(pos2(r.max.x - 38.0, r.center().y), vec2(16.0, 16.0));
    if resp.hovered() {
        lp.rect_filled(r, 0.0, t.hover);
    }
    icons::paint(lp, Rect::from_center_size(pos2(r.min.x + 44.0 + indent, r.center().y), vec2(12.0, 12.0)), Icon::Fx, t.text_dim);
    let shown = crate::i18n::effects::name(e.id, e.name);
    highlighted(lp, pos2(r.min.x + 56.0 + indent, r.center().y), &shown, query, &t);
    if e.float {
        lp.text(pos2(r.max.x - 10.0, r.center().y), Align2::RIGHT_CENTER, "32", Tokens::ui(9.5), t.text_faint);
    }
    a11y::tree_item(&resp, &shown, false, level, None);

    let fav = app.session.prefs.is_effect_favorite(e.id);
    let sresp = ui.interact(star.intersect(list), star_id, Sense::click());
    if fav || resp.hovered() || sresp.hovered() {
        let gold = Color32::from_rgb(0xe8, 0xc0, 0x40);
        filled_star(lp, star.center(), 6.0, fav.then_some(gold), if fav || sresp.hovered() { gold } else { t.text_faint });
    }
    if sresp.clicked() {
        app.session.prefs.toggle_effect_favorite(e.id);
        app.session.save_prefs();
        return resp;
    }
    if resp.clicked() {
        app.ui.focused = crate::dock::PanelKind::EffectManager;
    }
    if resp.double_clicked() {
        *apply = Some(Apply::Effect(e.id.to_string()));
    }
    if resp.drag_started() {
        egui::DragAndDrop::set_payload(&ctx, DragPayload::Effect(e.id.to_string()));
    }
    resp
}

fn collect_custom_folder_paths(folders: &[CustomFolder], depth: usize, out: &mut Vec<(String, String)>) {
    for f in folders {
        let indent = "  ".repeat(depth);
        out.push((f.id.clone(), format!("{indent}{}", f.name)));
        collect_custom_folder_paths(&f.children, depth + 1, out);
    }
}

fn folder_matches_query(f: &CustomFolder, query: &str, depth_filter: &str, reg: &[&'static effectcraft_engine::effects::EffectSpec]) -> bool {
    if query.is_empty() {
        return true;
    }
    if f.name.to_lowercase().contains(query) {
        return true;
    }
    if f.items.iter().any(|item| match item {
        CustomItem::Effect { id } => reg.iter().find(|e| e.id == id).is_some_and(|e| {
            depth_keeps(depth_filter, e) && (effectcraft_engine::effects::name_matches(e, query) || crate::i18n::effects::matches(e.id, e.name, query))
        }),
        CustomItem::Preset { name, .. } => name.to_lowercase().contains(query),
    }) {
        return true;
    }
    f.children.iter().any(|c| folder_matches_query(c, query, depth_filter, reg))
}

fn show_contents_menu(app: &mut EffectcraftApp, ui: &mut egui::Ui, rect: Rect, sr: Rect, rt: &mut EmRuntime, save: &mut bool) {
    let t = app.tokens;
    let mr = Rect::from_center_size(pos2(rect.max.x - 18.0, sr.center().y), vec2(22.0, 22.0));
    let mpop = egui::Id::unique("em-contents-menu");
    let menu_resp = widgets::icon_button(ui, mr, Icon::Hamburger, false, &t, egui::Id::unique("em-menu")).on_hover_text(tr("Effect Manager options"));
    a11y::menu_button(&menu_resp, tr("Effect Manager options"), widgets::popup_is_open(ui, mpop));
    if menu_resp.clicked() {
        widgets::open_popup(ui, mpop);
    }
    app.auto.add("effectManager.menu", mr, "Effect Manager options");
    let depth = app.ui.effects_view.depth.clone();
    let cfg = rt.config.as_mut().expect("config initialized");
    let mark = |on: bool, l: &str| if on { format!("✓ {l}") } else { format!("    {l}") };
    let menu = vec![
        mark(depth == "all", tr("Show Effects for All Color Depths")),
        mark(depth == "32", tr("Show 32 bpc Effects Only")),
        mark(depth == "gpu", tr("Show GPU Accelerated Effects Only")),
        "-".into(),
        mark(cfg.show_hidden, tr("Show Hidden Folders")),
        format!("    {}", tr("New Vendor Folder…")),
        format!("    {}", tr("New Custom Folder…")),
        "-".into(),
        format!("    {}", tr("Export Layout JSON…")),
        format!("    {}", tr("Import Layout JSON…")),
        format!("    {}", tr("Reset Auto Layout")),
    ];
    let separators = menu.iter().filter(|l| *l == "-").count();
    let choice = if widgets::popup_is_open(ui, mpop) {
        widgets::popup_list(ui, mpop, mr.left_bottom() - vec2(220.0, 0.0), Rect::NOTHING, menu.len().saturating_sub(separators), separators, |ui| {
            ui.set_min_width(190.0);
            let mut chosen = None;
            for (i, label) in menu.iter().enumerate() {
                if label == "-" {
                    ui.separator();
                } else if ui.selectable_label(false, label).clicked() {
                    chosen = Some(i);
                }
            }
            chosen
        })
    } else {
        None
    };
    if let Some(i) = choice {
        match i {
            0 => app.ui.effects_view.depth = "all".into(),
            1 => app.ui.effects_view.depth = "32".into(),
            2 => app.ui.effects_view.depth = "gpu".into(),
            4 => {
                cfg.show_hidden = !cfg.show_hidden;
                *save = true;
            }
            5 => {
                rt.dialog = Some(PendingDialog::NewVendor { cat_to_move: None });
                rt.dialog_text.clear();
                rt.dialog_just_opened = true;
            }
            6 => {
                rt.dialog = Some(PendingDialog::NewCustomFolder { parent_id: None });
                rt.dialog_text.clear();
                rt.dialog_just_opened = true;
            }
            8 => {
                if let Some(Some(path)) = app.hooks.save_dialog("effect_manager_layout.json")
                    && let Ok(text) = serde_json::to_string_pretty(cfg)
                {
                    if let Err(e) = std::fs::write(&path, text) {
                        app.ui.status = e.to_string();
                    }
                }
            }
            9 => {
                if let Some(paths) = app.hooks.pick_files.as_ref().map(|pick| pick(&["json"]))
                    && let Some(path) = paths.into_iter().next()
                {
                    match std::fs::read_to_string(&path).and_then(|s| serde_json::from_str::<EffectManagerConfig>(&s).map_err(std::io::Error::other)) {
                        Ok(imported) => {
                            *cfg = imported;
                            *save = true;
                        }
                        Err(e) => app.ui.status = e.to_string(),
                    }
                }
            }
            10 => {
                cfg.vendor_order.clear();
                cfg.hidden_vendors.clear();
                cfg.vendor_renames.clear();
                cfg.extra_vendors.clear();
                cfg.category_overrides.clear();
                cfg.show_hidden = false;
                *save = true;
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_custom_folder(
    app: &mut EffectcraftApp,
    ui: &mut egui::Ui,
    lp: &egui::Painter,
    list: Rect,
    y: &mut f32,
    folder: &CustomFolder,
    depth: usize,
    query: &str,
    searching: bool,
    rt: &mut EmRuntime,
    reg: &[&'static effectcraft_engine::effects::EffectSpec],
    apply: &mut Option<Apply>,
    save: &mut bool,
) {
    let t = app.tokens;
    let ctx = ui.ctx().clone();
    let depth_filter = app.ui.effects_view.depth.clone();
    if searching && !folder_matches_query(folder, query, &depth_filter, reg) {
        return;
    }
    let key = format!("custom:{}", folder.id);
    let badge = if folder.items.is_empty() && folder.children.is_empty() { None } else { Some(format!("{}", folder.items.len() + folder.children.len())) };
    let (open, resp, r) = draw_folder_row(ui, lp, list, y, &mut rt.open, &key, &folder.name, depth, searching, false, &t, badge.as_deref());

    if let Some(payload) = egui::DragAndDrop::payload::<DragPayload>(&ctx)
        && resp.hovered()
    {
        lp.rect_stroke(r.shrink(1.0), 2.0, Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
        if ctx.input(|i| i.pointer.any_released()) {
            let item = match payload.as_ref() {
                DragPayload::Effect(id) => Some(CustomItem::Effect { id: id.clone() }),
                DragPayload::Preset { preset: PresetRef::File(path), name } => Some(CustomItem::Preset { name: name.clone(), path: path.clone() }),
                _ => None,
            };
            if let Some(it) = item
                && let Some(cfg) = rt.config.as_mut()
                && cfg.add_item_to_folder(&folder.id, it)
            {
                rt.open.insert(key.clone());
                *save = true;
            }
        }
    }

    resp.context_menu(|ui| {
        if depth < MAX_CUSTOM_DEPTH && ui.button(tr("New Subfolder…")).clicked() {
            rt.dialog = Some(PendingDialog::NewCustomFolder { parent_id: Some(folder.id.clone()) });
            rt.dialog_text.clear();
            rt.dialog_just_opened = true;
            ui.close();
        }
        if ui.button(tr("Add Effect…")).clicked() {
            rt.dialog = Some(PendingDialog::AddEffectToFolder(folder.id.clone()));
            rt.dialog_filter.clear();
            rt.dialog_just_opened = true;
            ui.close();
        }
        if ui.button(tr("Rename…")).clicked() {
            rt.dialog = Some(PendingDialog::RenameCustomFolder(folder.id.clone()));
            rt.dialog_text = folder.name.clone();
            rt.dialog_just_opened = true;
            ui.close();
        }
        ui.separator();
        if ui.button(tr("Move Up")).clicked() {
            if let Some(cfg) = rt.config.as_mut()
                && cfg.move_custom_folder(&folder.id, -1)
            {
                *save = true;
            }
            ui.close();
        }
        if ui.button(tr("Move Down")).clicked() {
            if let Some(cfg) = rt.config.as_mut()
                && cfg.move_custom_folder(&folder.id, 1)
            {
                *save = true;
            }
            ui.close();
        }
        ui.separator();
        if ui.button(tr("Delete Folder")).clicked() {
            if let Some(cfg) = rt.config.as_mut()
                && cfg.delete_custom_folder(&folder.id)
            {
                *save = true;
            }
            ui.close();
        }
    });

    if !open {
        return;
    }

    for child in &folder.children {
        render_custom_folder(app, ui, lp, list, y, child, depth + 1, query, searching, rt, reg, apply, save);
    }

    for (idx, item) in folder.items.iter().enumerate() {
        match item {
            CustomItem::Effect { id } => {
                let Some(e) = reg.iter().find(|e| e.id == id) else { continue };
                if !depth_keeps(&depth_filter, e) {
                    continue;
                }
                if searching && !effectcraft_engine::effects::name_matches(e, query) && !crate::i18n::effects::matches(e.id, e.name, query) {
                    continue;
                }
                let prefix = format!("custom-{}-{idx}", folder.id);
                let fx_resp = draw_effect_row(app, ui, lp, list, y, e, depth + 1, query, &prefix, apply);
                fx_resp.context_menu(|ui| {
                    if ui.button(tr("Move Up")).clicked() {
                        if let Some(cfg) = rt.config.as_mut()
                            && cfg.move_item_in_folder(&folder.id, idx, -1)
                        {
                            *save = true;
                        }
                        ui.close();
                    }
                    if ui.button(tr("Move Down")).clicked() {
                        if let Some(cfg) = rt.config.as_mut()
                            && cfg.move_item_in_folder(&folder.id, idx, 1)
                        {
                            *save = true;
                        }
                        ui.close();
                    }
                    if ui.button(tr("Remove from Folder")).clicked() {
                        if let Some(cfg) = rt.config.as_mut()
                            && cfg.remove_item_from_folder(&folder.id, idx)
                        {
                            *save = true;
                        }
                        ui.close();
                    }
                });
            }
            CustomItem::Preset { name, path } => {
                if searching && !name.to_lowercase().contains(query) {
                    continue;
                }
                let r = Rect::from_min_size(pos2(list.min.x, *y), vec2(list.width(), ROW_H));
                let pid = egui::Id::unique(("em-preset", &folder.id, idx));
                *y += ROW_H;
                if r.max.y < list.min.y || r.min.y > list.max.y {
                    continue;
                }
                let indent = (depth.saturating_sub(1) as f32) * 14.0;
                let presp = ui.interact(r.intersect(list), pid, Sense::click_and_drag());
                if presp.hovered() {
                    lp.rect_filled(r, 0.0, t.hover);
                }
                icons::paint(lp, Rect::from_center_size(pos2(r.min.x + 44.0 + indent, r.center().y), vec2(12.0, 12.0)), Icon::Keyframe, t.text_dim);
                highlighted(lp, pos2(r.min.x + 56.0 + indent, r.center().y), name, query, &t);
                if presp.double_clicked() {
                    *apply = Some(Apply::Preset(PresetRef::File(path.clone())));
                }
                if presp.drag_started() {
                    egui::DragAndDrop::set_payload(&ctx, DragPayload::Preset { preset: PresetRef::File(path.clone()), name: name.clone() });
                }
                presp.context_menu(|ui| {
                    if ui.button(tr("Move Up")).clicked() {
                        if let Some(cfg) = rt.config.as_mut()
                            && cfg.move_item_in_folder(&folder.id, idx, -1)
                        {
                            *save = true;
                        }
                        ui.close();
                    }
                    if ui.button(tr("Move Down")).clicked() {
                        if let Some(cfg) = rt.config.as_mut()
                            && cfg.move_item_in_folder(&folder.id, idx, 1)
                        {
                            *save = true;
                        }
                        ui.close();
                    }
                    if ui.button(tr("Remove from Folder")).clicked() {
                        if let Some(cfg) = rt.config.as_mut()
                            && cfg.remove_item_from_folder(&folder.id, idx)
                        {
                            *save = true;
                        }
                        ui.close();
                    }
                });
            }
        }
    }
}

fn show_dialog_window(ctx: &egui::Context, rt: &mut EmRuntime, reg: &[&'static effectcraft_engine::effects::EffectSpec], save: &mut bool) {
    let Some(dialog) = rt.dialog.clone() else {
        return;
    };
    let mut keep_open = true;
    let title = match &dialog {
        PendingDialog::NewVendor { .. } => tr("New Vendor Folder"),
        PendingDialog::RenameVendor(_) => tr("Rename Vendor Folder"),
        PendingDialog::NewCustomFolder { .. } => tr("New Custom Folder"),
        PendingDialog::RenameCustomFolder(_) => tr("Rename Folder"),
        PendingDialog::AddEffectToFolder(_) => tr("Add Effect to Folder"),
    };
    egui::Window::new(title).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0)).open(&mut keep_open).show(ctx, |ui| {
        match &dialog {
            PendingDialog::AddEffectToFolder(fid) => {
                ui.set_min_width(280.0);
                let resp = ui.text_edit_singleline(&mut rt.dialog_filter);
                if rt.dialog_just_opened {
                    resp.request_focus();
                    rt.dialog_just_opened = false;
                }
                let q = rt.dialog_filter.trim().to_lowercase();
                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    for e in reg {
                        if !q.is_empty() && !effectcraft_engine::effects::name_matches(e, &q) && !crate::i18n::effects::matches(e.id, e.name, &q) {
                            continue;
                        }
                        let shown = crate::i18n::effects::name(e.id, e.name);
                        if ui.selectable_label(false, shown).clicked() {
                            if let Some(cfg) = rt.config.as_mut()
                                && cfg.add_item_to_folder(fid, CustomItem::Effect { id: e.id.to_string() })
                            {
                                rt.open.insert(format!("custom:{fid}"));
                                *save = true;
                            }
                            rt.dialog = None;
                        }
                    }
                });
            }
            _ => {
                ui.set_min_width(240.0);
                let resp = ui.text_edit_singleline(&mut rt.dialog_text);
                if rt.dialog_just_opened {
                    resp.request_focus();
                    rt.dialog_just_opened = false;
                }
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    if ui.button(tr("OK")).clicked() || enter {
                        let name = rt.dialog_text.trim().to_string();
                        if !name.is_empty()
                            && let Some(cfg) = rt.config.as_mut()
                        {
                            match &dialog {
                                PendingDialog::NewVendor { cat_to_move } => {
                                    if !cfg.extra_vendors.contains(&name) {
                                        cfg.extra_vendors.push(name.clone());
                                    }
                                    if !cfg.vendor_order.contains(&name) {
                                        cfg.vendor_order.push(name.clone());
                                    }
                                    if let Some(cat) = cat_to_move {
                                        cfg.category_overrides.insert(cat.clone(), Some(name.clone()));
                                    }
                                    rt.open.insert(format!("vendor:{name}"));
                                    *save = true;
                                }
                                PendingDialog::RenameVendor(v) => {
                                    cfg.vendor_renames.insert(v.clone(), name);
                                    *save = true;
                                }
                                PendingDialog::NewCustomFolder { parent_id } => {
                                    if let Ok(nid) = cfg.add_custom_folder(parent_id.as_deref(), &name) {
                                        if let Some(pid) = parent_id {
                                            rt.open.insert(format!("custom:{pid}"));
                                        }
                                        rt.open.insert(format!("custom:{nid}"));
                                        *save = true;
                                    }
                                }
                                PendingDialog::RenameCustomFolder(fid) => {
                                    if cfg.rename_custom_folder(fid, &name) {
                                        *save = true;
                                    }
                                }
                                PendingDialog::AddEffectToFolder(_) => {}
                            }
                        }
                        rt.dialog = None;
                    }
                    if ui.button(tr("Cancel")).clicked() {
                        rt.dialog = None;
                    }
                });
            }
        }
    });
    if !keep_open {
        rt.dialog = None;
    }
}

pub fn show(app: &mut EffectcraftApp, ui: &mut egui::Ui, rect: Rect) {
    let t = app.tokens;
    let ctx = ui.ctx().clone();
    let p = ui.painter().clone();
    let mut rt = load_runtime(app, &ctx);
    let mut save = false;

    // Row 1: Search bar + hamburger menu (mirrors Effects & Presets).
    let sr = Rect::from_min_size(rect.min + vec2(8.0, 8.0), vec2(rect.width() - 44.0, 24.0));
    let mut q = rt.search.clone();
    let search_hint = tr("Search effects and folders");
    let search = widgets::search_field(ui, sr, &mut q, search_hint, &t);
    a11y::text_input(&search, search_hint, &q);
    rt.search = q.clone();
    app.auto.add("effectManager.search", sr, "Search");
    show_contents_menu(app, ui, rect, sr, &mut rt, &mut save);

    // Row 2: Mode bar directly below search ("Auto Categories" | "Custom").
    let mode_bar = Rect::from_min_size(pos2(rect.min.x + 8.0, sr.max.y + 6.0), vec2((rect.width() - 16.0).max(80.0), 22.0));
    let cur_mode = rt.config.as_ref().map(|c| c.mode).unwrap_or(ManagerMode::Auto);
    let plus_w = if cur_mode == ManagerMode::Custom { 24.0 } else { 0.0 };
    let tabs_w = (mode_bar.width() - plus_w - if plus_w > 0.0 { 4.0 } else { 0.0 }).max(40.0);
    let half_w = tabs_w * 0.5;
    let r_auto = Rect::from_min_size(mode_bar.min, vec2(half_w - 1.0, mode_bar.height()));
    let r_custom = Rect::from_min_size(pos2(mode_bar.min.x + half_w + 1.0, mode_bar.min.y), vec2(half_w - 1.0, mode_bar.height()));
    for (r, mode, label) in [(r_auto, ManagerMode::Auto, tr("Auto Categories")), (r_custom, ManagerMode::Custom, tr("Custom"))] {
        let active = cur_mode == mode;
        let resp = ui.interact(r, egui::Id::unique(("em-mode", label)), Sense::click());
        let bg = if active {
            t.accent.gamma_multiply(0.28)
        } else if resp.hovered() {
            t.hover
        } else {
            t.panel_bg
        };
        let border = if active { t.accent } else { t.separator };
        p.rect_filled(r, 3.0, bg);
        p.rect_stroke(r, 3.0, Stroke::new(1.0, border), egui::StrokeKind::Inside);
        let tp = p.with_clip_rect(r.shrink2(vec2(3.0, 0.0)));
        tp.text(r.center(), Align2::CENTER_CENTER, label, Tokens::ui(11.5), if active { t.text } else { t.text_dim });
        if resp.clicked()
            && let Some(cfg) = rt.config.as_mut()
        {
            cfg.mode = mode;
            save = true;
        }
    }
    if cur_mode == ManagerMode::Custom {
        let r_plus = Rect::from_min_size(pos2(r_custom.max.x + 4.0, mode_bar.min.y), vec2(22.0, mode_bar.height()));
        let resp = ui.interact(r_plus, egui::Id::unique("em-new-custom-root"), Sense::click()).on_hover_text(tr("New Custom Folder…"));
        p.rect_filled(r_plus, 3.0, if resp.hovered() { t.hover } else { t.panel_bg });
        p.rect_stroke(r_plus, 3.0, Stroke::new(1.0, t.separator), egui::StrokeKind::Inside);
        p.text(r_plus.center(), Align2::CENTER_CENTER, "+", Tokens::ui(13.0), t.text);
        if resp.clicked() {
            rt.dialog = Some(PendingDialog::NewCustomFolder { parent_id: None });
            rt.dialog_text.clear();
            rt.dialog_just_opened = true;
        }
    }

    let list = Rect::from_min_max(pos2(rect.min.x, mode_bar.max.y + 6.0), rect.max);
    let scroll = widgets::PanelScroll::begin(ui, egui::Id::unique("em-scroll"), list);
    let list = scroll.content;
    let lp = p.with_clip_rect(list);
    let query = q.trim().to_lowercase();
    let searching = !query.is_empty();
    let mut y = list.min.y - scroll.offset;
    let mut apply: Option<Apply> = None;

    let reg = effectcraft_engine::effects::all();
    let depth_filter = app.ui.effects_view.depth.clone();
    let keep = |e: &effectcraft_engine::effects::EffectSpec| {
        depth_keeps(&depth_filter, e)
            && (query.is_empty() || effectcraft_engine::effects::name_matches(e, &query) || crate::i18n::effects::matches(e.id, e.name, &query))
    };

    let cfg_snapshot = rt.config.clone().unwrap_or_default();
    if cfg_snapshot.mode == ManagerMode::Auto {
        let mut cats: Vec<&str> = effectcraft_engine::effects::categories();
        cats.retain(|c| reg.iter().any(|e| e.category == *c));
        let layout = detect_vendor_groups(&cats, &cfg_snapshot);
        let all_vendor_keys: Vec<String> = layout.vendors.iter().map(|v| v.key.clone()).collect();
        let mut custom_paths = Vec::new();
        collect_custom_folder_paths(&cfg_snapshot.custom_folders, 0, &mut custom_paths);

        for vg in &layout.vendors {
            if vg.hidden && !cfg_snapshot.show_hidden {
                continue;
            }
            let matching_subs: Vec<_> = vg
                .subcategories
                .iter()
                .filter_map(|sub| {
                    let mut items: Vec<_> = reg.iter().filter(|e| e.category == sub.raw_category && keep(e)).collect();
                    if items.is_empty() && searching && !sub.display_name.to_lowercase().contains(&query) {
                        return None;
                    }
                    items.sort_by_key(|e| e.name.to_lowercase());
                    Some((sub, items))
                })
                .collect();
            if searching && matching_subs.is_empty() && !vg.display_name.to_lowercase().contains(&query) {
                continue;
            }
            let vkey = format!("vendor:{}", vg.key);
            let badge = format!("{}", vg.subcategories.len());
            let (vopen, vresp, vr) = draw_folder_row(ui, &lp, list, &mut y, &mut rt.open, &vkey, &vg.display_name, 1, searching, vg.hidden, &t, Some(&badge));
            if vresp.drag_started() {
                egui::DragAndDrop::set_payload(&ctx, EmDrag::Vendor(vg.key.clone()));
            }
            if let Some(drag) = egui::DragAndDrop::payload::<EmDrag>(&ctx)
                && vresp.hovered()
            {
                lp.rect_stroke(vr.shrink(1.0), 2.0, Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
                if ctx.input(|i| i.pointer.any_released())
                    && let Some(cfg) = rt.config.as_mut()
                {
                    match drag.as_ref() {
                        EmDrag::Vendor(src_v) => {
                            cfg.move_vendor(src_v, VendorMove::Before(&vg.key), &all_vendor_keys);
                            save = true;
                        }
                        EmDrag::Category(cat) => {
                            cfg.category_overrides.insert(cat.clone(), Some(vg.key.clone()));
                            rt.open.insert(vkey.clone());
                            save = true;
                        }
                    }
                }
            }
            vresp.context_menu(|ui| {
                if ui.button(tr("Move to Top")).clicked() {
                    if let Some(cfg) = rt.config.as_mut() {
                        cfg.move_vendor(&vg.key, VendorMove::Top, &all_vendor_keys);
                        save = true;
                    }
                    ui.close();
                }
                if ui.button(tr("Move Up")).clicked() {
                    if let Some(cfg) = rt.config.as_mut() {
                        cfg.move_vendor(&vg.key, VendorMove::Up, &all_vendor_keys);
                        save = true;
                    }
                    ui.close();
                }
                if ui.button(tr("Move Down")).clicked() {
                    if let Some(cfg) = rt.config.as_mut() {
                        cfg.move_vendor(&vg.key, VendorMove::Down, &all_vendor_keys);
                        save = true;
                    }
                    ui.close();
                }
                ui.separator();
                if ui.button(tr("Rename…")).clicked() {
                    rt.dialog = Some(PendingDialog::RenameVendor(vg.key.clone()));
                    rt.dialog_text = vg.display_name.clone();
                    rt.dialog_just_opened = true;
                    ui.close();
                }
                let hide_label = if vg.hidden { tr("Unhide Folder") } else { tr("Hide Folder") };
                if ui.button(hide_label).clicked() {
                    if let Some(cfg) = rt.config.as_mut() {
                        if vg.hidden {
                            cfg.hidden_vendors.retain(|x| x != &vg.key);
                        } else if !cfg.hidden_vendors.contains(&vg.key) {
                            cfg.hidden_vendors.push(vg.key.clone());
                        }
                        save = true;
                    }
                    ui.close();
                }
                if ui.button(tr("New Vendor Folder…")).clicked() {
                    rt.dialog = Some(PendingDialog::NewVendor { cat_to_move: None });
                    rt.dialog_text.clear();
                    rt.dialog_just_opened = true;
                    ui.close();
                }
            });

            if !vopen {
                continue;
            }
            for (sub, items) in matching_subs {
                let skey = format!("sub:{}", sub.raw_category);
                let shown_sub = crate::i18n::effects::category(&sub.display_name);
                let (sopen, sresp, _) = draw_folder_row(ui, &lp, list, &mut y, &mut rt.open, &skey, &shown_sub, 2, searching, false, &t, None);
                if sresp.drag_started() {
                    egui::DragAndDrop::set_payload(&ctx, EmDrag::Category(sub.raw_category.clone()));
                }
                sresp.context_menu(|ui| {
                    ui.menu_button(tr("Move to Vendor Folder"), |ui| {
                        for target_v in &all_vendor_keys {
                            if ui.button(target_v).clicked() {
                                if let Some(cfg) = rt.config.as_mut() {
                                    cfg.category_overrides.insert(sub.raw_category.clone(), Some(target_v.clone()));
                                    save = true;
                                }
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui.button(tr("New Vendor Folder…")).clicked() {
                            rt.dialog = Some(PendingDialog::NewVendor { cat_to_move: Some(sub.raw_category.clone()) });
                            rt.dialog_text.clear();
                            rt.dialog_just_opened = true;
                            ui.close();
                        }
                    });
                    if ui.button(tr("Move to Top Level")).clicked() {
                        if let Some(cfg) = rt.config.as_mut() {
                            cfg.category_overrides.insert(sub.raw_category.clone(), None);
                            save = true;
                        }
                        ui.close();
                    }
                });
                if !sopen {
                    continue;
                }
                for e in items {
                    let fx_resp = draw_effect_row(app, ui, &lp, list, &mut y, e, 3, &query, &sub.raw_category, &mut apply);
                    fx_resp.context_menu(|ui| {
                        ui.menu_button(tr("Add to Custom Folder"), |ui| {
                            if custom_paths.is_empty() {
                                if ui.button(tr("New Custom Folder…")).clicked() {
                                    if let Some(cfg) = rt.config.as_mut()
                                        && let Ok(fid) = cfg.add_custom_folder(None, "My Effects")
                                    {
                                        cfg.add_item_to_folder(&fid, CustomItem::Effect { id: e.id.to_string() });
                                        rt.open.insert(format!("custom:{fid}"));
                                        save = true;
                                    }
                                    ui.close();
                                }
                            } else {
                                for (fid, label) in &custom_paths {
                                    if ui.button(label).clicked() {
                                        if let Some(cfg) = rt.config.as_mut()
                                            && cfg.add_item_to_folder(fid, CustomItem::Effect { id: e.id.to_string() })
                                        {
                                            rt.open.insert(format!("custom:{fid}"));
                                            save = true;
                                        }
                                        ui.close();
                                    }
                                }
                            }
                        });
                    });
                }
            }
        }

        // Flat Level-1 categories (EffectCraft built-ins and ungrouped categories).
        for cat in &layout.flat_categories {
            let mut items: Vec<_> = reg.iter().filter(|e| e.category == cat && keep(e)).collect();
            if items.is_empty() {
                continue;
            }
            items.sort_by_key(|e| e.name.to_lowercase());
            let ckey = format!("cat:{cat}");
            let (copen, cresp, _) =
                draw_folder_row(ui, &lp, list, &mut y, &mut rt.open, &ckey, &crate::i18n::effects::category(cat), 1, searching, false, &t, None);
            if cresp.drag_started() {
                egui::DragAndDrop::set_payload(&ctx, EmDrag::Category(cat.clone()));
            }
            cresp.context_menu(|ui| {
                ui.menu_button(tr("Move to Vendor Folder"), |ui| {
                    for target_v in &all_vendor_keys {
                        if ui.button(target_v).clicked() {
                            if let Some(cfg) = rt.config.as_mut() {
                                cfg.category_overrides.insert(cat.clone(), Some(target_v.clone()));
                                save = true;
                            }
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.button(tr("New Vendor Folder…")).clicked() {
                        rt.dialog = Some(PendingDialog::NewVendor { cat_to_move: Some(cat.clone()) });
                        rt.dialog_text.clear();
                        rt.dialog_just_opened = true;
                        ui.close();
                    }
                });
            });
            if !copen {
                continue;
            }
            for e in items {
                let fx_resp = draw_effect_row(app, ui, &lp, list, &mut y, e, 2, &query, cat, &mut apply);
                fx_resp.context_menu(|ui| {
                    ui.menu_button(tr("Add to Custom Folder"), |ui| {
                        if custom_paths.is_empty() {
                            if ui.button(tr("New Custom Folder…")).clicked() {
                                if let Some(cfg) = rt.config.as_mut()
                                    && let Ok(fid) = cfg.add_custom_folder(None, "My Effects")
                                {
                                    cfg.add_item_to_folder(&fid, CustomItem::Effect { id: e.id.to_string() });
                                    rt.open.insert(format!("custom:{fid}"));
                                    save = true;
                                }
                                ui.close();
                            }
                        } else {
                            for (fid, label) in &custom_paths {
                                if ui.button(label).clicked() {
                                    if let Some(cfg) = rt.config.as_mut()
                                        && cfg.add_item_to_folder(fid, CustomItem::Effect { id: e.id.to_string() })
                                    {
                                        rt.open.insert(format!("custom:{fid}"));
                                        save = true;
                                    }
                                    ui.close();
                                }
                            }
                        }
                    });
                });
            }
        }
    } else {
        // Custom 3-level folder view.
        if cfg_snapshot.custom_folders.is_empty() {
            lp.text(pos2(list.center().x, list.min.y + 32.0), Align2::CENTER_CENTER, tr("Click + to create a custom folder"), Tokens::ui(12.0), t.text_faint);
        } else {
            for folder in &cfg_snapshot.custom_folders {
                render_custom_folder(app, ui, &lp, list, &mut y, folder, 1, &query, searching, &mut rt, &reg, &mut apply, &mut save);
            }
        }
    }

    if y == list.min.y - scroll.offset && searching {
        lp.text(pos2(list.center().x, list.min.y + 24.0), Align2::CENTER_CENTER, tr("No matching effects or presets"), Tokens::ui(12.0), t.text_faint);
    }
    let content = y + scroll.offset - list.min.y;
    scroll.end(ui, &mut app.auto, "effectManager.scroll", content, &t);

    show_dialog_window(&ctx, &mut rt, &reg, &mut save);
    store_runtime(app, &ctx, rt, save);

    let Some(apply) = apply else { return };
    if app.session.state.selected_layers.is_empty() {
        app.ui.status = "Select a layer to apply to".into();
        return;
    }
    let (cmd, params) = match &apply {
        Apply::Effect(id) => ("effect.apply", json!({"effect": id})),
        Apply::Preset(preset) => preset.command(),
    };
    match app.session.execute(cmd, params) {
        Err(e) => app.ui.status = e.to_string(),
        Ok(applied) => {
            if let Apply::Effect(id) = &apply {
                push_recent(&mut app.ui.effects_recent, id);
                app.show_panel(crate::dock::PanelKind::EffectControls);
                app.ui.focused = crate::dock::PanelKind::EffectManager;
                crate::panels::effect_controls::choose_files_after_apply(app, &applied);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_vendor_groups_prefixes_and_keeps_builtins_flat() {
        let cats = ["Blur & Sharpen", "Color Correction", "BCC Blur", "BCC Color", "Sapphire Glow", "Red Giant Glow", "Acme One", "Acme Two", "Singleton"];
        let cfg = EffectManagerConfig::default();
        let layout = detect_vendor_groups(&cats, &cfg);

        assert!(layout.flat_categories.contains(&"Blur & Sharpen".to_string()));
        assert!(layout.flat_categories.contains(&"Color Correction".to_string()));
        assert!(layout.flat_categories.contains(&"Singleton".to_string()));

        let find_vendor = |k: &str| layout.vendors.iter().find(|v| v.key == k).expect(k);
        assert_eq!(find_vendor("BCC").subcategories.iter().map(|s| s.display_name.as_str()).collect::<Vec<_>>(), vec!["Blur", "Color"]);
        assert_eq!(find_vendor("Sapphire").subcategories[0].display_name, "Glow");
        assert_eq!(find_vendor("Red Giant").subcategories[0].display_name, "Glow");
        assert_eq!(find_vendor("Acme").subcategories.iter().map(|s| s.display_name.as_str()).collect::<Vec<_>>(), vec!["One", "Two"]);
    }

    #[test]
    fn vendor_overrides_order_rename_hide_and_json_roundtrip() {
        let mut cfg = EffectManagerConfig::default();
        cfg.vendor_renames.insert("BCC".into(), "Boris BCC".into());
        cfg.hidden_vendors.push("Sapphire".into());
        cfg.category_overrides.insert("Blur & Sharpen".into(), Some("BCC".into()));
        cfg.move_vendor("Sapphire", VendorMove::Top, &["BCC".into(), "Sapphire".into()]);
        assert_eq!(cfg.vendor_order, vec!["Sapphire", "BCC"]);

        let layout = detect_vendor_groups(&["Blur & Sharpen", "BCC Color", "Sapphire Glow"], &cfg);
        assert_eq!(layout.vendors[0].key, "Sapphire");
        assert!(layout.vendors[0].hidden);
        assert_eq!(layout.vendors[1].display_name, "Boris BCC");
        assert_eq!(layout.vendors[1].subcategories.len(), 2);

        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: EffectManagerConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn custom_folders_enforce_max_depth_three() {
        let mut cfg = EffectManagerConfig::default();
        let l1 = cfg.add_custom_folder(None, "Level 1").unwrap();
        let l2 = cfg.add_custom_folder(Some(&l1), "Level 2").unwrap();
        let l3 = cfg.add_custom_folder(Some(&l2), "Level 3").unwrap();
        assert!(cfg.add_custom_folder(Some(&l3), "Level 4").is_err());
        assert!(cfg.add_item_to_folder(&l3, CustomItem::Effect { id: "gaussian-blur".into() }));
        assert_eq!(cfg.custom_folders[0].children[0].children[0].items.len(), 1);
    }

    #[test]
    fn handles_utf8_and_chinese_category_names_without_panicking() {
        let cats = ["插件 变形效果", "测试 变换A", "测试 变换B", "自定义调色", "模糊与锐化"];
        let cfg = EffectManagerConfig::default();
        let layout = detect_vendor_groups(&cats, &cfg);
        let test_vendor = layout.vendors.iter().find(|v| v.key == "测试").expect("测试");
        assert_eq!(test_vendor.subcategories.iter().map(|s| s.display_name.as_str()).collect::<Vec<_>>(), vec!["变换A", "变换B"]);
        assert!(layout.flat_categories.contains(&"插件 变形效果".to_string()));
        assert!(layout.flat_categories.contains(&"自定义调色".to_string()));
    }
}
