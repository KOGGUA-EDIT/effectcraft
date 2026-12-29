//! The effect plug-in API, version [`PLUGIN_API_VERSION`].
//!
//! A plug-in is anything implementing [`EffectPlugin`]: a [`PluginManifest`] (stable id,
//! display name, Effects & Presets category, typed parameters) and a `render` that processes a
//! [`PluginFrame`] in place. [`register_plugin`] turns it into an ordinary [`EffectSpec`]:
//! instances are property groups like every built-in effect, so plug-in parameters animate,
//! take expressions, show in Effect Controls and are addressable by agents, and the effect is
//! applied by id (`effect.apply {"effect": "org.example.posterize"}`) like a built-in.
//!
//! Plug-ins come from Rust code (implement the trait and register it at start-up) or from
//! sandboxed WebAssembly modules (`effectcraft-plugin`, see `docs/plugins.md`), which implement
//! the same contract through a small C-like ABI.
//!
//! The contract (stable within an API version):
//! * pixels are premultiplied RGBA `f32` (0–1, may exceed 1 in 32 bpc projects), row-major,
//!   row 0 on top, in the layer's buffer, which may be scaled (preview resolution) and padded;
//! * parameters are flattened to `f64`s in declaration order: slider / angle / checkbox (0 or 1)
//!   / popup (0-based index) take one value, point two (**frame pixels**, already mapped to the
//!   buffer), colour four (RGBA 0–1); API 2 adds point3 (x, y mapped like a point, z as is),
//!   layer (one value: the layer id, -1 for none), and text / hidden strings, which take no
//!   slot and are read with [`PluginParams::text`];
//! * `time` is layer time in seconds; `scale` is the buffer's pixels per layer pixel (scale
//!   pixel distances like blur radii by it);
//! * rendering must be deterministic (same inputs, same output) and may run on several threads
//!   at once.
//!
//! API 2 (native plug-ins) adds [`EffectPlugin::padding`] and [`EffectPlugin::render_v2`], which
//! gets a [`PluginHost`] to read the effect's input or other layers at other times, and the extra
//! parameter kinds. External effect helpers (`effectcraft-helper-host`) are built on it.
//!
//! The WebAssembly ABI is versioned separately ([`WASM_API_VERSION`]): ABI 1 is `ec_render`;
//! ABI 2 adds `ec_render2`, which receives the layer's previous and next frames.

use std::sync::{Arc, OnceLock, RwLock};

use effectcraft_keyframe::Value;
use effectcraft_project::ParamUi;
use serde::{Deserialize, Serialize};

pub use crate::plugin_cache::{PluginCacheConfig, PluginCacheMode, PluginCachePoolSpec, PluginCacheStats};
use crate::{Buf, EffectCtx, EffectSpec, ParamSpec, Params, RenderFn};

/// The plug-in API version this build implements (manifests with API 1 or 2 are accepted).
pub const PLUGIN_API_VERSION: u32 = 2;
/// The newest WebAssembly ABI this build implements (a module's `ec_api_version`). ABI 1 is
/// `ec_render`; ABI 2 adds `ec_render2` and the layer's neighbouring frames. This is separate
/// from the plug-in API version: a module's manifest `api` stays 1 or 2.
pub const WASM_API_VERSION: u32 = 2;
/// The oldest WebAssembly ABI this build still loads.
pub const MIN_WASM_API_VERSION: u32 = 1;

/// The most plug-in effects one process can register (commercial effect suites register a few hundred each).
pub const MAX_PLUGINS: usize = 1024;

/// The most transparent pixels a plug-in may ask [`EffectPlugin::padding`] to add per side.
const MAX_PADDING: u32 = 4096;

/// A plug-in parameter's kind, default and range.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PluginParamKind {
    Slider {
        default: f64,
        #[serde(default)]
        min: f64,
        #[serde(default = "hundred")]
        max: f64,
        /// Slider range (defaults to min..max).
        #[serde(default, rename = "sliderMin")]
        slider_min: Option<f64>,
        #[serde(default, rename = "sliderMax")]
        slider_max: Option<f64>,
        #[serde(default = "two")]
        decimals: u8,
        /// Whole numbers (API 2; integer parameters): shown with 0 decimals.
        #[serde(default)]
        integer: bool,
    },
    Angle {
        #[serde(default)]
        default: f64,
    },
    Checkbox {
        #[serde(default)]
        default: bool,
    },
    Popup {
        options: Vec<String>,
        /// 0-based index.
        #[serde(default)]
        default: u32,
    },
    /// Default as fractions of the layer size (`[0.5, 0.5]` = centre).
    Point {
        #[serde(default = "centre")]
        default: [f64; 2],
    },
    /// RGBA, 0–1.
    Color {
        #[serde(default = "white")]
        default: [f64; 4],
    },
    /// API 2: a 3D point (x, y in frame pixels like [`PluginParamKind::Point`], z as is). The
    /// default is in layer pixels (not fractions).
    Point3 {
        #[serde(default)]
        default: [f64; 3],
    },
    /// API 2: another layer of the composition (flattens to its id, -1 for none).
    Layer,
    /// API 2: a string, shown as a text field; read with [`PluginParams::text`].
    Text {
        #[serde(default)]
        default: String,
    },
    /// API 2: a string that is not shown (opaque plug-in data); read with [`PluginParams::text`].
    Hidden {
        #[serde(default)]
        default: String,
    },
    /// API 2: a 0..1 curve parameter shown as an interactive curve graph in Effect Controls
    /// (single-channel `"x,y x,y ..."` or, when `rgb` is true, 4-channel Master/Red/Green/Blue
    /// JSON `{"rgb":"...","red":"...","green":"...","blue":"..."}`). Read with
    /// [`PluginParams::text`] (and sampled via [`PluginParams::curve_lut`]).
    Curve {
        #[serde(default)]
        default: String,
        #[serde(default)]
        rgb: bool,
    },
    /// Interactive custom UI canvas (color wheels, curves, particle editors). Holds an optional
    /// opaque state string; renders via `EffectPlugin::{ui_pixels, ui_draw, ui_event}`.
    #[serde(alias = "custom_ui")]
    CustomUi {
        #[serde(default)]
        default: String,
        #[serde(default = "default_custom_ui_height")]
        height: f32,
        #[serde(default)]
        expanded: bool,
        #[serde(default = "default_true")]
        popout: bool,
        #[serde(default, rename = "popoutSize")]
        popout_size: Option<[f32; 2]>,
        #[serde(default, rename = "externalEditor")]
        external_editor: bool,
    },
}

fn default_custom_ui_height() -> f32 {
    160.0
}

fn default_true() -> bool {
    true
}

/// Number of uniform samples a [`PluginParamKind::Curve`] channel flattens to (over `0.0..=1.0`),
/// so WebAssembly ABI 1/2 plug-ins can read a curve directly from `params[..]` as a lookup table
/// while API 2 native / helper plug-ins can also read the raw point string via
/// [`PluginParams::text`].
pub const CURVE_LUT_SAMPLES: usize = 256;

/// Sample one `"x,y x,y ..."` spline string into [`CURVE_LUT_SAMPLES`] values over `0.0..=1.0`.
pub fn sample_curve_lut(spec: &str, out: &mut Vec<f64>) {
    let curve = crate::color2::Curve::parse_natural(spec);
    let denom = (CURVE_LUT_SAMPLES - 1) as f32;
    for i in 0..CURVE_LUT_SAMPLES {
        let x = i as f32 / denom;
        let y = curve.as_ref().map_or(x, |c| c.eval(x).clamp(0.0, 1.0));
        out.push(f64::from(y));
    }
}

/// Parse an RGB curve parameter's JSON (`{"rgb": "...", "red": "...", "green": "...", "blue": "..."}`)
/// into `[master, red, green, blue]` point strings, falling back to treating a plain string as the
/// master curve and identity (`"0,0 1,1"`) for omitted channels.
pub fn split_rgb_curve(spec: &str) -> [String; 4] {
    let trimmed = spec.trim();
    if trimmed.starts_with('{')
        && let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        let get = |k: &str| map.get(k).and_then(serde_json::Value::as_str).unwrap_or("0,0 1,1").to_string();
        return [get("rgb"), get("red"), get("green"), get("blue")];
    }
    let master = if trimmed.is_empty() { "0,0 1,1".to_string() } else { trimmed.to_string() };
    [master, "0,0 1,1".to_string(), "0,0 1,1".to_string(), "0,0 1,1".to_string()]
}

/// Flatten a curve parameter into `out` (`CURVE_LUT_SAMPLES` entries for a single curve, or
/// `CURVE_LUT_SAMPLES * 4` entries in `[rgb, red, green, blue]` order when `rgb` is true).
pub fn flatten_curve_value(spec: &str, rgb: bool, out: &mut Vec<f64>) {
    if rgb {
        for ch in split_rgb_curve(spec) {
            sample_curve_lut(&ch, out);
        }
    } else {
        sample_curve_lut(spec, out);
    }
}

fn hundred() -> f64 {
    100.0
}
fn two() -> u8 {
    2
}
fn centre() -> [f64; 2] {
    [0.5, 0.5]
}
fn white() -> [f64; 4] {
    [1.0; 4]
}

impl PluginParamKind {
    /// How many `f64`s the parameter flattens to.
    pub fn width(&self) -> usize {
        match self {
            PluginParamKind::Point { .. } => 2,
            PluginParamKind::Point3 { .. } => 3,
            PluginParamKind::Color { .. } => 4,
            PluginParamKind::Curve { rgb: false, .. } => CURVE_LUT_SAMPLES,
            PluginParamKind::Curve { rgb: true, .. } => CURVE_LUT_SAMPLES * 4,
            PluginParamKind::Text { .. } | PluginParamKind::Hidden { .. } | PluginParamKind::CustomUi { .. } => 0,
            _ => 1,
        }
    }
    /// Whether the parameter holds a string (it flattens to no `f64`s unless `Curve`, and one
    /// entry of [`PluginParams::texts`]).
    pub fn is_text(&self) -> bool {
        matches!(self, PluginParamKind::Text { .. } | PluginParamKind::Hidden { .. } | PluginParamKind::Curve { .. } | PluginParamKind::CustomUi { .. })
    }
    /// Whether the kind needs plug-in API 2 (WebAssembly plug-ins can't carry it).
    pub fn needs_v2(&self) -> bool {
        matches!(
            self,
            PluginParamKind::Point3 { .. }
                | PluginParamKind::Layer
                | PluginParamKind::Text { .. }
                | PluginParamKind::Hidden { .. }
                | PluginParamKind::CustomUi { .. }
        )
    }
}

