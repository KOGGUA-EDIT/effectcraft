//! Unified Blender 3D rendering backend.
//!
//! A run of 3D layers (including collapsed 3D precomps) is gathered into one
//! [`BlenderSceneRequest`] containing the active camera, lights, referenced `.blend` scene
//! layers, and evaluated EffectCraft 3D layer cards. A native host implements
//! [`BlenderBackend`] and returns the single physically rendered, linear premultiplied RGBA
//! frame so Blender geometry and EffectCraft layers share one 3D space (shadows, refraction,
//! reflections, volumetrics and anti-aliased intersections) without Z-buffer compositing.
//!
//! Coordinate convention (matches `crates/engine/src/cmd/blender.rs`):
//! - EffectCraft right-handed world: `+X` right, `+Y` down, `+Z` forward (into screen).
//! - Blender right-handed world: `+X` right, `+Y` forward, `+Z` up.
//! - Rigid transform `R` with determinant `+1`: `(x, y, z) -> (x, z, -y)` scaled by `unit_scale`.

use std::collections::BTreeMap;
use std::sync::Arc;

use effectcraft_color::BlendMode;
use effectcraft_geom::{Mat4, Vec3, vec3};
use effectcraft_project::{Comp, ItemKind, Layer, LayerSource, LightKind, Renderer as CompRenderer};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::adv::{encode, render_layers};
use super::compose::{camera_for, view_size};
use super::light::{Material as ClassicMaterial, lights_at};
use crate::{EvalCtx, Image, Renderer};

/// Blender render engine selector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlenderEngine {
    #[default]
    Eevee,
    Cycles,
}

/// How EffectCraft layer transforms map onto the primary `.blend` scene.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlenderTransformMode {
    /// Keep `.blend` objects at rest and invert the primary layer transform onto the camera,
    /// EffectCraft lights, and EffectCraft cards.
    #[default]
    InverseCamera,
    /// Shift EffectCraft comp center `(comp_w/2, comp_h/2, 0)` to Blender `(0, 0, 0)` and apply
    /// the primary layer transform directly to the `.blend` root/target object so `.blend`
    /// lights remain fixed in world space.
    TransformObject,
}

/// Typed custom property value exchanged between `.blend` IDProperties and EffectCraft keyframes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BlenderCustomValue {
    Float(f64),
    Int(i64),
    Bool(bool),
    Vec3([f64; 3]),
    Color([f64; 4]),
    Str(String),
}

/// Description of a single custom property discovered on a `.blend` control object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderCustomPropDesc {
    pub name: String,
    /// `"float"`, `"int"`, `"bool"`, `"vec3"`, `"color"`, or `"string"`.
    pub kind: String,
    pub value: BlenderCustomValue,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub soft_min: Option<f64>,
    pub soft_max: Option<f64>,
}

/// Description of a single inspectable control on a `.blend` scene (shape key, custom property,
/// modifier input, or object visibility).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderControlDesc {
    pub binding: String,
    pub label: String,
    pub category: String,
    pub object: String,
    /// `"float"`, `"int"`, `"bool"`, `"vec3"`, `"color"`, or `"string"`.
    pub kind: String,
    pub value: BlenderCustomValue,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub soft_min: Option<f64>,
    pub soft_max: Option<f64>,
}

/// Live Link connection state reported by the host backend for a Blender 3D layer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlenderLiveStatus {
    pub connected: bool,
    pub launching: bool,
    pub revision: u64,
    pub endpoint: String,
}

/// Pending Live Link change pulled from an open Blender GUI session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderLiveUpdate {
    pub layer_id: u64,
    pub revision: u64,
    pub transform_rev: u64,
    pub transform_matrix_bl: Option<[[f64; 4]; 4]>,
}

/// Lightweight non-rendering transform / custom-property push to a live Blender GUI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderLiveSyncRequest {
    pub layer_id: u64,
    pub blend_path: String,
    pub comp_width: f64,
    pub comp_height: f64,
    pub unit_scale: f64,
    pub comp_time: f64,
    pub fps: f64,
    pub camera: BlenderCamera,
    pub blend_layer: BlenderSceneLayer,
}

/// Camera depth-of-field parameters in Blender units.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderDof {
    pub focus_distance: f64,
    pub fstop: f64,
}

/// Active camera converted into Blender world coordinates (`matrix_world` is row-major 4×4).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderCamera {
    pub matrix_world: [[f64; 4]; 4],
    pub ortho: bool,
    pub focal_length_mm: f64,
    pub sensor_width_mm: f64,
    pub ortho_scale: f64,
    pub shift_x: f64,
    pub shift_y: f64,
    pub dof: Option<BlenderDof>,
}

/// Evaluated light converted into Blender world coordinates (`matrix_world` is row-major 4×4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderLight {
    pub name: String,
    /// `"SUN"`, `"POINT"`, `"SPOT"`, or `"AREA"`.
    pub kind: String,
    pub matrix_world: [[f64; 4]; 4],
    pub color: [f64; 3],
    pub energy: f64,
    pub spot_size_rad: f64,
    pub spot_blend: f64,
    pub area_shape: String,
    pub area_size: f64,
    pub area_size_y: f64,
    pub area_spread_rad: f64,
    pub casts_shadows: bool,
    pub shadow_radius: f64,
}

/// Combined EffectCraft Ambient + Environment lighting mapped onto Blender's World shader.
#[derive(Clone, Debug)]
pub struct BlenderWorld {
    pub has_ambient: bool,
    pub ambient_color: [f64; 3],
    pub has_env: bool,
    pub env_color: [f64; 3],
    pub env_rotation_rad: f64,
    pub env_casts_shadows: bool,
    pub env_content_hash: u64,
    pub env_image: Option<Arc<Image>>,
}

/// A `.blend` scene layer inside the unified 3D run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlenderSceneLayer {
    pub layer_id: u64,
    pub name: String,
    pub blend_path: String,
    /// Accumulated layer → world matrix in EffectCraft coordinates (includes collapsed precomps).
    pub world_matrix_ec: [[f64; 4]; 4],
    pub time_sec: f64,
    pub scene_name: String,
    pub collection: String,
    pub transform_mode: BlenderTransformMode,
    pub transform_target: String,
    pub control_object: String,
    pub custom_props: BTreeMap<String, BlenderCustomValue>,
}

