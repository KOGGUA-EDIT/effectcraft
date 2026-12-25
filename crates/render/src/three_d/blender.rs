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
    /// `"SUN"`, `"POINT"`, or `"SPOT"`.
    pub kind: String,
    pub matrix_world: [[f64; 4]; 4],
    pub color: [f64; 3],
    pub energy: f64,
    pub spot_size_rad: f64,
    pub spot_blend: f64,
    pub casts_shadows: bool,
    pub shadow_radius: f64,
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
    pub accepts_lights: bool,
    pub accepts_shadows: bool,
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
    pub camera: BlenderCamera,
    pub blend_layers: Vec<BlenderSceneLayer>,
    pub ec_cards: Vec<BlenderEcCard>,
    pub lights: Vec<BlenderLight>,
}

/// Host-provided native Blender rendering backend (returns `None` if unavailable or failed).
pub trait BlenderBackend: Send + Sync {
    fn render_scene(&self, req: &BlenderSceneRequest) -> Option<Image>;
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

fn lights_to_blender(ctx: &EvalCtx, unit_scale: f64) -> Vec<BlenderLight> {
    if ctx.comp.draft_3d {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, l) in lights_at(ctx).into_iter().enumerate() {
        let (kind, energy_scale) = match l.kind {
            LightKind::Parallel => ("SUN", 3.5),
            LightKind::Point => {
                let d = 750.0 * unit_scale;
                ("POINT", 4.0 * std::f64::consts::PI * d * d)
            }
            LightKind::Spot => {
                let d = 750.0 * unit_scale;
                ("SPOT", 4.0 * std::f64::consts::PI * d * d)
            }
            LightKind::Ambient | LightKind::Environment => continue,
        };
        let raw = [f64::from(l.color[0]).max(0.0), f64::from(l.color[1]).max(0.0), f64::from(l.color[2]).max(0.0)];
        let peak = raw[0].max(raw[1]).max(raw[2]);
        if peak <= 1e-6 {
            continue;
        }
        let color = raw.map(|c| c / peak);
        let pos = ec_pos_to_blender(l.pos, unit_scale);
        let dir = ec_vec_to_blender(l.dir);
        out.push(BlenderLight {
            name: format!("EC_Light_{idx}"),
            kind: kind.to_string(),
            matrix_world: basis_from_neg_z(pos, dir),
            color,
            energy: peak * energy_scale,
            spot_size_rad: (l.cone_half * 2.0).clamp(0.01, std::f64::consts::PI),
            spot_blend: l.feather.clamp(0.0, 1.0),
            casts_shadows: l.casts_shadows,
            shadow_radius: (l.shadow_diffusion * unit_scale).max(0.02),
        });
    }
    out
}

/// Whether the enclosing composition strictly selects the unified Blender 3D renderer.
pub(crate) fn active(r: &Renderer, ctx: &EvalCtx) -> bool {
    let top_comp = r.collapse3d.map_or(ctx.comp, |c| c.parent.comp);
    top_comp.renderer == CompRenderer::Blender3D
}

/// Layers requiring EffectCraft's 2D compositing pass after the 3D scene renders.
fn needs_2d_composite(ctx: &EvalCtx, l: &Layer) -> bool {
    l.blend_mode != BlendMode::Normal || l.preserve_transparency || l.track_matte.is_some_and(|tm| tm.layer != l.id && ctx.comp.layer(tm.layer).is_some())
}

struct Options {
    unit_scale: f64,
    engine: BlenderEngine,
    samples: u32,
    sync_ec_layers: bool,
    sync_ec_lights: bool,
    ambient_occlusion: bool,
    ao_distance: f64,
    scene_name: String,
    collection: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            unit_scale: 0.01,
            engine: BlenderEngine::Eevee,
            samples: 16,
            sync_ec_layers: true,
            sync_ec_lights: true,
            ambient_occlusion: true,
            ao_distance: 1.5,
            scene_name: String::new(),
            collection: String::new(),
        }
    }
}

fn read_options(ctx: &EvalCtx, layer: &Layer) -> Options {
    let mut o = Options::default();
    let Some(g) = layer.props.sub("blenderOptions") else { return o };
    o.unit_scale = ctx.f(layer, g, "unitScale", o.unit_scale).clamp(1e-6, 1000.0);
    o.engine = match ctx.e(layer, g, "renderEngine") {
        1 => BlenderEngine::Cycles,
        _ => BlenderEngine::Eevee,
    };
    o.samples = ctx.f(layer, g, "samples", f64::from(o.samples)).round().clamp(1.0, 4096.0) as u32;
    o.sync_ec_layers = ctx.b(layer, g, "syncEcLayers");
    o.sync_ec_lights = ctx.b(layer, g, "syncEcLights");
    if let Some(p) = g.prop("ambientOcclusion") {
        o.ambient_occlusion = ctx.value(layer, p).as_bool();
    }
    o.ao_distance = ctx.f(layer, g, "aoDistance", o.ao_distance).clamp(0.05, 20.0);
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
    o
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
    first_opts: Option<Options>,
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
                            && l.has_video()
                            && !l.switches.adjustment
                            && (!any_solo || l.switches.solo)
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
                let opts = read_options(ctx, layer);
                let world = outer * ctx.world_matrix(layer);
                let scene_name = opts.scene_name.clone();
                let collection = opts.collection.clone();
                if out.first_opts.is_none() {
                    out.first_opts = Some(opts);
                }
                out.blend_layers.push(BlenderSceneLayer {
                    layer_id: layer.id.0,
                    name: layer.name.clone(),
                    blend_path: f.path.clone(),
                    world_matrix_ec: world.0,
                    time_sec: ctx.source_time(layer).seconds(),
                    scene_name,
                    collection,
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
                    accepts_lights: mat.accepts_lights,
                    accepts_shadows: mat.accepts_shadows != 0,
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
    let mut collected = Collected { blend_layers: Vec::new(), ec_cards: Vec::new(), first_opts: None, special: Vec::new() };
    collect_layers(r, ctx, run, linear, &mut collected, true);
    let opts = collected.first_opts.unwrap_or_default();
    if !opts.sync_ec_layers {
        collected.ec_cards.clear();
    }
    let parent_ctx = r.collapse3d.map_or(*ctx, |c| c.parent);
    let comp: &Comp = parent_ctx.comp;
    let cam = camera_for(r, ctx);
    let (cw, ch) = view_size(r, ctx);
    let camera = camera_to_blender(&cam, cw, ch, opts.unit_scale);
    let lights = if opts.sync_ec_lights { lights_to_blender(&parent_ctx, opts.unit_scale) } else { Vec::new() };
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
        camera,
        blend_layers: collected.blend_layers,
        ec_cards: collected.ec_cards,
        lights,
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
}