/// One parameter of a plug-in effect.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginParam {
    /// Stable id (the property's match name; letters, digits, `_`).
    pub id: String,
    pub name: String,
    /// API 2: the twirl-down group path the parameter belongs to (`Advanced/Edges`). Hosts nest
    /// the parameter in matching property groups (`/` separates levels).
    #[serde(default)]
    pub group: String,
    #[serde(flatten)]
    pub kind: PluginParamKind,
}

/// A single drawing primitive returned by a plug-in's optional viewer overlay callback (#3741).
/// Coordinates are in the layer's effect space (`[x, y]` in layer pixels), matching point
/// parameters; colours are display sRGB `[r, g, b, a]` in `0.0..=1.0`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OverlayOp {
    /// A polyline through `points` (closed loop when `closed` is true).
    Polyline {
        points: Vec<[f64; 2]>,
        #[serde(default = "default_overlay_color")]
        color: [f32; 4],
        #[serde(default = "default_overlay_width")]
        width: f32,
        #[serde(default)]
        dashed: bool,
        #[serde(default)]
        closed: bool,
    },
    /// A circle / handle centred at `center` with screen-space `radius` in logical pixels.
    Circle {
        center: [f64; 2],
        #[serde(default = "default_overlay_radius")]
        radius: f32,
        #[serde(default = "default_overlay_color")]
        color: [f32; 4],
        #[serde(default)]
        fill: bool,
        #[serde(default = "default_overlay_width")]
        width: f32,
    },
    /// A short text label anchored at `at`.
    Label {
        at: [f64; 2],
        text: String,
        #[serde(default = "default_overlay_color")]
        color: [f32; 4],
    },
}

fn default_overlay_color() -> [f32; 4] {
    [1.0, 1.0, 1.0, 0.85]
}
fn default_overlay_width() -> f32 {
    1.25
}
fn default_overlay_radius() -> f32 {
    5.0
}

/// Maximum number of overlay primitives a plug-in may emit per frame.
pub const MAX_OVERLAY_OPS: usize = 512;
/// Maximum number of vertices in a single [`OverlayOp::Polyline`].
pub const MAX_OVERLAY_POINTS: usize = 2048;

/// Clamp and bound untrusted overlay operations returned by a plug-in.
pub fn sanitize_overlay_ops(ops: Vec<OverlayOp>) -> Vec<OverlayOp> {
    ops.into_iter()
        .take(MAX_OVERLAY_OPS)
        .filter_map(|op| match op {
            OverlayOp::Polyline { points, color, width, dashed, closed } => {
                let pts: Vec<[f64; 2]> = points.into_iter().take(MAX_OVERLAY_POINTS).filter(|p| p[0].is_finite() && p[1].is_finite()).collect();
                if pts.len() < 2 {
                    return None;
                }
                Some(OverlayOp::Polyline {
                    points: pts,
                    color: color.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 1.0 }),
                    width: if width.is_finite() { width.clamp(0.5, 16.0) } else { 1.25 },
                    dashed,
                    closed,
                })
            }
            OverlayOp::Circle { center, radius, color, fill, width } => {
                if !center[0].is_finite() || !center[1].is_finite() {
                    return None;
                }
                Some(OverlayOp::Circle {
                    center,
                    radius: if radius.is_finite() { radius.clamp(1.0, 128.0) } else { 5.0 },
                    color: color.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 1.0 }),
                    fill,
                    width: if width.is_finite() { width.clamp(0.5, 16.0) } else { 1.25 },
                })
            }
            OverlayOp::Label { at, text, color } => {
                if !at[0].is_finite() || !at[1].is_finite() || text.is_empty() {
                    return None;
                }
                let text: String = text.chars().take(128).collect();
                Some(OverlayOp::Label { at, text, color: color.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 1.0 }) })
            }
        })
        .collect()
}

/// What a plug-in declares about itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// The plug-in API version it was written for (1, or 2 up to [`PLUGIN_API_VERSION`]).
    pub api: u32,
    /// Stable, reverse-domain effect id (`org.example.posterize`); `ec.` is reserved.
    pub id: String,
    pub name: String,
    /// Effects & Presets category: one of [`crate::CATEGORIES`] or a new one.
    pub category: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    /// Opt-in flag: the plug-in emits on-canvas viewer overlay primitives (#3741).
    #[serde(default)]
    pub overlay: bool,
    /// Optional row-band overlap margin (in pixels) for multi-core tiled rendering via
    /// `ec_render_rows(..., y0, y1)` (#3206). Ignored when the module does not export
    /// `ec_render_rows`.
    #[serde(default)]
    pub margin: u32,
    /// Optional caching policy and named intermediate cache pool declarations.
    #[serde(default)]
    pub cache: PluginCacheConfig,
    #[serde(default)]
    pub params: Vec<PluginParam>,
}

impl PluginManifest {
    /// Check the manifest against this API version.
    pub fn validate(&self) -> Result<(), String> {
        // API 2 effects from large third-party suites can declare far more parameters.
        let max_params: usize = if self.api >= 2 { 4096 } else { 256 };
        // Opaque plug-in data can be large (some effects keep look-up tables of a few MB).
        const MAX_TEXT: usize = 64 << 20;
        if !(1..=PLUGIN_API_VERSION).contains(&self.api) {
            return Err(format!("plug-in `{}` targets plug-in API {} but this build implements API 1 to {PLUGIN_API_VERSION}", self.id, self.api));
        }
        let ok_id = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !ok_id(&self.id) || self.id.starts_with("ec.") {
            return Err(format!("bad plug-in id `{}` (reverse-domain, letters, digits, `.`, `_`, `-`; `ec.` is reserved)", self.id));
        }
        if self.name.trim().is_empty() || self.category.trim().is_empty() {
            return Err(format!("plug-in `{}` needs a name and a category", self.id));
        }
        if self.params.len() > max_params {
            return Err(format!("plug-in `{}` has {} parameters (at most {max_params})", self.id, self.params.len()));
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.params {
            if p.id.is_empty() || !p.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || !seen.insert(p.id.as_str()) {
                return Err(format!("plug-in `{}`: bad or duplicate parameter id `{}`", self.id, p.id));
            }
            if let PluginParamKind::Popup { options, default } = &p.kind
                && (options.is_empty() || *default as usize >= options.len())
            {
                return Err(format!("plug-in `{}`: popup `{}` needs options and a default index in range", self.id, p.id));
            }
            if let PluginParamKind::Point3 { default } = &p.kind
                && default.iter().any(|v| !v.is_finite())
            {
                return Err(format!("plug-in `{}`: point3 `{}` needs a finite default", self.id, p.id));
            }
            if let PluginParamKind::Text { default }
            | PluginParamKind::Hidden { default }
            | PluginParamKind::Curve { default, .. }
            | PluginParamKind::CustomUi { default, .. } = &p.kind
                && default.len() > MAX_TEXT
            {
                return Err(format!("plug-in `{}`: the default of `{}` is longer than {MAX_TEXT} bytes", self.id, p.id));
            }
            if let PluginParamKind::Slider { default, min, max, slider_min, slider_max, .. } = &p.kind {
                let (lo, hi) = (slider_min.unwrap_or(*min), slider_max.unwrap_or(*max));
                if [*default, *min, *max, lo, hi].iter().any(|v| !v.is_finite()) || min > max || lo > hi || default < min || default > max {
                    return Err(format!("plug-in `{}`: slider `{}` needs min ≤ default ≤ max (and sliderMin ≤ sliderMax)", self.id, p.id));
                }
            }
        }
        self.cache.validate(&self.id, &seen)?;
        Ok(())
    }

    /// Total flattened parameter count.
    pub fn flat_len(&self) -> usize {
        self.params.iter().map(|p| p.kind.width()).sum()
    }
}

/// The pixels a plug-in renders, in place.
pub struct PluginFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA, row-major (row 0 = top), `width * height` pixels.
    pub pixels: &'a mut [[f32; 4]],
    /// Buffer pixels per layer pixel (preview resolution).
    pub scale: f64,
    /// API 2: buffer-pixel position of layer pixel (0, 0) ([`Buf::offset`]; padding shifts it).
    pub origin: [f64; 2],
    /// API 2: the layer's bounds in layer pixels.
    pub layer_size: [f64; 2],
}

/// An image the host hands an API 2 plug-in (the input at another time, or another layer).
/// Same layout as [`PluginFrame`]: premultiplied RGBA, row 0 = top, `origin` = buffer pixels of
/// layer pixel (0, 0) in this image.
#[derive(Clone, Debug, Default)]
pub struct PluginImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<[f32; 4]>,
    pub origin: [f64; 2],
    pub scale: f64,
}

impl PluginImage {
    fn from_buf(b: Buf) -> PluginImage {
        PluginImage { width: b.img.width, height: b.img.height, pixels: b.img.data, origin: b.offset, scale: b.scale }
    }

    /// This image resampled onto a `width × height` buffer grid at `origin`/`scale` (the current
    /// frame's); the pixels unchanged when the grids already match.
    pub fn on_grid(&self, width: u32, height: u32, origin: [f64; 2], scale: f64) -> Vec<[f32; 4]> {
        if self.width == width && self.height == height && self.origin == origin && self.scale == scale {
            return self.pixels.clone();
        }
        let k = self.scale / scale.max(1e-9);
        let src = crate::Image { width: self.width, height: self.height, data: self.pixels.clone() };
        crate::util::gen_image(width, height, |x, y| {
            let lx = (x as f64 + 0.5 - origin[0]) * k + self.origin[0];
            let ly = (y as f64 + 0.5 - origin[1]) * k + self.origin[1];
            src.sample_bilinear(lx, ly)
        })
        .data
    }
}