/// An evaluated EffectCraft 3D layer synced as a textured plane into Blender's unified space.
#[derive(Clone, Debug)]
pub struct BlenderEcCard {
    pub layer_id: u64,
    pub name: String,
    /// Accumulated layer → world matrix in EffectCraft coordinates (includes collapsed precomps).
    pub world_matrix_ec: [[f64; 4]; 4],
    /// Layer-space rectangle `[x0, y0, x1, y1]`.
    pub bounds: [f64; 4],
    pub opacity: f32,
    pub casts_shadows: bool,
    pub shadow_only: bool,
    pub accepts_lights: bool,
    pub accepts_shadows: bool,
    pub shadow_catcher: bool,
    pub holdout_only: bool,
    pub content_hash: u64,
    /// Premultiplied linear RGBA pixels, top-to-bottom.
    pub image: Arc<Image>,
}

/// Complete scene description passed to [`BlenderBackend::render_scene`].
#[derive(Clone, Debug)]
pub struct BlenderSceneRequest {
    pub width: u32,
    pub height: u32,
    pub comp_width: f64,
    pub comp_height: f64,
    pub scale: f64,
    pub unit_scale: f64,
    pub comp_time: f64,
    pub fps: f64,
    pub draft: bool,
    pub engine: BlenderEngine,
    pub samples: u32,
    pub ambient_occlusion: bool,
    pub ao_distance: f64,
    pub clay_mode: bool,
    pub camera: BlenderCamera,
    pub blend_layers: Vec<BlenderSceneLayer>,
    pub ec_cards: Vec<BlenderEcCard>,
    pub lights: Vec<BlenderLight>,
    pub world: Option<BlenderWorld>,
}

/// Host-provided native Blender rendering backend (returns `None` if unavailable or failed).
pub trait BlenderBackend: Send + Sync {
    fn render_scene(&self, req: &BlenderSceneRequest) -> Option<Image>;

    /// Register `.blend` layer paths to monitor on disk for automatic cache invalidation.
    fn register_watched_blends(&self, _entries: &[(u64, String)]) {}

    /// Monotonic stamp bumped when a watched `.blend` file or Live Link session changes.
    fn cache_stamp(&self) -> u64 {
        0
    }

    /// Launch or check a live-linked Blender GUI window for `layer_id`. Returns `Ok(true)` if
    /// a new GUI process was launched, `Ok(false)` if one was already connected.
    fn open_live_gui(&self, _layer_id: u64, _blend_path: &str) -> Result<bool, String> {
        Err("Blender Live GUI is not available in this build".into())
    }

    /// Current Live Link status for `layer_id`.
    fn live_status(&self, _layer_id: u64) -> BlenderLiveStatus {
        BlenderLiveStatus::default()
    }

    /// Drain pending updates from connected Live Link sessions.
    fn poll_live_updates(&self) -> Vec<BlenderLiveUpdate> {
        Vec::new()
    }

    /// Push a lightweight non-rendering transform / custom-property update to a live GUI.
    fn push_live_transform(&self, _req: BlenderLiveSyncRequest) {}

    /// Inspect user custom properties on a `.blend` control object.
    fn inspect_custom_props(
        &self,
        _layer_id: u64,
        _blend_path: &str,
        _scene_name: &str,
        _control_object: &str,
    ) -> Result<(String, Vec<BlenderCustomPropDesc>), String> {
        Err("Blender custom property inspection is not available in this build".into())
    }

    /// Inspect exposable controls (shape keys, custom properties, modifiers, and objects) in a
    /// `.blend` scene, returned as a JSON string.
    fn inspect_controls(&self, _layer_id: u64, _blend_path: &str, _scene_name: &str, _control_object: &str) -> Result<String, String> {
        Err("Blender control inspection is not available in this build".into())
    }
}

/// Map a position from EffectCraft right-handed world (right, down, forward) to Blender
/// right-handed world (right, forward, up).
pub fn ec_pos_to_blender(p: Vec3, unit_scale: f64) -> [f64; 3] {
    [p.x * unit_scale, p.z * unit_scale, -p.y * unit_scale]
}

/// Map a direction vector from EffectCraft world to Blender world (pure rotation, det = +1).
pub fn ec_vec_to_blender(v: Vec3) -> [f64; 3] {
    [v.x, v.z, -v.y]
}

/// Convert an EffectCraft row-major world matrix into a Blender row-major world matrix (`T · M · T⁻¹`).
pub fn ec_matrix_to_blender(m: Mat4, unit_scale: f64) -> [[f64; 4]; 4] {
    let s = unit_scale.max(1e-9);
    // R = [[1, 0, 0], [0, 0, 1], [0, -1, 0]], Rᵀ = [[1, 0, 0], [0, 0, -1], [0, 1, 0]].
    // T = diag(s, s, s) * R, T⁻¹ = Rᵀ * diag(1/s, 1/s, 1/s).
    let r = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]];
    let rt = [[1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]];
    let mut out = [[0.0; 4]; 4];
    for i in 0..3 {
        for j in 0..3 {
            let mut sum = 0.0;
            for k in 0..3 {
                for l in 0..3 {
                    sum += r[i][k] * m.0[k][l] * rt[l][j];
                }
            }
            out[i][j] = sum;
        }
        out[i][3] = (r[i][0] * m.0[0][3] + r[i][1] * m.0[1][3] + r[i][2] * m.0[2][3]) * s;
    }
    out[3][3] = 1.0;
    out
}

/// Inverse of `origin_shift_bl · ec_matrix_to_blender(m_ec, unit_scale)` used in
/// [`BlenderTransformMode::TransformObject`], returning the EffectCraft world matrix.
pub fn blender_matrix_to_ec(m_bl: [[f64; 4]; 4], comp_w: f64, comp_h: f64, unit_scale: f64) -> Mat4 {
    let s = unit_scale.max(1e-9);
    // R = [[1, 0, 0], [0, 0, 1], [0, -1, 0]], Rᵀ = [[1, 0, 0], [0, 0, -1], [0, 1, 0]].
    let r = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, -1.0, 0.0]];
    let rt = [[1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]];
    let center_bl = ec_pos_to_blender(vec3(comp_w * 0.5, comp_h * 0.5, 0.0), s);
    let t_bl = [m_bl[0][3] + center_bl[0], m_bl[1][3] + center_bl[1], m_bl[2][3] + center_bl[2]];
    let mut out = [[0.0; 4]; 4];
    for i in 0..3 {
        for j in 0..3 {
            let mut sum = 0.0;
            for k in 0..3 {
                for l in 0..3 {
                    sum += rt[i][k] * m_bl[k][l] * r[l][j];
                }
            }
            out[i][j] = sum;
        }
        out[i][3] = (rt[i][0] * t_bl[0] + rt[i][1] * t_bl[1] + rt[i][2] * t_bl[2]) / s;
    }
    out[3][3] = 1.0;
    Mat4(out)
}