/// Services available during an API 2 render ([`EffectPlugin::render_v2`]).
pub trait PluginHost {
    /// This effect's input (its layer with masks and the effects above this one) at another
    /// **layer time** in seconds, in its own extent (see [`PluginImage::origin`]; it is not
    /// padded). `None` when unavailable (adjustment layers, no host).
    fn input_at(&self, layer_time: f64) -> Option<PluginImage>;
    /// The layer chosen in Layer parameter `param_id` at **layer time** `layer_time` (converted
    /// to composition time), effects and masks applied, resampled into this layer's buffer
    /// (same size, origin and scale as the frame, centred when the layers differ in size).
    /// `None` when unset or unavailable.
    fn layer_input(&self, param_id: &str, layer_time: f64) -> Option<PluginImage>;
    /// All flattened parameter values (and texts) at another layer time.
    fn params_at(&self, layer_time: f64) -> Option<(Vec<f64>, Vec<String>)>;
    /// Stored keyframe times of a declared parameter, in ascending layer-time seconds.
    fn param_key_times(&self, _id: &str) -> Vec<f64> {
        Vec::new()
    }
    /// Composition frame rate (30 when unknown).
    fn frame_rate(&self) -> f64;
    /// Layer time of the current render, seconds.
    fn time(&self) -> f64;
    /// A stable id of the applied effect instance: the same on every frame of one effect on one
    /// layer, different for every layer and every application of the effect. Plug-ins that keep
    /// state between frames pool their native instances by it. 0 when unknown.
    fn instance_key(&self) -> u64 {
        0
    }
    /// The layer's source time range in **layer time** seconds as (first, end): the first source
    /// frame starts at `first` and the source ends at `end` (see [`crate::EffectEnv::layer_span`]).
    /// `None` when the source has no duration or the host does not know it (retimers then
    /// assume an unbounded range).
    fn frame_range(&self) -> Option<(f64, f64)> {
        None
    }
    /// The layer's enabled masks at the current time, flattened to polylines in buffer pixels
    /// (`point * scale + offset`, matching point parameters), including masks whose mode is
    /// `None` so path-driven plug-ins can use them without the renderer clipping the layer.
    fn mask_paths(&self) -> Vec<crate::MaskShape> {
        Vec::new()
    }
    /// Look up a cached blob in a declared pool (`PluginManifest::cache.pools`).
    fn cache_get(&self, _pool: &str, _key: &[u8]) -> Option<Arc<[u8]>> {
        None
    }
    /// Store a cached blob in a declared pool (`PluginManifest::cache.pools`). `cost_us` is the
    /// approximate recomputation time in microseconds (0 uses the default per-byte estimate).
    fn cache_put(&self, _pool: &str, _key: &[u8], _data: Vec<u8>, _cost_us: u64) -> bool {
        false
    }
    /// Clear RAM entries belonging to a declared pool (scoped to the instance when `perInstance`).
    fn cache_clear(&self, _pool: &str) {}
    /// Derive a deterministic 16-byte cache key from the inputs declared in `pool`'s manifest spec.
    fn cache_derive_key(&self, _pool: &str, _extra: &[u8]) -> Option<[u8; 16]> {
        None
    }
    /// Whether the enclosing render has been called off (e.g. superseded scrub frame or shutdown).
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Pack `masks` (already in buffer pixels) into the flat `f64` array passed to a WebAssembly
/// plug-in's optional `ec_set_masks(ptr, len)`:
/// `[mask_count, (closed_0_or_1, inverted_0_or_1, point_count, x0, y0, x1, y1, …), …]`.
pub fn flatten_mask_paths(masks: &[crate::MaskShape]) -> Vec<f64> {
    const MAX_MASKS: usize = 256;
    const MAX_VERTICES: usize = 65_536;
    let mut valid = Vec::new();
    let mut total_pts = 0usize;
    for m in masks.iter().take(MAX_MASKS) {
        let pts: Vec<[f64; 2]> =
            m.points.iter().copied().filter(|p| p[0].is_finite() && p[1].is_finite()).take(MAX_VERTICES.saturating_sub(total_pts)).collect();
        if pts.len() < 2 {
            continue;
        }
        total_pts += pts.len();
        valid.push((m.closed, m.inverted, pts));
        if total_pts >= MAX_VERTICES {
            break;
        }
    }
    let mut out = Vec::with_capacity(1 + valid.len() * 3 + total_pts * 2);
    out.push(valid.len() as f64);
    for (closed, inverted, pts) in valid {
        out.push(if closed { 1.0 } else { 0.0 });
        out.push(if inverted { 1.0 } else { 0.0 });
        out.push(pts.len() as f64);
        for [x, y] in pts {
            out.push(x);
            out.push(y);
        }
    }
    out
}

/// The [`PluginHost::instance_key`] for an effect group with `uid`, offset so it is never 0.
pub fn instance_key_for_uid(uid: u64) -> u64 {
    (1u64 << 32) | u64::from(uid as u32)
}

/// The [`PluginHost::instance_key`] of the effect `ctx` renders: its instance seed (stable per
/// effect instance), offset so it is never 0.
pub fn ctx_instance_key(ctx: &EffectCtx) -> u64 {
    (1u64 << 32) | u64::from(ctx.seed)
}

/// Parameter values for one render, flattened (see the module docs) with typed accessors.
pub struct PluginParams<'a> {
    pub manifest: &'a PluginManifest,
    pub flat: &'a [f64],
    /// One string per text / hidden parameter, in declaration order.
    pub texts: &'a [String],
}

impl PluginParams<'_> {
    fn slot(&self, id: &str) -> Option<&[f64]> {
        let mut at = 0;
        for p in &self.manifest.params {
            let w = p.kind.width();
            if p.id == id {
                return self.flat.get(at..at + w);
            }
            at += w;
        }
        None
    }
    /// Slider / angle / popup index / checkbox (0 or 1).
    pub fn f(&self, id: &str) -> f64 {
        self.slot(id).and_then(|s| s.first().copied()).unwrap_or(0.0)
    }
    pub fn b(&self, id: &str) -> bool {
        self.f(id) != 0.0
    }
    /// Point in frame pixels.
    pub fn point(&self, id: &str) -> [f64; 2] {
        self.slot(id).and_then(|s| Some([*s.first()?, *s.get(1)?])).unwrap_or([0.0; 2])
    }
    /// 3D point: x, y in frame pixels, z as is.
    pub fn point3(&self, id: &str) -> [f64; 3] {
        self.slot(id).and_then(|s| Some([*s.first()?, *s.get(1)?, *s.get(2)?])).unwrap_or([0.0; 3])
    }
    pub fn color(&self, id: &str) -> [f64; 4] {
        self.slot(id).and_then(|s| Some([*s.first()?, *s.get(1)?, *s.get(2)?, *s.get(3)?])).unwrap_or([1.0; 4])
    }
    /// The layer chosen in a layer parameter.
    pub fn layer(&self, id: &str) -> Option<u64> {
        self.slot(id).and_then(|s| s.first().copied()).filter(|v| *v >= 0.0).map(|v| v as u64)
    }
    /// A text / hidden parameter's string (empty for other ids).
    pub fn text(&self, id: &str) -> &str {
        let mut at = 0;
        for p in &self.manifest.params {
            if p.kind.is_text() {
                if p.id == id {
                    return self.texts.get(at).map(String::as_str).unwrap_or("");
                }
                at += 1;
            }
        }
        ""
    }
}

/// An effect plug-in.
pub trait EffectPlugin: Send + Sync {
    fn manifest(&self) -> &PluginManifest;
    /// Process `frame` in place. `time` is layer time in seconds. An error leaves the frame as
    /// it was (the error is logged once).
    fn render(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64) -> Result<(), String>;
    /// Where the plug-in came from (a file path, `built-in`…), for listings.
    fn source(&self) -> String {
        "built-in".into()
    }
    /// API 2: transparent pixels to add on every side of the buffer before rendering (glows,
    /// blurs, regions of definition larger than the input), in buffer pixels. `layer_size` is
    /// the layer's size in layer pixels (the frame's [`PluginFrame::layer_size`]; 0 when unknown)
    /// and `instance_key` the [`PluginHost::instance_key`] this render will have.
    fn padding(&self, _params: &PluginParams, _time: f64, _scale: f64, _layer_size: [f64; 2], _instance_key: u64) -> u32 {
        0
    }
    /// API 2: [`EffectPlugin::padding`] with host services (e.g. cancellation checks).
    fn padding_v2(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], host: &dyn PluginHost) -> u32 {
        self.padding(params, time, scale, layer_size, host.instance_key())
    }
    /// Notify the plug-in that an applied effect instance has been removed.
    fn destroy(&self, _instance: u64) {}
    /// API 2: [`EffectPlugin::render`] with host services. The default calls `render`. May be
    /// called from several threads at once.
    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, _host: &dyn PluginHost) -> Result<(), String> {
        self.render(frame, params, time)
    }
    /// Whether rendering reads the layer at other times (its neighbouring frames). Default
    /// false; the render cache keys a layer with such an effect on its layer time. WebAssembly
    /// ABI 2 plug-ins return true.
    fn reads_other_times(&self) -> bool {
        false
    }
    /// Whether rendering reads its own parameters at times other than the current frame.
    fn reads_param_history(&self) -> bool {
        match self.manifest().cache.mode {
            PluginCacheMode::Auto => self.manifest().api >= 2,
            PluginCacheMode::Stateless | PluginCacheMode::TimeDependent => self.manifest().cache.reads_param_history,
            PluginCacheMode::Temporal | PluginCacheMode::Uncached => true,
        }
    }
    /// Bounded temporal frame radius around the current frame (`Some(0)` = current frame only,
    /// `Some(r)` = at most `r` frames before/after, `None` = unknown, unbounded, or uncached).
    fn temporal_radius(&self) -> Option<u32> {
        match self.manifest().cache.mode {
            PluginCacheMode::Auto => None,
            PluginCacheMode::Stateless | PluginCacheMode::TimeDependent => (!self.manifest().cache.reads_param_history).then_some(0),
            PluginCacheMode::Temporal => (!self.manifest().cache.reads_param_history).then_some(self.manifest().cache.temporal_radius).flatten(),
            PluginCacheMode::Uncached => None,
        }
    }
    /// Optional on-canvas viewer overlay primitives in layer effect space (#3741). Only called
    /// while the effect is selected in the Composition viewer and [`PluginManifest::overlay`] is
    /// true.
    fn overlay(&self, _params: &PluginParams, _time: f64, _layer_size: [f64; 2]) -> Result<Vec<OverlayOp>, String> {
        Ok(Vec::new())
    }
    /// Optional vector drawing primitives for a `custom_ui` parameter in Effect Controls.
    fn ui_draw(
        &self,
        _param_id: &str,
        _params: &PluginParams,
        _time: f64,
        _size: [f32; 2],
        _state: &str,
        _histogram: Option<&[[u32; 256]; 5]>,
    ) -> Result<Vec<UiDrawOp>, String> {
        Ok(Vec::new())
    }
    /// Optional RGBA8 pixel buffer (`width * height * 4` bytes) for a `custom_ui` parameter in
    /// Effect Controls (for custom color wheels, vectorscopes, waveforms, etc.).
    fn ui_pixels(
        &self,
        _param_id: &str,
        _params: &PluginParams,
        _time: f64,
        _width: u32,
        _height: u32,
        _state: &str,
        _histogram: Option<&[[u32; 256]; 5]>,
    ) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    /// Optional pointer / scroll event handler for a `custom_ui` parameter in Effect Controls.
    fn ui_event(&self, _param_id: &str, _params: &PluginParams, _time: f64, _state: &str, _event: &UiEvent) -> Result<UiEventResponse, String> {
        Ok(UiEventResponse::default())
    }
    /// Whether this plug-in supports launching an external standalone editor for `param_id`.
    fn supports_external_editor(&self, param_id: &str) -> bool {
        self.manifest().params.iter().any(|p| p.id == param_id && matches!(p.kind, PluginParamKind::CustomUi { external_editor: true, .. }))
    }
    /// Launch a standalone external editor window connected to the host over the per-session IPC
    /// endpoint and frame exchange file named in `req`. Implementations must return promptly after
    /// spawning the window/process without blocking the caller.
    fn open_editor(&self, _req: &OpenEditorRequest) -> Result<(), String> {
        Err("this plug-in does not provide an external editor".into())
    }
}

/// A stop in a [`UiDrawOp::LinearGradient`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiGradientStop {
    pub t: f32,
    pub color: [f32; 4],
}

/// Horizontal text alignment for [`UiDrawOp::Text`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiTextAlign {
    #[default]
    Left,
    Center,
    Right,
}

fn default_ui_stroke_width() -> f32 {
    1.0
}
fn default_ui_text_size() -> f32 {
    12.0
}

/// A drawing primitive emitted by a plug-in's `custom_ui` canvas callback (`ec_ui_draw`).
/// Coordinates are in canvas-local logical pixels (`[0, 0]` = top-left); colours are display sRGB
/// `[r, g, b, a]` in `0.0..=1.0`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum UiDrawOp {
    Rect {
        min: [f32; 2],
        max: [f32; 2],
        #[serde(default)]
        fill: Option<[f32; 4]>,
        #[serde(default)]
        stroke: Option<[f32; 4]>,
        #[serde(default = "default_ui_stroke_width")]
        stroke_width: f32,
        #[serde(default)]
        rounding: f32,
    },
    LinearGradient {
        min: [f32; 2],
        max: [f32; 2],
        from: [f32; 2],
        to: [f32; 2],
        stops: Vec<UiGradientStop>,
        #[serde(default)]
        rounding: f32,
    },
    Circle {
        center: [f32; 2],
        radius: f32,
        #[serde(default)]
        fill: Option<[f32; 4]>,
        #[serde(default)]
        stroke: Option<[f32; 4]>,
        #[serde(default = "default_ui_stroke_width")]
        stroke_width: f32,
    },
    Arc {
        center: [f32; 2],
        radius: f32,
        start_angle: f32,
        end_angle: f32,
        color: [f32; 4],
        #[serde(default = "default_ui_stroke_width")]
        width: f32,
    },
    Polyline {
        points: Vec<[f32; 2]>,
        #[serde(default)]
        fill: Option<[f32; 4]>,
        #[serde(default)]
        stroke: Option<[f32; 4]>,
        #[serde(default = "default_ui_stroke_width")]
        stroke_width: f32,
        #[serde(default)]
        closed: bool,
        #[serde(default)]
        dashed: bool,
    },
    Bezier {
        p0: [f32; 2],
        c1: [f32; 2],
        c2: [f32; 2],
        p1: [f32; 2],
        color: [f32; 4],
        #[serde(default = "default_ui_stroke_width")]
        width: f32,
    },
    /// Indexed triangle mesh: each vertex is `[x, y, r, g, b, a]`.
    Mesh {
        vertices: Vec<[f32; 6]>,
        indices: Vec<u32>,
    },
    Text {
        at: [f32; 2],
        text: String,
        #[serde(default = "default_ui_text_size")]
        size: f32,
        color: [f32; 4],
        #[serde(default)]
        align: UiTextAlign,
        #[serde(default)]
        mono: bool,
    },
    Clip {
        min: [f32; 2],
        max: [f32; 2],
    },
    Unclip,
}

pub const MAX_UI_DRAW_OPS: usize = 2048;
pub const MAX_UI_POINTS: usize = 4096;
pub const MAX_UI_MESH_VERTS: usize = 8192;
pub const MAX_UI_MESH_INDICES: usize = 24576;
pub const MAX_UI_GRADIENT_STOPS: usize = 32;

fn clamp_rgba(c: [f32; 4]) -> [f32; 4] {
    c.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 })
}

fn finite2(p: [f32; 2]) -> bool {
    p[0].is_finite() && p[1].is_finite()
}

/// Clamp and bound untrusted `custom_ui` draw operations returned by a plug-in.
pub fn sanitize_ui_draw_ops(ops: Vec<UiDrawOp>) -> Vec<UiDrawOp> {
    ops.into_iter()
        .take(MAX_UI_DRAW_OPS)
        .filter_map(|op| match op {
            UiDrawOp::Rect { min, max, fill, stroke, stroke_width, rounding } => {
                if !finite2(min) || !finite2(max) {
                    return None;
                }
                Some(UiDrawOp::Rect {
                    min,
                    max,
                    fill: fill.map(clamp_rgba),
                    stroke: stroke.map(clamp_rgba),
                    stroke_width: if stroke_width.is_finite() { stroke_width.clamp(0.25, 32.0) } else { 1.0 },
                    rounding: if rounding.is_finite() { rounding.clamp(0.0, 64.0) } else { 0.0 },
                })
            }
            UiDrawOp::LinearGradient { min, max, from, to, stops, rounding } => {
                if !finite2(min) || !finite2(max) || !finite2(from) || !finite2(to) || stops.is_empty() {
                    return None;
                }
                let mut clean: Vec<UiGradientStop> = stops
                    .into_iter()
                    .take(MAX_UI_GRADIENT_STOPS)
                    .filter(|s| s.t.is_finite())
                    .map(|s| UiGradientStop { t: s.t.clamp(0.0, 1.0), color: clamp_rgba(s.color) })
                    .collect();
                if clean.is_empty() {
                    return None;
                }
                clean.sort_by(|a, b| a.t.total_cmp(&b.t));
                Some(UiDrawOp::LinearGradient {
                    min,
                    max,
                    from,
                    to,
                    stops: clean,
                    rounding: if rounding.is_finite() { rounding.clamp(0.0, 64.0) } else { 0.0 },
                })
            }
            UiDrawOp::Circle { center, radius, fill, stroke, stroke_width } => {
                if !finite2(center) || !radius.is_finite() {
                    return None;
                }
                Some(UiDrawOp::Circle {
                    center,
                    radius: radius.clamp(0.5, 1024.0),
                    fill: fill.map(clamp_rgba),
                    stroke: stroke.map(clamp_rgba),
                    stroke_width: if stroke_width.is_finite() { stroke_width.clamp(0.25, 32.0) } else { 1.0 },
                })
            }
            UiDrawOp::Arc { center, radius, start_angle, end_angle, color, width } => {
                if !finite2(center) || !radius.is_finite() || !start_angle.is_finite() || !end_angle.is_finite() {
                    return None;
                }
                Some(UiDrawOp::Arc {
                    center,
                    radius: radius.clamp(0.5, 1024.0),
                    start_angle,
                    end_angle,
                    color: clamp_rgba(color),
                    width: if width.is_finite() { width.clamp(0.25, 32.0) } else { 1.0 },
                })
            }
            UiDrawOp::Polyline { points, fill, stroke, stroke_width, closed, dashed } => {
                let pts: Vec<[f32; 2]> = points.into_iter().take(MAX_UI_POINTS).filter(|p| finite2(*p)).collect();
                if pts.len() < 2 {
                    return None;
                }
                Some(UiDrawOp::Polyline {
                    points: pts,
                    fill: fill.map(clamp_rgba),
                    stroke: stroke.map(clamp_rgba),
                    stroke_width: if stroke_width.is_finite() { stroke_width.clamp(0.25, 32.0) } else { 1.0 },
                    closed,
                    dashed,
                })
            }
            UiDrawOp::Bezier { p0, c1, c2, p1, color, width } => {
                if !finite2(p0) || !finite2(c1) || !finite2(c2) || !finite2(p1) {
                    return None;
                }
                Some(UiDrawOp::Bezier { p0, c1, c2, p1, color: clamp_rgba(color), width: if width.is_finite() { width.clamp(0.25, 32.0) } else { 1.0 } })
            }
            UiDrawOp::Mesh { vertices, indices } => {
                let verts: Vec<[f32; 6]> = vertices
                    .into_iter()
                    .take(MAX_UI_MESH_VERTS)
                    .filter(|v| v[0].is_finite() && v[1].is_finite())
                    .map(|v| {
                        let c = clamp_rgba([v[2], v[3], v[4], v[5]]);
                        [v[0], v[1], c[0], c[1], c[2], c[3]]
                    })
                    .collect();
                let n = verts.len() as u32;
                let mut clean_idx = Vec::with_capacity(indices.len().min(MAX_UI_MESH_INDICES));
                for tri in indices.into_iter().take(MAX_UI_MESH_INDICES).collect::<Vec<_>>().chunks_exact(3) {
                    if tri[0] < n && tri[1] < n && tri[2] < n {
                        clean_idx.extend_from_slice(tri);
                    }
                }
                if verts.is_empty() || clean_idx.is_empty() {
                    return None;
                }
                Some(UiDrawOp::Mesh { vertices: verts, indices: clean_idx })
            }
            UiDrawOp::Text { at, text, size, color, align, mono } => {
                if !finite2(at) || text.is_empty() {
                    return None;
                }
                let text: String = text.chars().take(256).collect();
                Some(UiDrawOp::Text { at, text, size: if size.is_finite() { size.clamp(6.0, 96.0) } else { 12.0 }, color: clamp_rgba(color), align, mono })
            }
            UiDrawOp::Clip { min, max } => {
                if !finite2(min) || !finite2(max) {
                    return None;
                }
                Some(UiDrawOp::Clip { min, max })
            }
            UiDrawOp::Unclip => Some(UiDrawOp::Unclip),
        })
        .collect()
}