/// Decompose an EffectCraft transform matrix (assuming anchor `[0, 0, 0]` and zeroed XYZ
/// rotation) into `(position, orientation_deg, scale_pct)` matching [`Mat4::layer_3d`].
pub fn decompose_ec_transform(m: Mat4) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let pos = [m.0[0][3], m.0[1][3], m.0[2][3]];
    let mut c0 = vec3(m.0[0][0], m.0[1][0], m.0[2][0]);
    let c1 = vec3(m.0[0][1], m.0[1][1], m.0[2][1]);
    let c2 = vec3(m.0[0][2], m.0[1][2], m.0[2][2]);
    let mut sx = c0.length();
    let sy = c1.length();
    let sz = c2.length();
    if c0.cross(c1).dot(c2) < 0.0 {
        sx = -sx;
        c0 = -c0;
    }
    let rx = if sx.abs() > 1e-9 { c0 / sx } else { vec3(1.0, 0.0, 0.0) };
    let ry = if sy.abs() > 1e-9 { c1 / sy } else { vec3(0.0, 1.0, 0.0) };
    let rz = if sz.abs() > 1e-9 { c2 / sz } else { vec3(0.0, 0.0, 1.0) };
    let rot = Mat4([[rx.x, ry.x, rz.x, 0.0], [rx.y, ry.y, rz.y, 0.0], [rx.z, ry.z, rz.z, 0.0], [0.0, 0.0, 0.0, 1.0]]);
    let orient = rot.orientation_angles();
    (pos, [orient.x, orient.y, orient.z], [sx * 100.0, sy * 100.0, sz * 100.0])
}

/// Convert an EffectCraft camera state into a Blender camera in world coordinates.
pub fn camera_to_blender(cam: &super::camera::CameraState, comp_w: f64, comp_h: f64, unit_scale: f64) -> BlenderCamera {
    let bx = ec_vec_to_blender(cam.right());
    let by = ec_vec_to_blender(-cam.down());
    let bz = ec_vec_to_blender(-cam.forward());
    let bt = ec_pos_to_blender(cam.eye, unit_scale);
    let matrix_world = [[bx[0], by[0], bz[0], bt[0]], [bx[1], by[1], bz[1], bt[1]], [bx[2], by[2], bz[2], bt[2]], [0.0, 0.0, 0.0, 1.0]];
    let sensor_width_mm = 36.0;
    let cw = comp_w.max(1.0);
    let _ = comp_h;
    let focal_length_mm = (sensor_width_mm * cam.zoom / cw).clamp(1.0, 5000.0);
    let ortho_scale = (cw / cam.zoom.max(1e-6)) * unit_scale;
    let dof = cam.dof.and_then(|d| {
        if d.aperture <= 1e-4 || d.blur_level <= 1e-4 || d.focus <= 1e-4 {
            return None;
        }
        let aperture_mm = (d.aperture * d.blur_level / cw) * sensor_width_mm;
        if aperture_mm <= 1e-6 {
            return None;
        }
        Some(BlenderDof { focus_distance: (d.focus * unit_scale).max(0.001), fstop: (focal_length_mm / aperture_mm).clamp(0.1, 64.0) })
    });
    BlenderCamera { matrix_world, ortho: cam.ortho, focal_length_mm, sensor_width_mm, ortho_scale, shift_x: 0.0, shift_y: 0.0, dof }
}

fn basis_from_neg_z(pos: [f64; 3], forward_dir: [f64; 3]) -> [[f64; 4]; 4] {
    let raw = Vec3::from(forward_dir);
    let bz = if raw.length() < 1e-9 { vec3(0.0, 0.0, 1.0) } else { -raw.normalize() };
    let up_hint = if bz.z.abs() > 0.99 { vec3(0.0, 1.0, 0.0) } else { vec3(0.0, 0.0, 1.0) };
    let bx = up_hint.cross(bz).normalize();
    let by = bz.cross(bx).normalize();
    [[bx.x, by.x, bz.x, pos[0]], [bx.y, by.y, bz.y, pos[1]], [bx.z, by.z, bz.z, pos[2]], [0.0, 0.0, 0.0, 1.0]]
}

fn basis_from_frame(pos: [f64; 3], right: Vec3, down: Vec3, fwd: Vec3) -> [[f64; 4]; 4] {
    let bx = ec_vec_to_blender(right.normalize());
    let by = ec_vec_to_blender(-down.normalize());
    let bz = ec_vec_to_blender(-fwd.normalize());
    [[bx[0], by[0], bz[0], pos[0]], [bx[1], by[1], bz[1], pos[1]], [bx[2], by[2], bz[2], pos[2]], [0.0, 0.0, 0.0, 1.0]]
}

fn area_shape_name(idx: u32) -> &'static str {
    match idx {
        1 => "SQUARE",
        2 => "DISK",
        3 => "ELLIPSE",
        _ => "RECTANGLE",
    }
}

fn lights_to_blender(ctx: &EvalCtx, unit_scale: f64) -> Vec<BlenderLight> {
    if ctx.comp.draft_3d {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, l) in lights_at(ctx).into_iter().enumerate() {
        let d = 750.0 * unit_scale;
        let (kind, energy_scale) = match l.kind {
            LightKind::Parallel => ("SUN", 3.5),
            LightKind::Point => ("POINT", 4.0 * std::f64::consts::PI * d * d),
            LightKind::Spot => ("SPOT", 4.0 * std::f64::consts::PI * d * d),
            LightKind::Area => ("AREA", 4.0 * std::f64::consts::PI * d * d),
            LightKind::Ambient | LightKind::Environment => continue,
        };
        let raw = [f64::from(l.color[0]).max(0.0), f64::from(l.color[1]).max(0.0), f64::from(l.color[2]).max(0.0)];
        let peak = raw[0].max(raw[1]).max(raw[2]);
        if peak <= 1e-6 {
            continue;
        }
        let color = raw.map(|c| c / peak);
        let pos = ec_pos_to_blender(l.pos, unit_scale);
        let matrix_world = if matches!(l.kind, LightKind::Area | LightKind::Spot) {
            let right = l.down.cross(l.dir);
            if right.length() > 1e-6 { basis_from_frame(pos, right, l.down, l.dir) } else { basis_from_neg_z(pos, ec_vec_to_blender(l.dir)) }
        } else {
            basis_from_neg_z(pos, ec_vec_to_blender(l.dir))
        };
        out.push(BlenderLight {
            name: format!("EC_Light_{idx}"),
            kind: kind.to_string(),
            matrix_world,
            color,
            energy: peak * energy_scale,
            spot_size_rad: (l.cone_half * 2.0).clamp(0.01, std::f64::consts::PI),
            spot_blend: l.feather.clamp(0.0, 1.0),
            area_shape: area_shape_name(l.area_shape).to_string(),
            area_size: (l.area_size * unit_scale).max(0.01),
            area_size_y: (l.area_size_y * unit_scale).max(0.01),
            area_spread_rad: l.area_spread_rad.clamp(0.0175, std::f64::consts::PI),
            casts_shadows: l.casts_shadows,
            shadow_radius: (l.shadow_diffusion * unit_scale).max(0.02),
        });
    }
    out
}