/// Pointer / wheel event delivered to a `custom_ui` canvas (`ec_ui_event`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiEventKind {
    Down,
    Drag,
    Up,
    DoubleClick,
    Hover,
    Scroll,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiEventButton {
    Primary,
    Secondary,
    Middle,
    #[default]
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiEvent {
    pub kind: UiEventKind,
    pub x: f32,
    pub y: f32,
    pub dx: f32,
    pub dy: f32,
    pub width: f32,
    pub height: f32,
    pub button: UiEventButton,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub scroll_x: f32,
    pub scroll_y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiCursor {
    Default,
    Pointer,
    Grab,
    Grabbing,
    Crosshair,
    Move,
    ResizeHorizontal,
    ResizeVertical,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiParamUpdate {
    pub id: String,
    pub value: serde_json::Value,
}

fn default_one_f64() -> f64 {
    1.0
}

/// An image reference inside an external editor session's frame exchange file.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EditorImageRef {
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub origin: [f64; 2],
    #[serde(default = "default_one_f64")]
    pub scale: f64,
}

/// Request passed to [`EffectPlugin::open_editor`] to launch a standalone editor window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenEditorRequest {
    pub session_id: String,
    pub ipc_addr: String,
    pub auth_token: String,
    pub exchange_path: String,
    pub param_id: String,
    pub time: f64,
    pub title: String,
    pub state: String,
    pub flat: Vec<f64>,
    #[serde(default)]
    pub texts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<EditorImageRef>,
    pub layer_size: [f64; 2],
    pub comp_size: [f64; 2],
    pub fps: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiEventResponse {
    #[serde(default, rename = "setParams")]
    pub set_params: Vec<UiParamUpdate>,
    #[serde(default)]
    pub cursor: Option<UiCursor>,
    #[serde(default)]
    pub repaint: bool,
    #[serde(default, rename = "openPopout")]
    pub open_popout: Option<bool>,
    #[serde(default, rename = "openExternalEditor")]
    pub open_external_editor: Option<bool>,
}

static SLOTS: [OnceLock<Arc<dyn EffectPlugin>>; MAX_PLUGINS] = [const { OnceLock::new() }; MAX_PLUGINS];

/// Registered plug-in effects, in registration order.
fn plugin_specs() -> &'static RwLock<Vec<&'static EffectSpec>> {
    static P: OnceLock<RwLock<Vec<&'static EffectSpec>>> = OnceLock::new();
    P.get_or_init(|| RwLock::new(vec![]))
}

/// The registered plug-in effects.
pub fn plugins() -> Vec<&'static EffectSpec> {
    plugin_specs().read().map(|v| v.clone()).unwrap_or_default()
}

pub(crate) fn find_spec(id: &str) -> Option<&'static EffectSpec> {
    plugin_specs().read().ok()?.iter().copied().find(|spec| spec.id == id)
}

/// How many plug-in effects are registered. It only grows, so a changed count tells that effects
/// were registered since it was last read (helpers and plug-ins load after a project opened).
pub fn plugin_count() -> usize {
    plugin_specs().read().map(|v| v.len()).unwrap_or(0)
}

/// The last render error of each plug-in effect (cleared by its next good render), so the UI can
/// show it on the effect.
fn render_errors() -> &'static RwLock<std::collections::HashMap<String, String>> {
    static E: OnceLock<RwLock<std::collections::HashMap<String, String>>> = OnceLock::new();
    E.get_or_init(Default::default)
}

/// Why the last render of plug-in effect `id` failed, if it did (the frame was left as it was).
pub fn plugin_error(id: &str) -> Option<String> {
    render_errors().read().ok()?.get(id).cloned()
}

fn set_plugin_error(id: &str, error: Option<String>) {
    let Ok(mut m) = render_errors().write() else { return };
    match error {
        Some(e) => {
            m.insert(id.to_string(), e);
        }
        None => {
            m.remove(id);
        }
    }
}

/// Live progress reported for an active plug-in / external helper effect instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginProgress {
    pub done: u64,
    pub total: u64,
    pub message: Option<String>,
}

impl PluginProgress {
    /// Progress fraction in `0.0..=1.0`, or `None` when `total == 0` (indeterminate).
    pub fn fraction(&self) -> Option<f32> {
        if self.total == 0 { None } else { Some(((self.done.min(self.total) as f64) / (self.total as f64)) as f32) }
    }

    /// Whether the reported progress reached or exceeded a non-zero total.
    pub fn is_complete(&self) -> bool {
        self.total > 0 && self.done >= self.total
    }
}

type ProgressWake = Arc<dyn Fn() + Send + Sync>;

fn render_progress() -> &'static RwLock<std::collections::HashMap<u64, PluginProgress>> {
    static P: OnceLock<RwLock<std::collections::HashMap<u64, PluginProgress>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

fn progress_threads() -> &'static RwLock<std::collections::HashMap<u64, std::collections::HashMap<std::thread::ThreadId, u32>>> {
    static T: OnceLock<RwLock<std::collections::HashMap<u64, std::collections::HashMap<std::thread::ThreadId, u32>>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Associate `thread` as currently executing plug-in instance `instance` (reference-counted for nesting).
pub fn register_progress_thread(instance: u64, thread: std::thread::ThreadId) {
    if let Ok(mut map) = progress_threads().write() {
        *map.entry(instance).or_default().entry(thread).or_insert(0) += 1;
    }
}

/// Remove one nested execution association between `instance` and `thread`.
pub fn unregister_progress_thread(instance: u64, thread: std::thread::ThreadId) {
    if let Ok(mut map) = progress_threads().write()
        && let Some(threads) = map.get_mut(&instance)
    {
        if let Some(count) = threads.get_mut(&thread) {
            if *count <= 1 {
                threads.remove(&thread);
            } else {
                *count -= 1;
            }
        }
        if threads.is_empty() {
            map.remove(&instance);
        }
    }
}

/// Whether any plug-in / external helper instance currently reports active progress.
pub fn has_active_progress() -> bool {
    render_progress().read().is_ok_and(|m| !m.is_empty())
}

/// Whether `thread` is currently executing a plug-in instance with active progress.
pub fn thread_has_active_progress(thread: std::thread::ThreadId) -> bool {
    let Ok(active) = render_progress().read() else { return false };
    if active.is_empty() {
        return false;
    }
    let Ok(owners) = progress_threads().read() else { return false };
    active.keys().any(|inst| owners.get(inst).is_some_and(|threads| threads.contains_key(&thread)))
}

fn progress_wake_slot() -> &'static RwLock<Option<ProgressWake>> {
    static W: OnceLock<RwLock<Option<ProgressWake>>> = OnceLock::new();
    W.get_or_init(Default::default)
}

/// Register a UI repaint callback invoked (throttled) when helper progress changes.
pub fn set_progress_wake(wake: ProgressWake) {
    if let Ok(mut w) = progress_wake_slot().write() {
        *w = Some(wake);
    }
}

fn notify_progress_wake(immediate: bool) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        const THROTTLE: Duration = Duration::from_millis(66);
        static LAST_WAKE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
        let lock = LAST_WAKE.get_or_init(|| Mutex::new(None));
        let now = Instant::now();
        let mut last = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !immediate && last.is_some_and(|t| now.saturating_duration_since(t) < THROTTLE) {
            return;
        }
        *last = Some(now);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = immediate;

    let cb = progress_wake_slot().read().ok().and_then(|w| w.clone());
    if let Some(cb) = cb {
        cb();
    }
}

/// Current active progress of plug-in / helper instance `instance`, if any.
pub fn plugin_progress(instance: u64) -> Option<PluginProgress> {
    render_progress().read().ok()?.get(&instance).cloned()
}

/// Update active progress for plug-in / helper instance `instance`.
pub fn set_plugin_progress(instance: u64, done: u64, total: u64, message: Option<String>) {
    let progress = PluginProgress { done, total, message };
    let is_complete = progress.is_complete();
    let was_absent = match render_progress().write() {
        Ok(mut m) => m.insert(instance, progress).is_none(),
        Err(_) => return,
    };
    notify_progress_wake(was_absent || is_complete);
}

/// Clear active progress for plug-in / helper instance `instance`.
pub fn clear_plugin_progress(instance: u64) {
    let removed = match render_progress().write() {
        Ok(mut m) => m.remove(&instance).is_some(),
        Err(_) => return,
    };
    if removed {
        notify_progress_wake(true);
    }
}

/// The plug-in behind a registered effect id.
pub fn plugin(id: &str) -> Option<Arc<dyn EffectPlugin>> {
    SLOTS.iter().filter_map(|s| s.get()).find(|p| p.manifest().id == id).cloned()
}

/// Whether the registered plug-in `id` reads the layer at other times (its neighbouring frames),
/// so the render cache must key its layer on the layer time.
pub fn reads_other_times(id: &str) -> bool {
    SLOTS.iter().filter_map(|s| s.get()).any(|p| {
        if p.manifest().id != id {
            return false;
        }
        match p.manifest().cache.mode {
            PluginCacheMode::Auto => p.reads_other_times(),
            PluginCacheMode::Stateless | PluginCacheMode::TimeDependent => false,
            PluginCacheMode::Temporal | PluginCacheMode::Uncached => true,
        }
    })
}

/// Whether the registered plug-in `id` depends on layer time directly (not just evaluated params).
pub fn is_time_dependent(id: &str) -> bool {
    SLOTS.iter().filter_map(|s| s.get()).any(|p| {
        if p.manifest().id != id {
            return false;
        }
        match p.manifest().cache.mode {
            PluginCacheMode::Auto => p.reads_other_times(),
            PluginCacheMode::Stateless => false,
            PluginCacheMode::TimeDependent | PluginCacheMode::Temporal | PluginCacheMode::Uncached => true,
        }
    })
}