fn world_to_blender(r: &Renderer, ctx: &EvalCtx, linear: bool) -> Option<BlenderWorld> {
    if ctx.comp.draft_3d {
        return None;
    }
    let mut has_ambient = false;
    let mut ambient_color = [0.0f64; 3];
    let mut has_env = false;
    let mut env_color = [0.0f64; 3];
    let mut env_rotation_rad = 0.0;
    let mut env_casts_shadows = false;
    let mut env_src: Option<effectcraft_project::LayerId> = None;

    for layer in ctx.comp.layers.iter().filter(|l| l.is_light() && ctx.comp.effective_video(l) && l.is_active_at(ctx.time)) {
        let LayerSource::Light { kind } = layer.source else { continue };
        let Some(g) = layer.props.sub("lightOptions") else { continue };
        let k = (ctx.f(layer, g, "intensity", 100.0) / 100.0).max(0.0);
        let c = ctx.color(layer, g, "color");
        let lin = |v: f32| if linear { f64::from(v) } else { f64::from(craft_texture::srgb_to_linear(v.max(0.0))) };
        let rgb = [lin(c[0]) * k, lin(c[1]) * k, lin(c[2]) * k];
        match kind {
            LightKind::Ambient => {
                has_ambient = true;
                for i in 0..3 {
                    ambient_color[i] += rgb[i];
                }
            }
            LightKind::Environment if !has_env => {
                has_env = true;
                env_color = rgb;
                env_rotation_rad = ctx.f(layer, g, "rotation", 0.0).to_radians();
                env_casts_shadows = ctx.b(layer, g, "castsShadows");
                env_src = g.get("source").and_then(|p| ctx.value(layer, p).as_layer()).map(effectcraft_project::LayerId);
            }
            _ => {}
        }
    }
    if !has_ambient && !has_env {
        return None;
    }
    let env_image = has_env
        .then(|| {
            let src_layer = env_src.and_then(|id| ctx.comp.layer(id)).or_else(|| ctx.comp.layers.iter().find(|l| l.environment && l.is_active_at(ctx.time)))?;
            let buf = r.layer_buf(ctx, src_layer)?;
            (buf.img.width > 0 && buf.img.height > 0).then(|| linear_image(&buf.img, linear))
        })
        .flatten();
    let env_content_hash = env_image.as_deref().map_or(0, hash_image);
    Some(BlenderWorld { has_ambient, ambient_color, has_env, env_color, env_rotation_rad, env_casts_shadows, env_content_hash, env_image })
}

/// Whether the enclosing composition strictly selects the unified Blender 3D renderer.
pub(crate) fn active(r: &Renderer, ctx: &EvalCtx) -> bool {
    let top_comp = r.collapse3d.map_or(ctx.comp, |c| c.parent.comp);
    top_comp.renderer == CompRenderer::Blender3D
}

/// Global composition-level Blender 3D renderer settings.
struct GlobalOptions {
    unit_scale: f64,
    engine: BlenderEngine,
    samples: u32,
    sync_ec_layers: bool,
    sync_ec_lights: bool,
    ambient_occlusion: bool,
    ao_distance: f64,
    clay_mode: bool,
}

impl Default for GlobalOptions {
    fn default() -> Self {
        Self {
            unit_scale: 0.01,
            engine: BlenderEngine::Eevee,
            samples: 16,
            sync_ec_layers: true,
            sync_ec_lights: true,
            ambient_occlusion: true,
            ao_distance: 1.5,
            clay_mode: false,
        }
    }
}

/// Per-layer Blender scene options on a `LayerSource::Blender` layer.
#[derive(Default)]
struct LayerOptions {
    scene_name: String,
    collection: String,
    transform_mode: BlenderTransformMode,
    transform_target: String,
    control_object: String,
}

fn read_global_from_group(ctx: &EvalCtx, layer: &Layer, g: &effectcraft_project::PropGroup, o: &mut GlobalOptions) {
    if g.prop("unitScale").is_some() {
        o.unit_scale = ctx.f(layer, g, "unitScale", o.unit_scale).clamp(1e-6, 1000.0);
    }
    if g.prop("renderEngine").is_some() {
        o.engine = match ctx.e(layer, g, "renderEngine") {
            1 => BlenderEngine::Cycles,
            _ => BlenderEngine::Eevee,
        };
    }
    if g.prop("samples").is_some() {
        o.samples = ctx.f(layer, g, "samples", f64::from(o.samples)).round().clamp(1.0, 4096.0) as u32;
    }
    if let Some(p) = g.prop("syncEcLayers") {
        o.sync_ec_layers = ctx.value(layer, p).as_bool();
    }
    if let Some(p) = g.prop("syncEcLights") {
        o.sync_ec_lights = ctx.value(layer, p).as_bool();
    }
    if let Some(p) = g.prop("ambientOcclusion") {
        o.ambient_occlusion = ctx.value(layer, p).as_bool();
    }
    if g.prop("aoDistance").is_some() {
        o.ao_distance = ctx.f(layer, g, "aoDistance", o.ao_distance).clamp(0.05, 20.0);
    }
    if let Some(p) = g.prop("clayMode") {
        o.clay_mode = ctx.value(layer, p).as_bool();
    }
}

/// Read global Blender renderer options from the pinned `Blender Settings` layer, falling back to
/// the first `LayerSource::Blender` layer for unmigrated projects.
fn read_comp_options(ctx: &EvalCtx) -> GlobalOptions {
    let mut o = GlobalOptions::default();
    if let Some(settings) = ctx.comp.blender_settings_layer()
        && let Some(g) = settings.props.sub("blenderOptions")
    {
        read_global_from_group(ctx, settings, g, &mut o);
        return o;
    }
    if let Some(bl) = ctx.comp.layers.iter().find(|l| l.source.is_blender())
        && let Some(g) = bl.props.sub("blenderOptions")
    {
        read_global_from_group(ctx, bl, g, &mut o);
    }
    o
}

fn read_layer_options(ctx: &EvalCtx, layer: &Layer) -> LayerOptions {
    let mut o = LayerOptions::default();
    let Some(g) = layer.props.sub("blenderOptions") else { return o };
    if let Some(p) = g.prop("sceneName")
        && let effectcraft_keyframe::Value::Str(s) = ctx.value(layer, p)
    {
        o.scene_name = s;
    }
    if let Some(p) = g.prop("collection")
        && let effectcraft_keyframe::Value::Str(s) = ctx.value(layer, p)
    {
        o.collection = s;
    }
    if let Some(p) = g.prop("transformMode") {
        o.transform_mode = match ctx.value(layer, p).as_enum() {
            1 => BlenderTransformMode::TransformObject,
            _ => BlenderTransformMode::InverseCamera,
        };
    }
    if let Some(p) = g.prop("transformTarget")
        && let effectcraft_keyframe::Value::Str(s) = ctx.value(layer, p)
    {
        o.transform_target = s;
    }
    if let Some(p) = g.prop("controlObject")
        && let effectcraft_keyframe::Value::Str(s) = ctx.value(layer, p)
    {
        o.control_object = s;
    }
    o
}

/// Layers requiring EffectCraft's 2D compositing pass after the 3D scene renders.
fn needs_2d_composite(ctx: &EvalCtx, l: &Layer) -> bool {
    l.blend_mode != BlendMode::Normal || l.preserve_transparency || l.track_matte.is_some_and(|tm| tm.layer != l.id && ctx.comp.layer(tm.layer).is_some())
}

/// Evaluate all keyframeable custom properties and exposed controls inside
/// `layer.props.sub("blenderCustomProps")` and `layer.props.sub("blenderControls")`.
pub fn eval_custom_props(ctx: &EvalCtx, layer: &Layer) -> BTreeMap<String, BlenderCustomValue> {
    let mut out = BTreeMap::new();
    for group_name in ["blenderCustomProps", "blenderControls"] {
        let Some(g) = layer.props.sub(group_name) else { continue };
        for node in &g.children {
            let effectcraft_project::Node::Prop(p) = node else { continue };
            let inv_scale = p.value_scale.filter(|s| s.is_finite() && s.abs() > 1e-12).map_or(1.0, |s| 1.0 / s);
            let val = match ctx.value(layer, p) {
                effectcraft_keyframe::Value::Scalar(v) => BlenderCustomValue::Float(v * inv_scale),
                effectcraft_keyframe::Value::Bool(v) => BlenderCustomValue::Bool(v),
                effectcraft_keyframe::Value::Vec3(v) => BlenderCustomValue::Vec3([v[0] * inv_scale, v[1] * inv_scale, v[2] * inv_scale]),
                effectcraft_keyframe::Value::Color(v) => BlenderCustomValue::Color(v),
                effectcraft_keyframe::Value::Enum(v) => BlenderCustomValue::Int(i64::from(v)),
                effectcraft_keyframe::Value::Str(v) => BlenderCustomValue::Str(v),
                _ => continue,
            };
            out.insert(p.match_id.clone(), val);
        }
    }
    out
}

/// Build a [`BlenderLiveSyncRequest`] for a single Blender 3D layer in the active composition.
pub fn live_sync_request(ctx: &EvalCtx, layer: &Layer, blend_path: String) -> BlenderLiveSyncRequest {
    let global = read_comp_options(ctx);
    let opts = read_layer_options(ctx, layer);
    let cam = super::active_camera(ctx);
    let (cw, ch) = (ctx.comp.width as f64, ctx.comp.height as f64);
    let camera = camera_to_blender(&cam, cw, ch, global.unit_scale);
    let world = ctx.world_matrix(layer);
    let custom_props = eval_custom_props(ctx, layer);
    let blend_layer = BlenderSceneLayer {
        layer_id: layer.id.0,
        name: layer.name.clone(),
        blend_path: blend_path.clone(),
        world_matrix_ec: world.0,
        time_sec: ctx.source_time(layer).seconds(),
        scene_name: opts.scene_name,
        collection: opts.collection,
        transform_mode: opts.transform_mode,
        transform_target: opts.transform_target,
        control_object: opts.control_object,
        custom_props,
    };
    BlenderLiveSyncRequest {
        layer_id: layer.id.0,
        blend_path,
        comp_width: cw,
        comp_height: ch,
        unit_scale: global.unit_scale,
        comp_time: ctx.time.seconds(),
        fps: ctx.comp.frame_rate.as_f64(),
        camera,
        blend_layer,
    }
}

fn linear_image(img: &Image, already_linear: bool) -> Arc<Image> {
    if already_linear {
        return Arc::new(img.clone());
    }
    let mut out = img.clone();
    out.data.par_iter_mut().for_each(|p| {
        let a = p[3];
        if a > 1e-6 {
            for c in 0..3 {
                p[c] = craft_texture::srgb_to_linear((p[c] / a).max(0.0)) * a;
            }
        }
    });
    Arc::new(out)
}

fn hash_image(img: &Image) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x100000001b3);
    };
    mix(&mut h, u64::from(img.width));
    mix(&mut h, u64::from(img.height));
    for p in &img.data {
        let a = u64::from(p[0].to_bits()) | (u64::from(p[1].to_bits()) << 32);
        let b = u64::from(p[2].to_bits()) | (u64::from(p[3].to_bits()) << 32);
        mix(&mut h, a);
        mix(&mut h, b);
    }
    h
}

struct Collected {
    blend_layers: Vec<BlenderSceneLayer>,
    ec_cards: Vec<BlenderEcCard>,
    special: Vec<usize>,
}