/// Whether the registered plug-in `id` reads its own parameters at other times.
pub fn reads_param_history(id: &str) -> bool {
    SLOTS.iter().filter_map(|s| s.get()).any(|p| p.manifest().id == id && p.reads_param_history())
}

/// Whether the registered plug-in `id` opted out of layer caching (`mode: "uncached"`).
pub fn is_uncached(id: &str) -> bool {
    SLOTS.iter().filter_map(|s| s.get()).any(|p| p.manifest().id == id && p.manifest().cache.mode == PluginCacheMode::Uncached)
}

/// The bounded temporal frame radius declared by registered plug-in `id` (`None` if unregistered,
/// unbounded, or uncached).
pub fn temporal_radius(id: &str) -> Option<u32> {
    SLOTS.iter().filter_map(|s| s.get()).find(|p| p.manifest().id == id).and_then(|p| p.temporal_radius())
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

/// Split a plug-in parameter's API 2 `group` path into trimmed, non-empty display segments.
pub fn group_segments(group: &str) -> Vec<&str> {
    group.split('/').map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// Convert a plug-in group display segment into a `PropGroup` match id that `parse_path` treats
/// as a single literal segment (no `.`, `#`, or leading `@`). Ordinary ASCII and Unicode labels
/// pass through unchanged.
pub(crate) fn group_segment_id(seg: &str) -> String {
    if !seg.contains(['.', '#']) && !seg.starts_with('@') {
        return seg.to_string();
    }
    let mut out = String::with_capacity(seg.len());
    for (i, ch) in seg.chars().enumerate() {
        if matches!(ch, '.' | '#') || (i == 0 && ch == '@') {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() || out.starts_with(['#', '@']) { format!("g_{out}") } else { out }
}

/// Full property path (`group/sub/id`, or bare `id` when ungrouped) for a plug-in parameter.
pub fn param_path(p: &PluginParam) -> String {
    let segs = group_segments(&p.group);
    if segs.is_empty() {
        return p.id.clone();
    }
    let mut out = String::new();
    for seg in segs {
        out.push_str(&group_segment_id(seg));
        out.push('/');
    }
    out.push_str(&p.id);
    out
}

/// Declared display label for a registered plug-in's nested group match path (`a/b`).
pub(crate) fn group_display_name(effect_id: &str, match_path: &str) -> Option<String> {
    let p = plugin(effect_id)?;
    for param in &p.manifest().params {
        let mut cur = String::new();
        for seg in group_segments(&param.group) {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(&group_segment_id(seg));
            if cur == match_path {
                return Some(seg.to_string());
            }
        }
    }
    None
}

fn param_value<'a>(params: &'a Params, p: &PluginParam) -> Option<&'a Value> {
    let path = param_path(p);
    params.get(&path).or_else(|| (path != p.id).then(|| params.get(&p.id)).flatten())
}

fn param_spec(p: &PluginParam) -> ParamSpec {
    let (default, ui) = match &p.kind {
        PluginParamKind::Slider { default, min, max, slider_min, slider_max, decimals, integer } => (
            Value::Scalar(*default),
            ParamUi::Slider {
                min: *min,
                max: *max,
                slider_min: slider_min.unwrap_or(*min),
                slider_max: slider_max.unwrap_or(*max),
                decimals: if *integer { 0 } else { *decimals },
            },
        ),
        PluginParamKind::Angle { default } => (Value::Scalar(*default), ParamUi::Angle),
        PluginParamKind::Checkbox { default } => (Value::Bool(*default), ParamUi::Checkbox),
        PluginParamKind::Popup { options, default } => (Value::Enum(*default), ParamUi::Popup { options: options.clone() }),
        PluginParamKind::Point { default } => (Value::Vec2(*default), ParamUi::Point),
        PluginParamKind::Color { default } => (Value::Color(*default), ParamUi::Color),
        PluginParamKind::Point3 { default } => (Value::Vec3(*default), ParamUi::Point3),
        PluginParamKind::Layer => (Value::Layer(None), ParamUi::Layer),
        PluginParamKind::Text { default } => (Value::Str(default.clone()), ParamUi::Text),
        PluginParamKind::Hidden { default } => (Value::Str(default.clone()), ParamUi::Hidden),
        PluginParamKind::CustomUi { default, height, expanded, popout, popout_size, external_editor } => (
            Value::Str(default.clone()),
            ParamUi::CustomUi {
                height: if height.is_finite() { height.clamp(24.0, 1024.0) } else { 160.0 },
                expanded: *expanded,
                popout: *popout,
                popout_size: popout_size.filter(|s| s[0].is_finite() && s[1].is_finite()).map(|s| [s[0].clamp(320.0, 3840.0), s[1].clamp(220.0, 2160.0)]),
                external_editor: *external_editor,
            },
        ),
        PluginParamKind::Curve { default, rgb } => {
            let def = if default.is_empty() {
                if *rgb { r#"{"rgb":"0,0 1,1","red":"0,0 1,1","green":"0,0 1,1","blue":"0,0 1,1"}"#.to_string() } else { "0,0 1,1".to_string() }
            } else {
                default.clone()
            };
            (Value::Str(def), ParamUi::Curve { rgb: *rgb })
        }
    };
    ParamSpec { id: leak(&param_path(p)), name: leak(&p.name), default, ui }
}

/// Register a plug-in effect: it appears in Effects & Presets under its category and is
/// applied by id like a built-in. Fails for a bad manifest, a taken id or when
/// [`MAX_PLUGINS`] are registered.
pub fn register_plugin(plugin: Arc<dyn EffectPlugin>) -> Result<&'static EffectSpec, String> {
    let m = plugin.manifest().clone();
    m.validate()?;
    let mut specs = plugin_specs().write().map_err(|_| "plug-in registry poisoned".to_string())?;
    if crate::registry().iter().any(|s| s.id == m.id) || specs.iter().any(|s| s.id == m.id) {
        return Err(format!("an effect with id `{}` is already registered", m.id));
    }
    let slot = SLOTS
        .iter()
        .position(|s| s.get().is_none())
        .ok_or_else(|| format!("too many plug-in effects: a session registers at most {MAX_PLUGINS}; remove some plug-ins and restart EffectCraft"))?;
    SLOTS[slot].set(plugin).map_err(|_| "plug-in slot taken".to_string())?;
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| effectcraft_project::set_plugin_temporal_radius(temporal_radius));
    let spec: &'static EffectSpec = Box::leak(Box::new(EffectSpec {
        id: leak(&m.id),
        name: leak(&m.name),
        category: leak(&m.category),
        params: m.params.iter().map(param_spec).collect(),
        render: TRAMPOLINES[slot],
        gpu: false,
        float: true,
    }));
    specs.push(spec);
    Ok(spec)
}

/// Each slot needs its own `fn` (effect render functions are plain function pointers).
fn trampoline<const I: usize>(ctx: &EffectCtx, buf: Buf) -> Buf {
    run_slot(I, ctx, buf)
}

/// Concatenate `A` runs of `B` render functions (`N` = `A * B`), for the table below.
const fn concat<const A: usize, const B: usize, const N: usize>(parts: [[RenderFn; B]; A]) -> [RenderFn; N] {
    let mut out = [trampoline::<0> as RenderFn; N];
    let mut i = 0;
    while i < N {
        out[i] = parts[i / B][i % B];
        i += 1;
    }
    out
}

/// 16 trampolines `base ..= base + 15`.
macro_rules! t16 {
    ($b:expr) => {
        [
            trampoline::<{ $b }> as RenderFn,
            trampoline::<{ $b + 1 }> as RenderFn,
            trampoline::<{ $b + 2 }> as RenderFn,
            trampoline::<{ $b + 3 }> as RenderFn,
            trampoline::<{ $b + 4 }> as RenderFn,
            trampoline::<{ $b + 5 }> as RenderFn,
            trampoline::<{ $b + 6 }> as RenderFn,
            trampoline::<{ $b + 7 }> as RenderFn,
            trampoline::<{ $b + 8 }> as RenderFn,
            trampoline::<{ $b + 9 }> as RenderFn,
            trampoline::<{ $b + 10 }> as RenderFn,
            trampoline::<{ $b + 11 }> as RenderFn,
            trampoline::<{ $b + 12 }> as RenderFn,
            trampoline::<{ $b + 13 }> as RenderFn,
            trampoline::<{ $b + 14 }> as RenderFn,
            trampoline::<{ $b + 15 }> as RenderFn,
        ]
    };
}

/// Four runs of `$inner` (each `$n` long, starting `$n` apart) from `$b`: `$total` trampolines.
macro_rules! x4 {
    ($inner:ident, $b:expr, $n:literal, $total:literal) => {
        concat::<4, $n, $total>([$inner!($b), $inner!($b + $n), $inner!($b + 2 * $n), $inner!($b + 3 * $n)])
    };
}
macro_rules! t64 {
    ($b:expr) => {
        x4!(t16, $b, 16, 64)
    };
}
macro_rules! t256 {
    ($b:expr) => {
        x4!(t64, $b, 64, 256)
    };
}
macro_rules! t1024 {
    ($b:expr) => {
        x4!(t256, $b, 256, 1024)
    };
}

const TRAMPOLINES: [RenderFn; MAX_PLUGINS] = t1024!(0);

/// Flatten an instance's evaluated parameters for the plug-in (points mapped to frame pixels).
pub fn flatten(m: &PluginManifest, ctx: &EffectCtx, buf: &Buf) -> Vec<f64> {
    flatten_params(m, ctx.params, buf.offset, buf.scale, ctx.layer_size)
}