fn collect_layers<'a>(r: &Renderer<'a>, ctx: &EvalCtx<'a>, layers: &[&'a Layer], linear: bool, out: &mut Collected, top_level: bool) {
    let outer = r.collapse3d.map_or(Mat4::IDENTITY, |c| c.world);
    for (idx, layer) in layers.iter().enumerate() {
        if !layer.has_video() || !layer.is_active_at(ctx.time) {
            continue;
        }
        let op = (ctx.opacity(layer) as f32 * r.opacity_mul()).clamp(0.0, 1.0);
        if op <= 0.0 {
            continue;
        }
        if top_level && needs_2d_composite(ctx, layer) {
            out.special.push(idx);
            continue;
        }
        if let Some(collapsed) = r.collapsed(ctx, layer) {
            if let Some((sub, nctx)) = r.collapse_into(ctx, layer, &collapsed, op)
                && let Some(nc) = r.project.comp(collapsed.item)
            {
                let any_solo = nc.any_solo();
                let nested: Vec<&'a Layer> = nc
                    .layers
                    .iter()
                    .rev()
                    .filter(|l| {
                        l.is_active_at(nctx.time)
                            && nc.layer_has_video(l)
                            && !l.switches.adjustment
                            && (!any_solo || nc.effective_solo(l))
                            && (sub.opts.guides || !l.switches.guide)
                    })
                    .collect();
                collect_layers(&sub, &nctx, &nested, linear, out, false);
            }
            continue;
        }
        match layer.source {
            LayerSource::Blender { item } => {
                let Some(ItemKind::Footage(f)) = r.project.item(item).map(|i| &i.kind) else { continue };
                if f.missing || f.path.is_empty() {
                    continue;
                }
                let opts = read_layer_options(ctx, layer);
                let world = outer * ctx.world_matrix(layer);
                let custom_props = eval_custom_props(ctx, layer);
                out.blend_layers.push(BlenderSceneLayer {
                    layer_id: layer.id.0,
                    name: layer.name.clone(),
                    blend_path: f.path.clone(),
                    world_matrix_ec: world.0,
                    time_sec: ctx.source_time(layer).seconds(),
                    scene_name: opts.scene_name,
                    collection: opts.collection,
                    transform_mode: opts.transform_mode,
                    transform_target: opts.transform_target,
                    control_object: opts.control_object,
                    custom_props,
                });
            }
            LayerSource::Camera | LayerSource::Light { .. } | LayerSource::Null | LayerSource::Model { .. } | LayerSource::Primitive { .. } => {}
            _ => {
                let Some(buf) = r.layer_buf(ctx, layer) else { continue };
                if buf.img.width == 0 || buf.img.height == 0 {
                    continue;
                }
                let s = buf.scale.max(1e-9);
                let x0 = -buf.offset[0] / s;
                let y0 = -buf.offset[1] / s;
                let x1 = (f64::from(buf.img.width) - buf.offset[0]) / s;
                let y1 = (f64::from(buf.img.height) - buf.offset[1]) / s;
                let mat = ClassicMaterial::of(ctx, layer);
                let world = outer * ctx.world_matrix(layer);
                let image = linear_image(&buf.img, linear);
                let content_hash = hash_image(&image);
                out.ec_cards.push(BlenderEcCard {
                    layer_id: layer.id.0,
                    name: layer.name.clone(),
                    world_matrix_ec: world.0,
                    bounds: [x0, y0, x1, y1],
                    opacity: op,
                    casts_shadows: mat.casts_shadows != 0,
                    shadow_only: mat.casts_shadows == 2,
                    accepts_lights: mat.accepts_lights,
                    accepts_shadows: mat.accepts_shadows != 0,
                    shadow_catcher: mat.accepts_shadows == 2,
                    holdout_only: false,
                    content_hash,
                    image,
                });
            }
        }
    }
}