/// [`flatten`] for any evaluated parameters, with points mapped by buffer `offset` and `scale`.
/// A parameter the instance doesn't have (saved before the plug-in gained it, and not upgraded
/// yet, or restored by Undo) reads as its default in the manifest, not as 0; `layer_size` sizes a
/// point default, which is a fraction of the layer.
pub fn flatten_params(m: &PluginManifest, params: &Params, offset: [f64; 2], scale: f64, layer_size: [f64; 2]) -> Vec<f64> {
    let to_px = |q: [f64; 2]| (q[0] * scale + offset[0], q[1] * scale + offset[1]);
    let mut out = Vec::with_capacity(m.flat_len());
    for p in &m.params {
        let v = param_value(params, p);
        match &p.kind {
            PluginParamKind::Point { default } => {
                let q = v.map(Value::as_vec2).unwrap_or([default[0] * layer_size[0], default[1] * layer_size[1]]);
                let (x, y) = to_px(q);
                out.extend([x, y]);
            }
            PluginParamKind::Point3 { default } => {
                let q = v.map(Value::as_vec3).unwrap_or(*default);
                let (x, y) = to_px([q[0], q[1]]);
                out.extend([x, y, q[2]]);
            }
            PluginParamKind::Color { default } => match v {
                Some(v) => out.extend(v.as_color().iter().map(|x| *x as f64)),
                None => out.extend(default),
            },
            PluginParamKind::Checkbox { default } => out.push(if v.map(Value::as_bool).unwrap_or(*default) { 1.0 } else { 0.0 }),
            PluginParamKind::Popup { default, .. } => out.push(v.map(Value::as_enum).unwrap_or(*default) as f64),
            PluginParamKind::Layer => out.push(v.and_then(Value::as_layer).map(|l| l as f64).unwrap_or(-1.0)),
            PluginParamKind::Curve { default, rgb } => {
                let s = match v {
                    Some(Value::Str(s)) => s.as_str(),
                    _ => default.as_str(),
                };
                flatten_curve_value(s, *rgb, &mut out);
            }
            PluginParamKind::Text { .. } | PluginParamKind::Hidden { .. } | PluginParamKind::CustomUi { .. } => {}
            PluginParamKind::Slider { default, .. } | PluginParamKind::Angle { default } => out.push(v.map(Value::as_f64).unwrap_or(*default)),
        }
    }
    out
}