/// Draw a run of 3D layers through the unified Blender 3D backend.
pub(crate) fn draw_run(r: &Renderer, ctx: &EvalCtx, run: &[&Layer], canvas: &mut Image) {
    let Some(backend) = r.footage.blender_backend() else {
        // No native Blender backend wired (e.g. wasm32): draw non-Blender layers via Advanced 3D fallback.
        let rest: Vec<&Layer> = run.iter().copied().filter(|l| !l.source.is_blender()).collect();
        if !rest.is_empty() {
            super::adv::draw_run(r, ctx, &rest, canvas);
        }
        return;
    };
    let linear = r.pipe.linear || r.pipe.linear_blend;
    let mut collected = Collected { blend_layers: Vec::new(), ec_cards: Vec::new(), special: Vec::new() };
    collect_layers(r, ctx, run, linear, &mut collected, true);
    let parent_ctx = r.collapse3d.map_or(*ctx, |c| c.parent);
    let opts = read_comp_options(&parent_ctx);
    // Fast path & clay-exempt path: when this sub-run has no Blender model layers (e.g. a
    // layer-order 3D sub-run with only EC footage/precomp/shape/text cards), draw directly via
    // EffectCraft's 3D plane compositor sharing the exact same comp camera and 3D transforms.
    if collected.blend_layers.is_empty() {
        let rest: Vec<&Layer> = run.iter().copied().filter(|l| !l.source.is_blender()).collect();
        if !rest.is_empty() {
            super::compose::draw_classic_run(r, ctx, &rest, canvas);
        }
        return;
    }
    if !opts.sync_ec_layers {
        collected.ec_cards.clear();
    }
    let comp: &Comp = parent_ctx.comp;
    let cam = camera_for(r, ctx);
    let (cw, ch) = view_size(r, ctx);
    let camera = camera_to_blender(&cam, cw, ch, opts.unit_scale);
    if let Some(reads) = r.reads {
        for bl in &collected.blend_layers {
            let stamp = crate::reads::FileStamp::native(&bl.blend_path).unwrap_or(crate::reads::FileStamp::Missing);
            reads.note(crate::reads::ReadFile::new(bl.blend_path.clone(), stamp));
            // Keep unsaved Live Link frames in RAM only: the disk cache validates by the
            // original `.blend` mtime and would otherwise serve stale frames after live edits.
            if backend.live_status(bl.layer_id).connected {
                reads.mark_incomplete();
            }
        }
    }
    let lights = if opts.sync_ec_lights { lights_to_blender(&parent_ctx, opts.unit_scale) } else { Vec::new() };
    let world = if opts.sync_ec_lights { world_to_blender(r, &parent_ctx, linear) } else { None };
    let draft = r.opts.draft || comp.draft_3d;
    let req = BlenderSceneRequest {
        width: canvas.width,
        height: canvas.height,
        comp_width: cw,
        comp_height: ch,
        scale: r.opts.scale,
        unit_scale: opts.unit_scale,
        comp_time: parent_ctx.time.seconds(),
        fps: comp.frame_rate.as_f64(),
        draft,
        engine: opts.engine,
        samples: if draft { opts.samples.min(4) } else { opts.samples },
        ambient_occlusion: opts.ambient_occlusion,
        ao_distance: opts.ao_distance,
        clay_mode: opts.clay_mode,
        camera,
        blend_layers: collected.blend_layers,
        ec_cards: collected.ec_cards,
        lights,
        world,
    };
    if let Some(mut img) = backend.render_scene(&req)
        && img.width == canvas.width
        && img.height == canvas.height
    {
        if !linear {
            encode(&mut img);
        }
        canvas.data.par_iter_mut().zip(img.data.par_iter()).for_each(|(d, s)| {
            let k = 1.0 - s[3];
            *d = [s[0] + d[0] * k, s[1] + d[1] * k, s[2] + d[2] * k, s[3] + d[3] * k];
        });
    } else {
        // Backend returned None (Blender unavailable or error): fall back to non-Blender Advanced 3D layers.
        let rest: Vec<&Layer> = run.iter().copied().filter(|l| !l.source.is_blender()).collect();
        if !rest.is_empty() {
            super::adv::draw_run(r, ctx, &rest, canvas);
        }
    }
    for idx in collected.special {
        let l = run[idx];
        if l.source.is_blender() {
            continue;
        }
        if let Some((iso, _)) = render_layers(r, ctx, &[l], (canvas.width, canvas.height)) {
            r.composite_iso_with(ctx, l, iso, canvas, 1.0, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::three_d::camera::default_camera;
    use effectcraft_project::Comp;
    use effectcraft_time::FrameRate;

    #[test]
    fn coordinate_and_camera_mapping_match_blender_conventions() {
        let p = ec_pos_to_blender(vec3(100.0, -200.0, 300.0), 0.01);
        assert!((p[0] - 1.0).abs() < 1e-9);
        assert!((p[1] - 3.0).abs() < 1e-9);
        assert!((p[2] - 2.0).abs() < 1e-9);

        let comp = Comp::new(1920, 1080, FrameRate::FPS_24, effectcraft_time::Tick::from_seconds_f64(1.0));
        let cam = default_camera(comp.width as f64, comp.height as f64);
        let bl = camera_to_blender(&cam, 1920.0, 1080.0, 0.01);
        // Camera looks down Blender +Y (so local +Z axis is -Y).
        assert!((bl.matrix_world[0][2]).abs() < 1e-9);
        assert!((bl.matrix_world[1][2] + 1.0).abs() < 1e-9);
        assert!((bl.matrix_world[2][2]).abs() < 1e-9);
        // Comp center projects to zero offset in front of camera.
        let center_bl = ec_pos_to_blender(vec3(960.0, 540.0, 0.0), 0.01);
        assert!((center_bl[0] - bl.matrix_world[0][3]).abs() < 1e-9);
        assert!((center_bl[2] - bl.matrix_world[2][3]).abs() < 1e-9);
        assert!(center_bl[1] > bl.matrix_world[1][3]);
        // Matrix transform maps translation identically.
        let m = ec_matrix_to_blender(Mat4::translate(vec3(960.0, 540.0, -100.0)), 0.01);
        assert!((m[0][3] - 9.6).abs() < 1e-9);
        assert!((m[1][3] + 1.0).abs() < 1e-9);
        assert!((m[2][3] + 5.4).abs() < 1e-9);
    }

    #[test]
    fn transform_object_roundtrip_and_decompose_preserve_pose() {
        let comp_w = 1920.0;
        let comp_h = 1080.0;
        let s = 0.01;
        // Default layer at comp center maps to Blender origin (0, 0, 0).
        let center_ec = Mat4::translate(vec3(comp_w * 0.5, comp_h * 0.5, 0.0));
        let mut center_bl = ec_matrix_to_blender(center_ec, s);
        let shift = ec_pos_to_blender(vec3(comp_w * 0.5, comp_h * 0.5, 0.0), s);
        for i in 0..3 {
            center_bl[i][3] -= shift[i];
        }
        assert!(center_bl[0][3].abs() < 1e-9 && center_bl[1][3].abs() < 1e-9 && center_bl[2][3].abs() < 1e-9);
        let back_center = blender_matrix_to_ec(center_bl, comp_w, comp_h, s);
        for r in 0..4 {
            for c in 0..4 {
                assert!((back_center.0[r][c] - center_ec.0[r][c]).abs() < 1e-6);
            }
        }

        // Arbitrary translation, orientation and non-uniform scale round-trip accurately.
        let orig = Mat4::layer_3d(vec3(0.0, 0.0, 0.0), vec3(1120.0, 410.0, -240.0), vec3(135.0, 80.0, 120.0), vec3(18.0, -32.0, 41.0), vec3(0.0, 0.0, 0.0));
        let mut m_bl = ec_matrix_to_blender(orig, s);
        for i in 0..3 {
            m_bl[i][3] -= shift[i];
        }
        let roundtrip = blender_matrix_to_ec(m_bl, comp_w, comp_h, s);
        let (pos, orient, scale) = decompose_ec_transform(roundtrip);
        let rebuilt = Mat4::layer_3d(vec3(0.0, 0.0, 0.0), pos.into(), scale.into(), orient.into(), vec3(0.0, 0.0, 0.0));
        for r in 0..4 {
            for c in 0..4 {
                assert!((rebuilt.0[r][c] - orig.0[r][c]).abs() < 1e-5, "mismatch at ({r},{c}): got {}, expected {}", rebuilt.0[r][c], orig.0[r][c]);
            }
        }
    }

    #[test]
    fn basis_from_frame_preserves_area_light_roll() {
        let m = basis_from_frame([0.0, 0.0, 0.0], vec3(0.0, 1.0, 0.0), vec3(-1.0, 0.0, 0.0), vec3(0.0, 0.0, 1.0));
        // Rolled 90° around EC +Z: EC right is EC +Y -> Blender -Z.
        assert!((m[0][0]).abs() < 1e-9);
        assert!((m[1][0]).abs() < 1e-9);
        assert!((m[2][0] + 1.0).abs() < 1e-9);
        // Emission direction EC +Z -> Blender +Y, so Blender local +Z is -Y.
        assert!((m[1][2] + 1.0).abs() < 1e-9);
    }

    #[test]
    fn live_link_render_marks_reads_incomplete_while_offline_stays_complete() {
        use effectcraft_project::{Footage, FootageKind, ItemKind, Project, build};
        use effectcraft_time::{FrameRate, Tick};

        struct MockBackend {
            connected: bool,
        }
        impl BlenderBackend for MockBackend {
            fn render_scene(&self, req: &BlenderSceneRequest) -> Option<Image> {
                Some(Image::new(req.width, req.height))
            }
            fn live_status(&self, _layer_id: u64) -> BlenderLiveStatus {
                BlenderLiveStatus { connected: self.connected, launching: false, revision: u64::from(self.connected), endpoint: String::new() }
            }
        }
        struct MockFootage {
            backend: MockBackend,
        }
        impl crate::FootageSource for MockFootage {
            fn frame(&self, _item: effectcraft_project::ItemId, _footage: &Footage, _t: Tick) -> Option<Arc<Image>> {
                None
            }
            fn blender_backend(&self) -> Option<&dyn BlenderBackend> {
                Some(&self.backend)
            }
        }

        let blend_path = "/tmp/nonexistent_ec_live_test.blend";
        let mut p = Project::default();
        let foot_id = p.add_item(
            "scene.blend",
            effectcraft_color::Label::None,
            None,
            ItemKind::Footage(Footage { path: blend_path.into(), kind: FootageKind::Blender, width: 64, height: 64, ..Default::default() }),
        );
        let comp_val = Comp::new(64, 64, FrameRate::FPS_24, Tick::from_seconds_f64(1.0));
        let layer = build::layer(&mut p, &comp_val, "Blender", LayerSource::Blender { item: foot_id }, (64, 64), None);
        let comp_id = p.add_item("Comp", effectcraft_color::Label::None, None, ItemKind::Comp(Arc::new(comp_val)));
        p.comp_mut(comp_id).unwrap().layers.push(layer);

        let comp = p.comp(comp_id).unwrap();
        let layer_ref = &comp.layers[0];
        let ctx = EvalCtx::new(&p, comp_id, comp, Tick::ZERO);

        // Offline: file is noted and read log stays complete so disk caching works.
        let offline_src = MockFootage { backend: MockBackend { connected: false } };
        let offline_log = crate::reads::ReadLog::new();
        let mut r_off = Renderer::new(&p, &offline_src, crate::RenderOpts::default());
        r_off.reads = Some(&offline_log);
        let mut canvas = Image::new(64, 64);
        draw_run(&r_off, &ctx, &[layer_ref], &mut canvas);
        let off_files = offline_log.into_files();
        assert!(off_files.get(blend_path).is_some(), "offline render records .blend path");
        assert!(off_files.is_complete(), "offline render keeps reads complete for disk cache");

        // Live Link connected: file is noted, read log is marked incomplete to skip disk cache.
        let live_src = MockFootage { backend: MockBackend { connected: true } };
        let live_log = crate::reads::ReadLog::new();
        let mut r_live = Renderer::new(&p, &live_src, crate::RenderOpts::default());
        r_live.reads = Some(&live_log);
        let mut canvas_live = Image::new(64, 64);
        draw_run(&r_live, &ctx, &[layer_ref], &mut canvas_live);
        let live_files = live_log.into_files();
        assert!(live_files.get(blend_path).is_some(), "live render records .blend path");
        assert!(!live_files.is_complete(), "live render marks reads incomplete so disk cache skips it");
    }

    #[test]
    fn comp_options_read_from_pinned_settings_layer_and_groups_dispatch() {
        use effectcraft_keyframe::Value as KV;
        use effectcraft_project::{Footage, FootageKind, ItemKind, Project, build};
        use effectcraft_time::{FrameRate, Tick};
        use std::sync::Mutex;

        struct RecordingBackend {
            calls: Mutex<Vec<(Vec<String>, u32, bool, f64)>>,
        }
        impl BlenderBackend for RecordingBackend {
            fn render_scene(&self, req: &BlenderSceneRequest) -> Option<Image> {
                let names = req.blend_layers.iter().map(|l| l.name.clone()).collect();
                self.calls.lock().unwrap().push((names, req.samples, req.clay_mode, req.unit_scale));
                Some(Image::new(req.width, req.height))
            }
        }
        struct MockFootage {
            backend: RecordingBackend,
        }
        impl crate::FootageSource for MockFootage {
            fn frame(&self, _item: effectcraft_project::ItemId, _footage: &Footage, _t: Tick) -> Option<Arc<Image>> {
                None
            }
            fn blender_backend(&self) -> Option<&dyn BlenderBackend> {
                Some(&self.backend)
            }
        }

        let mut p = Project::default();
        let foot_id = p.add_item(
            "a.blend",
            effectcraft_color::Label::None,
            None,
            ItemKind::Footage(Footage { path: "/tmp/ec_group_test.blend".into(), kind: FootageKind::Blender, width: 64, height: 64, ..Default::default() }),
        );
        let mut comp_val = Comp::new(64, 64, FrameRate::FPS_24, Tick::from_seconds_f64(1.0));
        comp_val.renderer = CompRenderer::Blender3D;

        let mut settings = build::layer(&mut p, &comp_val, "Blender Settings", LayerSource::BlenderSettings, (64, 64), None);
        if let Some(pr) = settings.props.prop_mut("blenderOptions/samples") {
            pr.value = KV::Scalar(7.0);
        }
        if let Some(pr) = settings.props.prop_mut("blenderOptions/clayMode") {
            pr.value = KV::Bool(true);
        }
        if let Some(pr) = settings.props.prop_mut("blenderOptions/unitScale") {
            pr.value = KV::Scalar(0.025);
        }
        let mut grp = build::layer(&mut p, &comp_val, "LO", LayerSource::Null, (64, 64), None);
        grp.group_folder = true;
        grp.group_layer_order_3d = true;
        let grp_id = grp.id;

        let mut bl1 = build::layer(&mut p, &comp_val, "BL1", LayerSource::Blender { item: foot_id }, (64, 64), None);
        bl1.group_id = Some(grp_id);
        let mut bl2 = build::layer(&mut p, &comp_val, "BL2", LayerSource::Blender { item: foot_id }, (64, 64), None);
        bl2.group_id = Some(grp_id);

        let mut cl_grp = build::layer(&mut p, &comp_val, "CL", LayerSource::Null, (64, 64), None);
        cl_grp.group_folder = true;
        cl_grp.group_renderer = Some(CompRenderer::Classic3D);
        let cl_grp_id = cl_grp.id;

        let mut bl3 = build::layer(&mut p, &comp_val, "BL3_Classic", LayerSource::Blender { item: foot_id }, (64, 64), None);
        bl3.group_id = Some(cl_grp_id);

        let comp_id = p.add_item("Comp", effectcraft_color::Label::None, None, ItemKind::Comp(Arc::new(comp_val)));
        let c = p.comp_mut(comp_id).unwrap();
        c.layers.push(settings);
        c.layers.push(grp);
        c.layers.push(bl1);
        c.layers.push(bl2);
        c.layers.push(cl_grp);
        c.layers.push(bl3);

        let comp = p.comp(comp_id).unwrap();
        let ctx = EvalCtx::new(&p, comp_id, comp, Tick::ZERO);
        let opts = read_comp_options(&ctx);
        assert_eq!(opts.samples, 7);
        assert!(opts.clay_mode);
        assert!((opts.unit_scale - 0.025).abs() < 1e-9);

        let src = MockFootage { backend: RecordingBackend { calls: Mutex::new(Vec::new()) } };
        let r = Renderer::new(&p, &src, crate::RenderOpts::default());
        let mut canvas = Image::new(64, 64);
        // Bottom-to-top order: BL3 (Classic3D override), BL2, BL1 (both in layer-order 3D group).
        let run = vec![&comp.layers[5], &comp.layers[3], &comp.layers[2]];
        super::super::compose::draw_run(&r, &ctx, &run, &mut canvas);

        let calls = src.backend.calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "expected 2 separate Blender calls (BL2 then BL1), skipping Classic3D group BL3; got {calls:?}");
        assert_eq!(calls[0].0, vec!["BL2".to_string()]);
        assert_eq!(calls[1].0, vec!["BL1".to_string()]);
        assert_eq!(calls[0].1, 7);
        assert!(calls[0].2);
        assert!((calls[0].3 - 0.025).abs() < 1e-9);
    }
}