/// The strings of an instance's text / hidden / curve parameters, in declaration order.
pub fn flatten_texts(m: &PluginManifest, params: &Params) -> Vec<String> {
    m.params
        .iter()
        .filter_map(|p| match &p.kind {
            PluginParamKind::Text { default }
            | PluginParamKind::Hidden { default }
            | PluginParamKind::Curve { default, .. }
            | PluginParamKind::CustomUi { default, .. } => Some(match param_value(params, p) {
                Some(Value::Str(s)) => s.clone(),
                _ => default.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The host services of one render, on top of the effect context and the (padded) buffer.
struct RenderHost<'a, 'b> {
    ctx: &'a EffectCtx<'b>,
    manifest: &'a PluginManifest,
    params: &'a PluginParams<'a>,
    before_pixels: &'a [[f32; 4]],
    input_hash: OnceLock<u128>,
    width: u32,
    height: u32,
    offset: [f64; 2],
    scale: f64,
}

impl RenderHost<'_, '_> {
    /// The frame's pixel grid without pixels (what [`crate::util::fit_layer`] measures).
    fn grid(&self) -> Buf {
        Buf { img: crate::Image { width: self.width, height: self.height, data: vec![] }, offset: self.offset, scale: self.scale }
    }
}

impl PluginHost for RenderHost<'_, '_> {
    fn is_cancelled(&self) -> bool {
        self.ctx.env.host.is_some_and(crate::EffectHost::is_cancelled)
    }

    fn input_at(&self, layer_time: f64) -> Option<PluginImage> {
        let Some(host) = self.ctx.env.host else {
            log::warn!("plug-in `{}`: input_at({layer_time:.4}) unavailable: no render host", self.manifest.id);
            return None;
        };
        host.self_at(layer_time, self.ctx.env.effect_index).map(PluginImage::from_buf)
    }

    fn layer_input(&self, param_id: &str, layer_time: f64) -> Option<PluginImage> {
        let ctx = self.ctx;
        let key = self.manifest.params.iter().find(|p| p.id == param_id).map(param_path);
        let path = key.as_deref().unwrap_or(param_id);
        let lookup = if ctx.params.get(path).is_some() || path == param_id { path } else { param_id };
        let lid = ctx.params.get(lookup)?.as_layer()?;
        let other = if (layer_time - ctx.time).abs() < 1e-9 {
            ctx.layer_param(lookup, true)?
        } else {
            let host = ctx.env.host?;
            // Source / Masks show no effects; the default (Effects & Masks) does.
            let with_effects = !matches!(ctx.params.get(&crate::layer_source_id(lookup)).map(Value::as_enum), Some(0 | 1));
            host.layer_at(lid, ctx.env.comp_time + (layer_time - ctx.time), with_effects)?
        };
        let img = crate::util::fit_layer(ctx, &self.grid(), &other, false);
        Some(PluginImage { width: img.width, height: img.height, pixels: img.data, origin: self.offset, scale: self.scale })
    }

    fn params_at(&self, layer_time: f64) -> Option<(Vec<f64>, Vec<String>)> {
        let p = self.ctx.env.host?.params_at(layer_time)?;
        Some((flatten_params(self.manifest, &p, self.offset, self.scale, self.ctx.layer_size), flatten_texts(self.manifest, &p)))
    }

    fn param_key_times(&self, id: &str) -> Vec<f64> {
        let key = self.manifest.params.iter().find(|p| p.id == id).map(param_path);
        let path = key.as_deref().unwrap_or(id);
        self.ctx.env.host.map_or_else(Vec::new, |host| {
            let times = host.param_key_times(path);
            if times.is_empty() && path != id { host.param_key_times(id) } else { times }
        })
    }

    fn frame_rate(&self) -> f64 {
        self.ctx.fps()
    }

    fn time(&self) -> f64 {
        self.ctx.time
    }

    fn instance_key(&self) -> u64 {
        ctx_instance_key(self.ctx)
    }

    fn frame_range(&self) -> Option<(f64, f64)> {
        self.ctx.env.layer_span
    }

    fn mask_paths(&self) -> Vec<crate::MaskShape> {
        let (ox, oy) = (self.offset[0], self.offset[1]);
        let scale = self.scale;
        self.ctx
            .env
            .masks
            .iter()
            .map(|m| crate::MaskShape {
                name: m.name.clone(),
                points: m.points.iter().map(|p| [p[0] * scale + ox, p[1] * scale + oy]).collect(),
                closed: m.closed,
                inverted: m.inverted,
            })
            .collect()
    }

    fn cache_get(&self, pool: &str, key: &[u8]) -> Option<Arc<[u8]>> {
        crate::plugin_cache::get(self.manifest, pool, ctx_instance_key(self.ctx), key)
    }

    fn cache_put(&self, pool: &str, key: &[u8], data: Vec<u8>, cost_us: u64) -> bool {
        crate::plugin_cache::put(self.manifest, pool, ctx_instance_key(self.ctx), key, data, cost_us)
    }

    fn cache_clear(&self, pool: &str) {
        crate::plugin_cache::clear_pool(self.manifest, pool, ctx_instance_key(self.ctx));
    }

    fn cache_derive_key(&self, pool: &str, extra: &[u8]) -> Option<[u8; 16]> {
        let spec = self.manifest.cache.pool(pool)?;
        let input_hash = spec.depends_on_input.then(|| *self.input_hash.get_or_init(|| crate::plugin_cache::hash_pixels_128(self.before_pixels)));
        Some(crate::plugin_cache::derive_pool_key(self.manifest, spec, self.width, self.height, self.scale, input_hash, self.ctx.time, self.params, extra))
    }
}

fn run_slot(slot: usize, ctx: &EffectCtx, mut buf: Buf) -> Buf {
    let Some(plugin) = SLOTS[slot].get() else { return buf };
    if ctx.env.host.is_some_and(crate::EffectHost::is_cancelled) {
        return buf;
    }
    let m = plugin.manifest();
    let texts = flatten_texts(m, ctx.params);
    let flat = flatten(m, ctx, &buf);
    let pad_params = PluginParams { manifest: m, flat: &flat, texts: &texts };
    let pad_host = RenderHost {
        ctx,
        manifest: m,
        params: &pad_params,
        before_pixels: &[],
        input_hash: OnceLock::new(),
        width: buf.img.width,
        height: buf.img.height,
        offset: buf.offset,
        scale: buf.scale,
    };
    let pad = plugin.padding_v2(&pad_params, ctx.time, buf.scale, ctx.layer_size, &pad_host).min(MAX_PADDING);
    if ctx.env.host.is_some_and(crate::EffectHost::is_cancelled) {
        return buf;
    }
    let before = buf.clone();
    // Padding moves the layer origin, which points are measured from.
    let flat = if pad > 0 {
        buf.pad(pad);
        flatten(m, ctx, &buf)
    } else {
        flat
    };
    let params = PluginParams { manifest: m, flat: &flat, texts: &texts };
    let (width, height, offset, scale) = (buf.img.width, buf.img.height, buf.offset, buf.scale);
    let host = RenderHost { ctx, manifest: m, params: &params, before_pixels: &before.img.data, input_hash: OnceLock::new(), width, height, offset, scale };
    let mut frame = PluginFrame { width, height, pixels: &mut buf.img.data, scale, origin: offset, layer_size: ctx.layer_size };
    if let Err(e) = plugin.render_v2(&mut frame, &params, ctx.time, &host) {
        if host.is_cancelled() {
            log::debug!("plug-in `{}` cancelled: {e}", m.id);
            return before;
        }
        log::warn!("plug-in `{}`: {e}", m.id);
        set_plugin_error(&m.id, Some(e));
        return before;
    }
    if plugin_error(&m.id).is_some() {
        set_plugin_error(&m.id, None);
    }
    buf
}

#[cfg(test)]
mod curve_tests {
    use super::*;

    #[test]
    fn curve_param_flattens_to_256_samples_and_rgb_to_1024() {
        let m = PluginManifest {
            api: 1,
            id: "org.test.curve".into(),
            name: "Curve Test".into(),
            category: "Color Correction".into(),
            version: String::new(),
            author: String::new(),
            description: String::new(),
            overlay: false,
            margin: 0,
            cache: Default::default(),
            params: vec![
                PluginParam {
                    id: "tone".into(),
                    name: "Tone".into(),
                    group: String::new(),
                    kind: PluginParamKind::Curve { default: "0,0 0.5,0.8 1,1".into(), rgb: false },
                },
                PluginParam {
                    id: "rgb".into(),
                    name: "RGB".into(),
                    group: String::new(),
                    kind: PluginParamKind::Curve {
                        default: r#"{"rgb":"0,0 1,1","red":"0,0 0.5,0.9 1,1","green":"0,0 1,1","blue":"0,0 0.5,0.2 1,1"}"#.into(),
                        rgb: true,
                    },
                },
            ],
        };
        assert!(m.validate().is_ok());
        assert_eq!(m.flat_len(), CURVE_LUT_SAMPLES * 5);
        let params = Params::default();
        let flat = flatten_params(&m, &params, [0.0, 0.0], 1.0, [100.0, 100.0]);
        assert_eq!(flat.len(), CURVE_LUT_SAMPLES * 5);
        // Tone curve lifts midtones well above 0.5.
        assert!(flat[128] > 0.75 && flat[128] < 0.85, "midtone={}", flat[128]);
        // RGB curve: master stays linear (~0.5), red lifts (~0.9), blue drops (~0.2).
        let base = CURVE_LUT_SAMPLES;
        assert!((flat[base + 128] - 0.5).abs() < 0.02);
        assert!(flat[base + CURVE_LUT_SAMPLES + 128] > 0.85);
        assert!(flat[base + CURVE_LUT_SAMPLES * 3 + 128] < 0.25);
        // Texts also preserve the raw strings for API 2 plug-ins.
        let texts = flatten_texts(&m, &params);
        assert_eq!(texts.len(), 2);
        assert!(texts[0].contains("0.5,0.8"));
    }

    #[test]
    fn custom_ui_serde_and_open_popout() {
        let p_default: PluginParam = serde_json::from_str(r#"{"id":"ui","name":"UI","type":"customui"}"#).unwrap();
        assert!(matches!(p_default.kind, PluginParamKind::CustomUi { popout: true, popout_size: None, external_editor: false, .. }));

        let p_alias: PluginParam = serde_json::from_str(r#"{"id":"ui2","name":"UI2","type":"custom_ui","popout":false,"popoutSize":[1100,720]}"#).unwrap();
        assert!(matches!(
            p_alias.kind,
            PluginParamKind::CustomUi { popout: false, popout_size: Some([w, h]), external_editor: false, .. } if (w - 1100.0).abs() < 0.01 && (h - 720.0).abs() < 0.01
        ));

        let p_ext: PluginParam = serde_json::from_str(r#"{"id":"ui3","name":"UI3","type":"custom_ui","externalEditor":true}"#).unwrap();
        assert!(matches!(p_ext.kind, PluginParamKind::CustomUi { external_editor: true, .. }));
        let spec = param_spec(&p_ext);
        assert!(matches!(spec.ui, ParamUi::CustomUi { external_editor: true, .. }));
        let ui_json = serde_json::to_string(&spec.ui).unwrap();
        assert!(ui_json.contains("\"external_editor\":true"));
        let legacy_ui: ParamUi = serde_json::from_str(r#"{"kind":"CustomUi"}"#).unwrap();
        assert!(matches!(legacy_ui, ParamUi::CustomUi { external_editor: false, .. }));
        let legacy_ui_json = serde_json::to_string(&legacy_ui).unwrap();
        assert!(!legacy_ui_json.contains("external_editor"));

        let r_open: UiEventResponse = serde_json::from_str(r#"{"openPopout":true}"#).unwrap();
        assert_eq!(r_open.open_popout, Some(true));
        assert_eq!(r_open.open_external_editor, None);
        let r_close: UiEventResponse = serde_json::from_str(r#"{"openPopout":false}"#).unwrap();
        assert_eq!(r_close.open_popout, Some(false));
        let r_ext_open: UiEventResponse = serde_json::from_str(r#"{"openExternalEditor":true}"#).unwrap();
        assert_eq!(r_ext_open.open_external_editor, Some(true));
        let r_ext_close: UiEventResponse = serde_json::from_str(r#"{"openExternalEditor":false}"#).unwrap();
        assert_eq!(r_ext_close.open_external_editor, Some(false));
        let r_none: UiEventResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(r_none.open_popout, None);
        assert_eq!(r_none.open_external_editor, None);
    }

    #[test]
    fn grouped_plugin_params_nest_and_resolve_through_host() {
        struct MockHost {
            layer_calls: std::sync::Mutex<Vec<(u64, u32)>>,
            key_calls: std::sync::Mutex<Vec<String>>,
        }
        impl crate::EffectHost for MockHost {
            fn layer(&self, id: u64, masks_and_effects: bool) -> Option<crate::LayerPixels> {
                self.layer_calls.lock().unwrap().push((id, if masks_and_effects { 2 } else { 0 }));
                Some(crate::LayerPixels { buf: crate::Buf { img: crate::Image::new(4, 4), offset: [0.0, 0.0], scale: 1.0 }, size: [4.0, 4.0] })
            }
            fn layer_masks(&self, id: u64) -> Option<crate::LayerPixels> {
                self.layer_calls.lock().unwrap().push((id, 1));
                Some(crate::LayerPixels { buf: crate::Buf { img: crate::Image::new(4, 4), offset: [0.0, 0.0], scale: 1.0 }, size: [4.0, 4.0] })
            }
            fn audio(&self, _: u64, _: f64, _: usize, _: u32) -> Option<Vec<f32>> {
                None
            }
            fn param_key_times(&self, id: &str) -> Vec<f64> {
                self.key_calls.lock().unwrap().push(id.to_string());
                if id == "边缘精修/feather" { vec![0.5, 1.5] } else { vec![] }
            }
        }
        struct P(PluginManifest);
        impl EffectPlugin for P {
            fn manifest(&self) -> &PluginManifest {
                &self.0
            }
            fn render(&self, _: &mut PluginFrame, _: &PluginParams, _: f64) -> Result<(), String> {
                Ok(())
            }
        }
        let params: Vec<PluginParam> = serde_json::from_value(serde_json::json!([
            {"id": "master", "name": "Master", "type": "slider", "default": 1.0, "min": 0.0, "max": 10.0},
            {"id": "feather", "name": "Feather", "group": "边缘精修", "type": "slider", "default": 2.5, "min": 0.0, "max": 20.0},
            {"id": "detail", "name": "Detail", "group": " 高级 / 细节 ", "type": "slider", "default": 3.0, "min": 0.0, "max": 10.0},
            {"id": "matte", "name": "Matte", "group": "Matte 1.5", "type": "layer"},
            {"id": "note", "name": "Note", "group": "red", "type": "text", "default": "hi"},
            {"id": "mode", "name": "Mode", "group": "高级 / 细节", "type": "popup", "options": ["A", "B"], "default": 1}
        ]))
        .unwrap();
        let m = PluginManifest {
            api: 2,
            id: "org.test.effects.grouped-params".into(),
            name: "Grouped".into(),
            category: "Test Plug-ins".into(),
            version: "1".into(),
            author: String::new(),
            description: String::new(),
            overlay: false,
            margin: 0,
            cache: Default::default(),
            params,
        };
        let spec = register_plugin(Arc::new(P(m.clone()))).unwrap();
        assert_eq!(spec.params[0].id, "master");
        assert_eq!(spec.params[1].id, "边缘精修/feather");
        assert_eq!(spec.params[2].id, "高级/细节/detail");
        assert_eq!(spec.params[3].id, "Matte 1_5/matte");
        assert_eq!(spec.params[4].id, "red/note");
        assert_eq!(spec.params[5].id, "高级/细节/mode");

        let mut next = 1;
        let mut g = crate::instantiate(spec, &mut effectcraft_project::build::Ids(&mut next), spec.name, [100.0, 100.0]);
        assert_eq!(g.sub("边缘精修").unwrap().name, "边缘精修");
        assert_eq!(g.sub("高级").unwrap().sub("细节").unwrap().name, "细节");
        assert_eq!(g.sub("Matte 1_5").unwrap().name, "Matte 1.5");
        assert_eq!(g.sub("red").unwrap().name, "red");
        assert!(g.sub("Matte 1_5").unwrap().get("matteSource").is_some());

        g.prop_mut("边缘精修/feather").unwrap().value = Value::Scalar(9.0);
        g.prop_mut("Matte 1_5/matte").unwrap().value = Value::Layer(Some(42));
        g.prop_mut("Matte 1_5/matteSource").unwrap().value = Value::Enum(1);
        g.prop_mut("red/note").unwrap().value = Value::Str("ok".into());
        // Simulate a returning dropped popup inside a nested group.
        let mode = g.prop_mut("高级/细节/mode").unwrap();
        mode.ui = ParamUi::Hidden;
        mode.value = Value::Enum(0);

        let evaluated = crate::flatten_params(&g, &mut |pr| pr.value.clone());
        assert!(evaluated.get("高级/细节/mode").is_none(), "grouped dropped popup must be omitted");
        let flat = flatten_params(&m, &evaluated, [0.0, 0.0], 1.0, [100.0, 100.0]);
        assert_eq!(flat[1], 9.0);
        assert_eq!(flat[3], 42.0);
        assert_eq!(flat[4], 1.0, "omitted grouped popup falls back to manifest default");
        assert_eq!(flatten_texts(&m, &evaluated), vec!["ok".to_string()]);

        // Direct flat Params maps remain readable for un-migrated callers/tests.
        let mut legacy = Params::default();
        legacy.values.insert("feather".into(), Value::Scalar(6.0));
        legacy.values.insert("note".into(), Value::Str("legacy".into()));
        assert_eq!(flatten_params(&m, &legacy, [0.0, 0.0], 1.0, [100.0, 100.0])[1], 6.0);
        assert_eq!(flatten_texts(&m, &legacy), vec!["legacy".to_string()]);

        let host = MockHost { layer_calls: Default::default(), key_calls: Default::default() };
        let ctx = EffectCtx {
            time: 0.0,
            layer_size: [100.0, 100.0],
            seed: 0,
            adjustment: false,
            params: &evaluated,
            env: crate::EffectEnv { host: Some(&host), ..Default::default() },
        };
        let pp = PluginParams { manifest: &m, flat: &flat, texts: &["ok".into()] };
        let rh = RenderHost {
            ctx: &ctx,
            manifest: &m,
            params: &pp,
            before_pixels: &[],
            input_hash: OnceLock::new(),
            width: 4,
            height: 4,
            offset: [0.0, 0.0],
            scale: 1.0,
        };
        assert!(rh.layer_input("matte", 0.0).is_some());
        assert_eq!(*host.layer_calls.lock().unwrap(), vec![(42, 1)]);
        assert_eq!(rh.param_key_times("feather"), vec![0.5, 1.5]);
        assert_eq!(*host.key_calls.lock().unwrap(), vec!["边缘精修/feather".to_string()]);
    }
}
