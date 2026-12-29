//! Advanced 3D: model layers (File ▸ Import of glTF/OBJ/STL/FBX, Layer ▸ New ▸ 3D primitives), the
//! comp renderer switch, Layer ▸ Environment Layer, Geometry Options for extruded text and
//! shapes, and Layer ▸ Material commands.

use effectcraft_keyframe::Value as KV;
use effectcraft_project::build::{self, Ids};
use effectcraft_project::{FootageKind, ItemId, ItemKind, Layer, LayerSource, Node, PrimitiveKind, PropGroup, Renderer};
use effectcraft_time::Tick;
use serde_json::{Value, json};

use super::layer::{color_p, index_p, insert_layer, insert_layer_at, place, position_p};
use super::{CommandSpec, b_p, bad, comp_id, f_p, has_comp, has_layers, item_p, layer_mut, layer_p, layers_p, str_p};
use crate::{EngineError, Result, Session, cmd};

/// Add Geometry Options (Bevel Style, Bevel Depth, Hole Bevel Depth, Extrusion Depth) to a text
/// or shape layer that has none.
pub(crate) fn add_geometry_options(next_id: &mut u64, l: &mut Layer) {
    if !matches!(l.source, LayerSource::Text | LayerSource::Shape) || l.props.sub("geometryOptions").is_some() {
        return;
    }
    let g = build::extrusion_geometry_options(&mut Ids(next_id));
    // After Transform, like After Effects.
    let at = l.props.children.iter().position(|c| c.match_id() == "transform").map_or(l.props.children.len(), |i| i + 1);
    l.props.children.insert(at, g.into());
}

/// Advanced 3D comps: give every text and shape layer Geometry Options.
pub(crate) fn sync_geometry_options(proj: &mut effectcraft_project::Project, cid: ItemId) {
    if proj.comp(cid).is_none_or(|c| c.renderer != Renderer::Advanced3D) {
        return;
    }
    let mut next = proj.next_id;
    if let Some(c) = proj.comp_mut(cid) {
        for l in &mut c.layers {
            add_geometry_options(&mut next, l);
        }
    }
    proj.next_id = next;
}

fn renderer_p(p: &Value, cmd: &str) -> Result<Renderer> {
    let v = str_p(p, "renderer").or_else(|| str_p(p, "value")).ok_or_else(|| bad(cmd, "missing `renderer` (classic3d|advanced3d|blender3d)"))?;
    match v.to_ascii_lowercase().replace([' ', '_', '-'], "").as_str() {
        "advanced3d" | "advanced" => Ok(Renderer::Advanced3D),
        "classic3d" | "classic" => Ok(Renderer::Classic3D),
        "blender3d" | "blender" => Ok(Renderer::Blender3D),
        _ => Err(bad(cmd, format!("renderer: classic3d|advanced3d|blender3d, not `{v}`"))),
    }
}

fn comp_renderer(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    if p.get("renderer").is_none() && p.get("value").is_none() {
        let r = s.project.comp(cid).ok_or(EngineError::NoComp)?.renderer;
        return Ok(json!({"renderer": renderer_id(r)}));
    }
    let r = renderer_p(p, "comp.renderer")?;
    s.edit("Change Renderer", None, |proj, _| {
        proj.comp_mut(cid).ok_or(EngineError::NoComp)?.renderer = r;
        sync_geometry_options(proj, cid);
        sync_comp_blender_settings_layer(proj, cid);
        Ok(())
    })?;
    if r == Renderer::Classic3D && s.project.comp(cid).is_some_and(|c| c.layers.iter().any(|l| l.source.is_model())) {
        s.toast("Classic 3D doesn't draw 3D model layers: they show with the Advanced 3D renderer");
    }
    if r == Renderer::Classic3D {
        let env = |l: &Layer| matches!(l.source, LayerSource::Light { kind: effectcraft_project::LightKind::Environment });
        if s.project.comp(cid).is_some_and(|c| c.layers.iter().any(env)) {
            s.toast("Classic 3D doesn't light Environment light layers: they light with the Advanced 3D renderer");
        }
    }
    if r != Renderer::Blender3D && s.project.comp(cid).is_some_and(|c| c.layers.iter().any(|l| l.source.is_blender())) {
        s.toast("Classic 3D and Advanced 3D don't render Blender scene layers: they show with the Blender 3D renderer");
    }
    Ok(json!({"renderer": renderer_id(r)}))
}

fn renderer_id(r: Renderer) -> &'static str {
    match r {
        Renderer::Advanced3D => "advanced3d",
        Renderer::Classic3D => "classic3d",
        Renderer::Blender3D => "blender3d",
    }
}

/// Adding a Blender scene layer switches the comp to the unified Blender 3D renderer.
pub(crate) fn use_blender_3d(proj: &mut effectcraft_project::Project, cid: ItemId) -> Result<bool> {
    let c = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
    let switched = c.renderer != Renderer::Blender3D;
    c.renderer = Renderer::Blender3D;
    sync_comp_blender_settings_layer(proj, cid);
    Ok(switched)
}

/// Only the Advanced 3D renderer draws model and primitive layers, so adding one switches a
/// Classic 3D comp to it, like After Effects (inside the adding edit: one undo step). Whether
/// the renderer changed.
pub(crate) fn use_advanced_3d(proj: &mut effectcraft_project::Project, cid: ItemId) -> Result<bool> {
    let c = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
    if c.renderer != Renderer::Classic3D {
        return Ok(false);
    }
    c.renderer = Renderer::Advanced3D;
    sync_geometry_options(proj, cid);
    Ok(true)
}

/// Tell the user when [`use_advanced_3d`] changed the comp's renderer.
pub(crate) fn report_switch(s: &mut Session, cid: ItemId, switched: bool, why: &str) {
    if switched {
        let name = s.project.item(cid).map_or("the composition", |i| i.name.as_str()).to_string();
        s.toast(format!("\"{name}\" now uses the Advanced 3D renderer, {why}"));
    }
}

// model layers

/// Set a property's value at comp time `t` (adds a key when it is animated).
fn set_at(l: &mut Layer, path: &str, t: Tick, v: KV) -> bool {
    let lt = l.layer_time(t);
    match l.props.prop_mut(path) {
        Some(pr) => {
            pr.set_value_at(lt, v);
            true
        }
        None => false,
    }
}

/// New 3D model layer from a model footage item (`item`) or a file (`path`, imported first).
pub(crate) fn new_model(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let item = match (item_p(s, p, "item")?, str_p(p, "path")) {
        (Some(item), _) => item,
        (None, Some(path)) => {
            let r = s.execute("file.import", json!({"paths": [path]}))?;
            let id = r.get("items").and_then(|a| a.get(0)).and_then(Value::as_u64);
            let err = r.get("errors").and_then(|e| e.get(0)).and_then(Value::as_str).unwrap_or("import failed").to_string();
            ItemId(id.ok_or_else(|| bad("layer.newModel", err))?)
        }
        _ => *s.state.project_selection.first().ok_or_else(|| bad("layer.newModel", "missing `item` or `path`"))?,
    };
    let it = s.project.item(item).ok_or_else(|| bad("layer.newModel", "no such item"))?.clone();
    let ItemKind::Footage(f) = &it.kind else { return Err(bad("layer.newModel", format!("`{}` is not a 3D model", it.name))) };
    if f.kind != FootageKind::Model {
        return Err(bad("layer.newModel", format!("`{}` is not a 3D model", it.name)));
    }
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();
    // Fit the model to half the comp height, and list its animation clips.
    let model = s.footage.model(item, f);
    let (scale, clips) = match &model {
        Some(m) => {
            let ext = m.bounds().map_or(1.0, |(lo, hi)| (0..3).map(|k| hi[k] - lo[k]).fold(0.0f64, f64::max));
            let scale = if ext > 1e-9 { comp.height as f64 * 0.5 / ext } else { 100.0 };
            let clips = m.animations.iter().enumerate().map(|(i, a)| if a.name.is_empty() { format!("Animation {}", i + 1) } else { a.name.clone() }).collect();
            (scale, clips)
        }
        None => (100.0, vec![]),
    };
    let name = str_p(p, "name").unwrap_or(&it.name).to_string();
    let fr = comp.frame_rate;
    let start = fr.snap_nearest(f_p(p, "time").map(Tick::from_seconds_f64).unwrap_or(Tick::ZERO));
    let index = index_p(p, "layer.newModel")?;
    let position = position_p(p, "layer.newModel")?;
    let (id, switched) = s.edit("New 3D Model Layer", None, |proj, st| {
        let mut l = build::layer(proj, &comp, &name, LayerSource::Model { item }, (comp.width, comp.height), None);
        let g = build::model_geometry_options(&mut Ids(&mut proj.next_id), scale, &clips);
        if let Some(slot) = l.props.children.iter_mut().find(|c| c.match_id() == "geometryOptions") {
            *slot = g.into();
        }
        l.start_time = start;
        l.in_point = start;
        l.out_point = comp.duration.max(start + fr.frame_duration());
        place(&mut l, position);
        let id = insert_layer_at(proj, st, cid, l, index)?;
        Ok((id, use_advanced_3d(proj, cid)?))
    })?;
    report_switch(s, cid, switched, "which draws 3D models");
    Ok(json!({"layer": id.0, "item": item.0, "advanced3d": true}))
}

fn kind_p(p: &Value, cmd: &str) -> Result<PrimitiveKind> {
    let k = str_p(p, "kind").or_else(|| str_p(p, "type")).ok_or_else(|| bad(cmd, "missing `kind` (cube|sphere|plane|torus|cone|cylinder)"))?;
    PrimitiveKind::parse(k).ok_or_else(|| bad(cmd, format!("kind: cube|sphere|plane|torus|cone|cylinder, not `{k}`")))
}

/// The Material Options parameters [`apply_material`] reads. Which ones a layer has depends on
/// its kind (see [`material_mismatch`]).
const MATERIAL_PARAMS: [&str; 14] = [
    "castsShadows",
    "acceptsShadows",
    "acceptsLights",
    "appearsInReflections",
    "baseColor",
    "metallic",
    "roughness",
    "emissive",
    "lightTransmission",
    "ambient",
    "diffuse",
    "specularIntensity",
    "specularShininess",
    "metal",
];

/// Parse Material Options parameters onto a layer at comp time `t`. The parameters the layer
/// had a property for.
fn apply_material(l: &mut Layer, p: &Value, t: Tick, cmd: &str) -> Result<Vec<&'static str>> {
    let mut set = Vec::new();
    let tri = |v: &Value| -> Option<u32> {
        match v {
            Value::Bool(b) => Some(*b as u32),
            Value::Number(x) => x.as_u64().map(|x| x.min(2) as u32),
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "off" | "false" => Some(0),
                "on" | "true" => Some(1),
                "only" => Some(2),
                _ => None,
            },
            _ => None,
        }
    };
    let mut put = |l: &mut Layer, k: &'static str, v: KV| {
        if set_at(l, &format!("materialOptions/{k}"), t, v) {
            set.push(k);
        }
    };
    for k in ["castsShadows", "acceptsShadows"] {
        if let Some(v) = p.get(k) {
            let e = tri(v).ok_or_else(|| bad(cmd, format!("{k}: off|on|only")))?;
            put(l, k, KV::Enum(e));
        }
    }
    // A value of the wrong type is an error, not a parameter left out.
    for k in ["acceptsLights", "appearsInReflections"] {
        if p.get(k).is_some() {
            let v = b_p(p, k).ok_or_else(|| bad(cmd, format!("{k}: true|false")))?;
            put(l, k, KV::Bool(v));
        }
    }
    for k in ["lightTransmission", "ambient", "diffuse", "specularIntensity", "specularShininess", "metal", "metallic", "roughness"] {
        if p.get(k).is_some() {
            let v = f_p(p, k).ok_or_else(|| bad(cmd, format!("{k}: a number")))?;
            put(l, k, KV::Scalar(v));
        }
    }
    for k in ["baseColor", "emissive"] {
        if p.get(k).is_some() {
            let c = color_p(p, k).ok_or_else(|| bad(cmd, format!("{k}: \"#rrggbb\" or [r, g, b]")))?;
            put(l, k, KV::Color([c[0] as f64, c[1] as f64, c[2] as f64, 1.0]));
        }
    }
    Ok(set)
}

/// The error for Material Options parameters `missing` that none of the layers has: what the
/// first layer has instead, and which layers the missing ones belong to.
fn material_mismatch(l: Option<&Layer>, missing: &[&str]) -> EngineError {
    let names = missing.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ");
    let Some(l) = l else { return bad("material.set", format!("no layer has {names}")) };
    let Some(g) = l.props.sub("materialOptions") else { return bad("material.set", format!("`{}` has no Material Options, so it has no {names}", l.name)) };
    let has: Vec<&str> = g.children.iter().map(|c| c.match_id()).collect();
    let why = if matches!(l.source, LayerSource::Model { .. }) { ": a 3D model layer keeps its model file's materials" } else { "" };
    bad(
        "material.set",
        format!(
            "`{}` has no {names}{why}. Its Material Options: {}. baseColor, metallic, roughness and emissive are for 3D primitive layers; lightTransmission, ambient, diffuse, specularIntensity, specularShininess and metal for footage, solid, text, shape and precomp layers",
            l.name,
            has.join(", ")
        ),
    )
}

fn new_primitive(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let kind = kind_p(p, "layer.newPrimitive")?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();
    let name = str_p(p, "name").map(str::to_string).unwrap_or_else(|| kind.label().to_string());
    let t = super::time_p(s, p, Some(&comp))?;
    let (id, switched) = s.edit(&format!("New {}", kind.label()), None, |proj, st| {
        let mut l = build::layer(proj, &comp, &name, LayerSource::Primitive { kind }, (comp.width, comp.height), None);
        for k in ["width", "height", "depth", "radius", "tubeRadius", "segments", "rings"] {
            if let Some(v) = f_p(p, k) {
                set_at(&mut l, &format!("geometryOptions/{k}"), t, KV::Scalar(v.max(0.0)));
            }
        }
        if let Some(pos) = p.get("position").and_then(Value::as_array) {
            let g = |i: usize| pos.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            set_at(&mut l, "transform/position", t, KV::Vec3([g(0), g(1), g(2)]));
        }
        apply_material(&mut l, p, t, "layer.newPrimitive")?;
        let id = insert_layer(proj, st, cid, l)?;
        Ok((id, use_advanced_3d(proj, cid)?))
    })?;
    report_switch(s, cid, switched, "which draws 3D models");
    Ok(json!({"layer": id.0, "kind": kind.label(), "advanced3d": true}))
}

// environment layer

fn environment(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, ids) = layers_p(s, p)?;
    if ids.is_empty() {
        return Err(bad("layer.environment", "select a footage or composition layer"));
    }
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    for id in &ids {
        let l = comp.layer(*id).ok_or(EngineError::NoComp)?;
        if !l.source.is_av() || l.source.is_model() {
            return Err(bad("layer.environment", format!("`{}` can't be an environment layer (use a footage, comp or solid layer)", l.name)));
        }
    }
    let on = b_p(p, "on").unwrap_or_else(|| !comp.layer(ids[0]).is_some_and(|l| l.environment));
    s.edit("Environment Layer", None, |proj, _| {
        for id in &ids {
            let l = layer_mut(proj, cid, *id)?;
            l.environment = on;
            if on {
                l.switches.three_d = true;
            }
        }
        Ok(())
    })?;
    Ok(json!({"environment": on, "layers": ids.iter().map(|l| l.0).collect::<Vec<_>>()}))
}

// materials

fn material_set(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, ids) = layers_p(s, p)?;
    if ids.is_empty() {
        return Err(bad("material.set", "no `layers` given and no layer selected"));
    }
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();
    let t = super::time_p(s, p, Some(&comp))?;
    if !MATERIAL_PARAMS.iter().any(|k| p.get(*k).is_some()) {
        return Err(bad("material.set", format!("no Material Options parameter given ({})", MATERIAL_PARAMS.join(", "))));
    }
    // A parameter none of the layers has fails the whole command (the edit is dropped), so
    // it is never skipped without a word.
    let n = s.edit("Material Options", None, |proj, _| {
        let mut set = Vec::new();
        for id in &ids {
            set.extend(apply_material(layer_mut(proj, cid, *id)?, p, t, "material.set")?);
        }
        let missing: Vec<&str> = MATERIAL_PARAMS.into_iter().filter(|k| p.get(*k).is_some() && !set.contains(k)).collect();
        if !missing.is_empty() {
            return Err(material_mismatch(ids.first().and_then(|id| proj.comp(cid)?.layer(*id)), &missing));
        }
        Ok(set.len())
    })?;
    Ok(json!({"set": n}))
}

/// Fresh Material Options for a layer.
fn default_material(next: &mut u64, l: &Layer) -> Option<PropGroup> {
    let ids = &mut Ids(next);
    match l.source {
        LayerSource::Primitive { .. } => Some(build::model_material_options(ids, true)),
        LayerSource::Model { .. } => Some(build::model_material_options(ids, false)),
        _ if l.source.is_av() => Some(build::material_options(ids)),
        _ => None,
    }
}

fn replace_material(l: &mut Layer, g: PropGroup) {
    match l.props.children.iter_mut().find(|c| c.match_id() == "materialOptions") {
        Some(slot) => *slot = Node::Group(g),
        None => l.props.children.push(g.into()),
    }
}

fn material_reset(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, ids) = layers_p(s, p)?;
    if ids.is_empty() {
        return Err(bad("material.reset", "no `layers` given and no layer selected"));
    }
    s.edit("Reset Material", None, |proj, _| {
        let mut next = proj.next_id;
        for id in &ids {
            let l = layer_mut(proj, cid, *id)?;
            if let Some(g) = default_material(&mut next, l) {
                replace_material(l, g);
            }
        }
        proj.next_id = next;
        Ok(())
    })?;
    Ok(json!({"layers": ids.iter().map(|l| l.0).collect::<Vec<_>>()}))
}

/// Duplicate and Assign Material: the first layer's Material Options are copied onto the other
/// selected layers of the same kind.
fn material_duplicate(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, ids) = layers_p(s, p)?;
    if ids.len() < 2 {
        return Err(bad("material.duplicateAssign", "select the source layer first, then the layers to assign its material to"));
    }
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    let src = comp
        .layer(ids[0])
        .and_then(|l| l.props.sub("materialOptions"))
        .cloned()
        .ok_or_else(|| bad("material.duplicateAssign", "the first layer has no material"))?;
    let n = s.edit("Duplicate and Assign Material", None, |proj, _| {
        let mut n = 0;
        for id in &ids[1..] {
            let l = layer_mut(proj, cid, *id)?;
            let Some(dst) = l.props.sub("materialOptions") else { continue };
            // Property sets differ (models, primitives, cards): copy the values they share.
            let mut g = dst.clone();
            for c in g.children.iter_mut() {
                if let Node::Prop(d) = c
                    && let Some(sv) = src.get(&d.match_id)
                {
                    d.value = sv.value.clone();
                    d.keys = sv.keys.clone();
                    d.expr = sv.expr.clone();
                }
            }
            replace_material(l, g);
            n += 1;
        }
        Ok(n)
    })?;
    Ok(json!({"assigned": n}))
}

fn material_reveal(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, lid) = layer_p(s, p, "material.revealSource")?;
    let l = s.project.comp(cid).and_then(|c| c.layer(lid)).ok_or(EngineError::NoComp)?;
    let LayerSource::Model { item } = l.source else { return Err(bad("material.revealSource", "the layer's material is its own (not from a model file)")) };
    s.state.project_selection = vec![item];
    Ok(json!({"item": item.0}))
}

fn has_model_or_layers(s: &Session) -> std::result::Result<(), String> {
    has_layers(s)
}

/// New Blender 3D scene layer from a `.blend` footage item (`item`) or file (`path`, imported first).
pub(crate) fn new_blender(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let item = match (item_p(s, p, "item")?, str_p(p, "path")) {
        (Some(item), _) => item,
        (None, Some(path)) => {
            let r = s.execute("file.import", json!({"paths": [path]}))?;
            let id = r.get("items").and_then(|a| a.get(0)).and_then(Value::as_u64);
            let err = r.get("errors").and_then(|e| e.get(0)).and_then(Value::as_str).unwrap_or("import failed").to_string();
            ItemId(id.ok_or_else(|| bad("layer.newBlender", err))?)
        }
        _ => *s.state.project_selection.first().ok_or_else(|| bad("layer.newBlender", "missing `item` or `path`"))?,
    };
    let it = s.project.item(item).ok_or_else(|| bad("layer.newBlender", "no such item"))?.clone();
    let ItemKind::Footage(f) = &it.kind else { return Err(bad("layer.newBlender", format!("`{}` is not a Blender scene", it.name))) };
    if f.kind != FootageKind::Blender {
        return Err(bad("layer.newBlender", format!("`{}` is not a Blender scene (.blend)", it.name)));
    }
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?.clone();
    let name = str_p(p, "name").unwrap_or(&it.name).to_string();
    let fr = comp.frame_rate;
    let start = fr.snap_nearest(f_p(p, "time").map(Tick::from_seconds_f64).unwrap_or(Tick::ZERO));
    let index = index_p(p, "layer.newBlender")?;
    let position = position_p(p, "layer.newBlender")?;
    let (id, switched) = s.edit("New Blender 3D Layer", None, |proj, st| {
        let mut l = build::layer(proj, &comp, &name, LayerSource::Blender { item }, (comp.width, comp.height), None);
        l.start_time = start;
        l.in_point = start;
        l.out_point = comp.duration.max(start + fr.frame_duration());
        place(&mut l, position);
        let id = insert_layer_at(proj, st, cid, l, index)?;
        Ok((id, use_blender_3d(proj, cid)?))
    })?;
    if switched {
        let cname = s.project.item(cid).map_or("the composition", |i| i.name.as_str()).to_string();
        s.toast(format!("\"{cname}\" now uses the Blender 3D renderer"));
    }
    Ok(json!({"layer": id.0, "item": item.0, "blender3d": true}))
}

const GLOBAL_BLENDER_PROPS: &[&str] = &["unitScale", "renderEngine", "samples", "syncEcLayers", "syncEcLights", "ambientOcclusion", "aoDistance", "clayMode"];

/// Ensure comp `cid` has a pinned top `LayerSource::BlenderSettings` layer iff it uses the
/// Blender 3D renderer (directly or via any group override). Migrates legacy global options from
/// the first `LayerSource::Blender` layer and strips global keys from per-model layers.
pub(crate) fn sync_comp_blender_settings_layer(proj: &mut effectcraft_project::Project, cid: ItemId) {
    let Some(comp_snap) = proj.comp(cid).cloned() else { return };
    let needs = comp_snap.uses_blender_3d();
    let mut next = proj.next_id;

    if !needs {
        let Some(c) = proj.comp_mut(cid) else { return };
        c.layers.retain(|l| !l.source.is_blender_settings());
        proj.next_id = next;
        return;
    }

    // Extract legacy global props from the first Blender 3D model layer, if any.
    let mut migrated_props = Vec::new();
    if let Some(first_bl) = comp_snap.layers.iter().find(|l| matches!(l.source, LayerSource::Blender { .. }))
        && let Some(g) = first_bl.props.sub("blenderOptions")
    {
        for child in &g.children {
            if GLOBAL_BLENDER_PROPS.contains(&child.match_id()) {
                migrated_props.push(child.clone());
            }
        }
    }

    let has_settings = comp_snap.layers.iter().any(|l| l.source.is_blender_settings());
    let mut new_settings = if !has_settings {
        let mut s_layer = build::layer(proj, &comp_snap, "Blender Settings", LayerSource::BlenderSettings, (comp_snap.width, comp_snap.height), None);
        s_layer.pinned_top = true;
        if let Some(Node::Group(g)) = s_layer.props.children.iter_mut().find(|n| n.match_id() == "blenderOptions") {
            for mp in migrated_props {
                if let Some(slot) = g.children.iter_mut().find(|c| c.match_id() == mp.match_id()) {
                    *slot = mp;
                } else {
                    g.children.push(mp);
                }
            }
        }
        next = proj.next_id;
        Some(s_layer)
    } else {
        None
    };

    let Some(c) = proj.comp_mut(cid) else { return };
    if let Some(s_layer) = new_settings.take() {
        c.layers.insert(0, s_layer);
    } else {
        let pos = c.layers.iter().position(|l| l.source.is_blender_settings());
        if let Some(pos) = pos
            && pos != 0
        {
            let s_layer = c.layers.remove(pos);
            c.layers.insert(0, s_layer);
        }
    }

    let comp_dur = c.duration;
    // Backfill global props on the settings layer without clobbering existing values.
    if let Some(s_layer) = c.layers.iter_mut().find(|l| l.source.is_blender_settings()) {
        s_layer.pinned_top = true;
        s_layer.start_time = Tick::ZERO;
        s_layer.in_point = Tick::ZERO;
        s_layer.out_point = comp_dur;
        let template = build::blender_render_options(&mut Ids(&mut next));
        match s_layer.props.children.iter_mut().find(|n| n.match_id() == "blenderOptions") {
            Some(Node::Group(g)) => {
                for child in template.children {
                    if !g.children.iter().any(|existing| existing.match_id() == child.match_id()) {
                        g.children.push(child);
                    }
                }
            }
            _ => {
                s_layer.props.children.push(template.into());
            }
        }
    }

    // Strip global keys from per-model Blender layers and backfill per-model keys.
    for l in &mut c.layers {
        if !matches!(l.source, LayerSource::Blender { .. }) {
            continue;
        }
        let template = build::blender_layer_options(&mut Ids(&mut next));
        match l.props.children.iter_mut().find(|n| n.match_id() == "blenderOptions") {
            Some(Node::Group(g)) => {
                g.children.retain(|child| !GLOBAL_BLENDER_PROPS.contains(&child.match_id()));
                for child in template.children {
                    if !g.children.iter().any(|existing| existing.match_id() == child.match_id()) {
                        g.children.push(child);
                    }
                }
            }
            _ => {
                let at = l.props.children.iter().position(|n| n.match_id() == "transform").map_or(l.props.children.len(), |i| i + 1);
                l.props.children.insert(at, template.into());
            }
        }
        if l.props.sub("effects").is_none() {
            let at = l.props.children.iter().position(|n| n.match_id() == "transform").unwrap_or(0);
            l.props.children.insert(at, build::effects(&mut Ids(&mut next)).into());
        }
    }
    proj.next_id = next;
}

/// Ensure every Blender 3D comp in an opened project has its pinned top `Blender Settings` layer
/// and every Blender 3D layer carries all current per-model `blenderOptions` properties without
/// disturbing existing values, keyframes, or UIDs.
pub(crate) fn sync_blender_options(proj: &mut effectcraft_project::Project) {
    let cids: Vec<ItemId> = proj.items.values().filter(|i| matches!(i.kind, ItemKind::Comp(_))).map(|i| i.id).collect();
    for cid in cids {
        sync_comp_blender_settings_layer(proj, cid);
        crate::cmd::layer::groups::sync_comp_group_options(proj, cid);
    }
}

fn blender_layer_target(s: &Session, p: &Value, cmd: &str) -> Result<(ItemId, effectcraft_project::LayerId, String)> {
    let (cid, lid) = layer_p(s, p, cmd)?;
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    let layer = comp.layer(lid).ok_or_else(|| bad(cmd, "no such layer"))?;
    let LayerSource::Blender { item } = layer.source else {
        return Err(bad(cmd, "layer is not a Blender 3D scene layer"));
    };
    let Some(ItemKind::Footage(f)) = s.project.item(item).map(|i| &i.kind) else {
        return Err(bad(cmd, "missing Blender scene footage item"));
    };
    Ok((cid, lid, f.path.clone()))
}

fn blender_open_live(s: &mut Session, p: &Value) -> Result<Value> {
    let (_, lid, path) = blender_layer_target(s, p, "blender.openLive")?;
    let backend = s.footage.blender_backend().ok_or_else(|| bad("blender.openLive", "Blender backend is not available in this build"))?;
    let launched = backend.open_live_gui(lid.0, &path).map_err(|e| bad("blender.openLive", e))?;
    if launched {
        s.toast("Launching Blender Live GUI...");
    } else {
        s.toast("Blender Live GUI is already connected");
    }
    Ok(json!({"layer": lid.0, "launched": launched}))
}

fn v3_param(p: &Value, key: &str, cmd: &str) -> Result<[f64; 3]> {
    let arr = p.get(key).and_then(Value::as_array).ok_or_else(|| bad(cmd, format!("missing `{key}` [x, y, z]")))?;
    if arr.len() < 3 {
        return Err(bad(cmd, format!("`{key}` needs 3 numbers")));
    }
    Ok([
        arr[0].as_f64().ok_or_else(|| bad(cmd, format!("invalid `{key}[0]`")))?,
        arr[1].as_f64().ok_or_else(|| bad(cmd, format!("invalid `{key}[1]`")))?,
        arr[2].as_f64().ok_or_else(|| bad(cmd, format!("invalid `{key}[2]`")))?,
    ])
}

fn blender_apply_live_transform(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, lid, _) = blender_layer_target(s, p, "blender.applyLiveTransform")?;
    let pos = v3_param(p, "position", "blender.applyLiveTransform")?;
    let orient = v3_param(p, "orientation", "blender.applyLiveTransform")?;
    let scale = v3_param(p, "scale", "blender.applyLiveTransform")?;
    let t = s.time();
    s.edit("Sync Blender Transform", None, |proj, _| {
        let l = layer_mut(proj, cid, lid)?;
        set_at(l, "transform/position", t, KV::Vec3(pos));
        set_at(l, "transform/orientation", t, KV::Vec3(orient));
        set_at(l, "transform/scale", t, KV::Vec3(scale));
        set_at(l, "transform/rotationX", t, KV::Scalar(0.0));
        set_at(l, "transform/rotationY", t, KV::Scalar(0.0));
        set_at(l, "transform/rotation", t, KV::Scalar(0.0));
        Ok(())
    })?;
    Ok(json!({"layer": lid.0, "ok": true}))
}

fn blender_sync_custom_props(s: &mut Session, p: &Value) -> Result<Value> {
    use effectcraft_project::ParamUi;
    use effectcraft_render::three_d::blender::BlenderCustomValue;

    let (cid, lid, path) = blender_layer_target(s, p, "blender.syncCustomProps")?;
    let (scene_name, current_ctrl) = {
        let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
        let l = comp.layer(lid).ok_or_else(|| bad("blender.syncCustomProps", "no such layer"))?;
        let g = l.props.sub("blenderOptions");
        let sn = g
            .and_then(|g| g.prop("sceneName"))
            .and_then(|pr| match &pr.value {
                KV::Str(v) => Some(v.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let co = g
            .and_then(|g| g.prop("controlObject"))
            .and_then(|pr| match &pr.value {
                KV::Str(v) => Some(v.clone()),
                _ => None,
            })
            .unwrap_or_default();
        (sn, co)
    };
    let req_ctrl = str_p(p, "controlObject").map(str::to_string).unwrap_or(current_ctrl.clone());
    let backend = s.footage.blender_backend().ok_or_else(|| bad("blender.syncCustomProps", "Blender backend is not available in this build"))?;
    let (resolved_obj, descs) = backend.inspect_custom_props(lid.0, &path, &scene_name, &req_ctrl).map_err(|e| bad("blender.syncCustomProps", e))?;
    let count = descs.len();
    let t = s.time();
    s.edit("Sync Blender Custom Properties", None, |proj, _| {
        let mut next_id = proj.next_id;
        let l = layer_mut(proj, cid, lid)?;
        if current_ctrl.is_empty() && !resolved_obj.is_empty() {
            set_at(l, "blenderOptions/controlObject", t, KV::Str(resolved_obj.clone()));
        }
        let mut ids = Ids(&mut next_id);
        let group_idx = l.props.children.iter().position(|n| n.match_id() == "blenderCustomProps");
        let mut group = match group_idx {
            Some(i) => match l.props.children.remove(i) {
                Node::Group(g) => g,
                other => {
                    l.props.children.insert(i, other);
                    ids.group("blenderCustomProps", "Blender Custom Properties")
                }
            },
            None => ids.group("blenderCustomProps", "Blender Custom Properties"),
        };
        for d in &descs {
            if group.children.iter().any(|n| n.match_id() == d.name) {
                continue;
            }
            let prop = match &d.value {
                BlenderCustomValue::Float(v) => {
                    let min = d.min.unwrap_or(-1.0e6);
                    let max = d.max.unwrap_or(1.0e6);
                    let smin = d.soft_min.unwrap_or(if d.min.is_some() { min } else { -10.0 });
                    let smax = d.soft_max.unwrap_or(if d.max.is_some() { max } else { 10.0 });
                    ids.prop(&d.name, &d.name, KV::Scalar(*v)).with_ui(ParamUi::Slider {
                        min,
                        max,
                        slider_min: smin.min(smax),
                        slider_max: smax.max(smin + 1e-4),
                        decimals: 3,
                    })
                }
                BlenderCustomValue::Int(v) => {
                    let min = d.min.unwrap_or(-1.0e6);
                    let max = d.max.unwrap_or(1.0e6);
                    let smin = d.soft_min.unwrap_or(if d.min.is_some() { min } else { 0.0 });
                    let smax = d.soft_max.unwrap_or(if d.max.is_some() { max } else { 100.0 });
                    ids.prop(&d.name, &d.name, KV::Scalar(*v as f64)).with_ui(ParamUi::Slider {
                        min,
                        max,
                        slider_min: smin.min(smax),
                        slider_max: smax.max(smin + 1.0),
                        decimals: 0,
                    })
                }
                BlenderCustomValue::Bool(v) => ids.prop(&d.name, &d.name, KV::Bool(*v)).with_ui(ParamUi::Checkbox),
                BlenderCustomValue::Vec3(v) => ids.prop(&d.name, &d.name, KV::Vec3(*v)).with_ui(ParamUi::Point3),
                BlenderCustomValue::Color(v) => ids.prop(&d.name, &d.name, KV::Color(*v)).with_ui(ParamUi::Color),
                BlenderCustomValue::Str(v) => ids.prop(&d.name, &d.name, KV::Str(v.clone())).with_ui(ParamUi::Text),
            };
            group.children.push(Node::Prop(prop));
        }
        l.props.children.push(group.into());
        proj.next_id = next_id;
        Ok(())
    })?;
    if count > 0 {
        s.toast(format!("Synced {count} custom properties from \"{resolved_obj}\""));
    } else {
        s.toast("No custom properties found on the Blender control object");
    }
    Ok(json!({"layer": lid.0, "object": resolved_obj, "count": count}))
}

fn blender_inspect_opts(s: &Session, cid: ItemId, lid: effectcraft_project::LayerId, p: &Value, cmd: &str) -> Result<(String, String)> {
    let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
    let l = comp.layer(lid).ok_or_else(|| bad(cmd, "no such layer"))?;
    let g = l.props.sub("blenderOptions");
    let sn = g
        .and_then(|g| g.prop("sceneName"))
        .and_then(|pr| match &pr.value {
            KV::Str(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let co = str_p(p, "controlObject")
        .map(str::to_string)
        .or_else(|| {
            g.and_then(|g| g.prop("controlObject")).and_then(|pr| match &pr.value {
                KV::Str(v) => Some(v.clone()),
                _ => None,
            })
        })
        .unwrap_or_default();
    Ok((sn, co))
}

fn build_control_prop(ids: &mut Ids, spec: &Value) -> Result<effectcraft_project::Property> {
    use effectcraft_project::ParamUi;
    let binding = spec.get("binding").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
        bad(
            "blender.exposeControl",
            "missing `binding` (e.g. `shapekey:Obj:Key`, `prop:Obj:Name`, `visible:Obj`, `modifier:Obj:Mod:Prop`, `rna:objects:Obj:path`)",
        )
    })?;
    let label = spec.get("name").or_else(|| spec.get("label")).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or(binding);
    let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("float").to_ascii_lowercase();
    let val_node = spec.get("value");
    let opt_f = |k1: &str, k2: &str| spec.get(k1).or_else(|| spec.get(k2)).and_then(Value::as_f64);
    let unit = spec.get("unit").and_then(Value::as_str).map(|s| s.trim().to_ascii_lowercase());
    let scale = match opt_f("displayScale", "display_scale").filter(|s| s.is_finite() && s.abs() > 1e-12) {
        Some(s) => s,
        None if matches!(unit.as_deref(), Some("percent" | "%")) => 100.0,
        None => 1.0,
    };
    let prop = match kind.as_str() {
        "bool" | "boolean" => ids.prop(binding, label, KV::Bool(val_node.and_then(Value::as_bool).unwrap_or(false))).with_ui(ParamUi::Checkbox),
        "int" | "integer" => {
            let v = val_node.and_then(Value::as_f64).unwrap_or(0.0);
            let min = opt_f("min", "min").unwrap_or(-1.0e6);
            let max = opt_f("max", "max").unwrap_or(1.0e6);
            let smin = opt_f("softMin", "soft_min").unwrap_or(if spec.get("min").is_some() { min } else { 0.0 });
            let smax = opt_f("softMax", "soft_max").unwrap_or(if spec.get("max").is_some() { max } else { 100.0 });
            ids.prop(binding, label, KV::Scalar(v)).with_ui(ParamUi::Slider {
                min,
                max,
                slider_min: smin.min(smax),
                slider_max: smax.max(smin + 1.0),
                decimals: 0,
            })
        }
        "enum" | "popup" => {
            let opts: Vec<String> = spec
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_else(|| vec!["Off".into(), "On".into()]);
            let v = val_node.and_then(Value::as_u64).unwrap_or(0) as u32;
            ids.prop(binding, label, KV::Enum(v)).with_ui(ParamUi::Popup { options: opts })
        }
        "vec3" | "point3" => {
            let arr = val_node.and_then(Value::as_array);
            let g = |i: usize| arr.and_then(|a| a.get(i)).and_then(Value::as_f64).unwrap_or(0.0) * scale;
            ids.prop(binding, label, KV::Vec3([g(0), g(1), g(2)])).with_ui(ParamUi::Point3).with_value_scale(scale)
        }
        "color" => {
            let arr = val_node.and_then(Value::as_array);
            let g = |i: usize, d: f64| arr.and_then(|a| a.get(i)).and_then(Value::as_f64).unwrap_or(d);
            ids.prop(binding, label, KV::Color([g(0, 1.0), g(1, 1.0), g(2, 1.0), g(3, 1.0)])).with_ui(ParamUi::Color)
        }
        "string" | "str" | "text" => ids.prop(binding, label, KV::Str(val_node.and_then(Value::as_str).unwrap_or("").to_string())).with_ui(ParamUi::Text),
        _ => {
            let v = val_node.and_then(Value::as_f64).unwrap_or(0.0) * scale;
            let raw_min = opt_f("min", "min").unwrap_or(-1.0e6) * scale;
            let raw_max = opt_f("max", "max").unwrap_or(1.0e6) * scale;
            let (min, max) = (raw_min.min(raw_max), raw_min.max(raw_max));
            let raw_smin = opt_f("softMin", "soft_min").unwrap_or(if spec.get("min").is_some() { opt_f("min", "min").unwrap_or(-10.0) } else { -10.0 }) * scale;
            let raw_smax = opt_f("softMax", "soft_max").unwrap_or(if spec.get("max").is_some() { opt_f("max", "max").unwrap_or(10.0) } else { 10.0 }) * scale;
            let (smin, smax) = (raw_smin.min(raw_smax), raw_smin.max(raw_smax));
            let ui = match unit.as_deref() {
                Some("percent" | "%") => ParamUi::Percent,
                Some("angle" | "deg" | "degrees") => ParamUi::Angle,
                Some("pixels" | "px") => ParamUi::Pixels,
                _ => ParamUi::Slider { min, max, slider_min: smin, slider_max: smax.max(smin + 1e-4), decimals: 3 },
            };
            ids.prop(binding, label, KV::Scalar(v)).with_ui(ui).with_value_scale(scale)
        }
    };
    Ok(prop)
}

fn ensure_blender_controls_group(l: &mut Layer, ids: &mut Ids) -> usize {
    if let Some(i) = l.props.children.iter().position(|n| n.match_id() == "blenderControls") {
        return i;
    }
    let at = l
        .props
        .children
        .iter()
        .position(|n| n.match_id() == "blenderOptions")
        .or_else(|| l.props.children.iter().position(|n| n.match_id() == "transform"))
        .map_or(l.props.children.len(), |i| i + 1);
    l.props.children.insert(at, ids.group("blenderControls", "Blender Controls").into());
    at
}

fn blender_inspect_controls(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, lid, path) = blender_layer_target(s, p, "blender.inspectControls")?;
    let (scene_name, control_object) = blender_inspect_opts(s, cid, lid, p, "blender.inspectControls")?;
    let backend = s.footage.blender_backend().ok_or_else(|| bad("blender.inspectControls", "Blender backend is not available in this build"))?;
    let raw = backend.inspect_controls(lid.0, &path, &scene_name, &control_object).map_err(|e| bad("blender.inspectControls", e))?;
    serde_json::from_str(&raw).map_err(|e| bad("blender.inspectControls", format!("invalid controls JSON: {e}")))
}

fn expose_controls_batch(s: &mut Session, cid: ItemId, lid: effectcraft_project::LayerId, items: &[Value], action_label: &str) -> Result<usize> {
    s.edit(action_label, None, |proj, _| {
        let mut next_id = proj.next_id;
        let l = layer_mut(proj, cid, lid)?;
        let mut added = 0usize;
        let mut ids = Ids(&mut next_id);
        let group_idx = ensure_blender_controls_group(l, &mut ids);
        let Some(Node::Group(group)) = l.props.children.get_mut(group_idx) else {
            return Ok(0);
        };
        for item in items {
            let prop = build_control_prop(&mut ids, item)?;
            if let Some(pos) = group.children.iter().position(|n| n.match_id() == prop.match_id) {
                // Keep existing keys/animation, only refresh display label if caller renamed it.
                if let Node::Prop(existing) = &mut group.children[pos]
                    && item.get("name").or_else(|| item.get("label")).is_some()
                {
                    existing.name = prop.name;
                }
            } else {
                group.children.push(Node::Prop(prop));
                added += 1;
            }
        }
        proj.next_id = next_id;
        Ok(added)
    })
}

fn blender_expose_control(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, lid, _) = blender_layer_target(s, p, "blender.exposeControl")?;
    let items: Vec<Value> = if let Some(arr) = p.get("controls").and_then(Value::as_array) { arr.clone() } else { vec![p.clone()] };
    let added = expose_controls_batch(s, cid, lid, &items, "Expose Blender Control")?;
    Ok(json!({"layer": lid.0, "added": added, "total": items.len()}))
}

fn blender_unexpose_control(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, lid, _) = blender_layer_target(s, p, "blender.unexposeControl")?;
    let binding = str_p(p, "binding").ok_or_else(|| bad("blender.unexposeControl", "missing `binding`"))?.to_string();
    let removed = s.edit("Remove Blender Control", None, |proj, _| {
        let l = layer_mut(proj, cid, lid)?;
        let Some(Node::Group(group)) = l.props.children.iter_mut().find(|n| n.match_id() == "blenderControls") else {
            return Ok(0usize);
        };
        let before = group.children.len();
        group.children.retain(|n| n.match_id() != binding);
        Ok(before - group.children.len())
    })?;
    Ok(json!({"layer": lid.0, "removed": removed}))
}

fn blender_sync_controls(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, lid, path) = blender_layer_target(s, p, "blender.syncControls")?;
    let (scene_name, control_object) = blender_inspect_opts(s, cid, lid, p, "blender.syncControls")?;
    let include_shape_keys = b_p(p, "includeShapeKeys").unwrap_or(true);
    let include_custom_props = b_p(p, "includeCustomProps").unwrap_or(true);
    let backend = s.footage.blender_backend().ok_or_else(|| bad("blender.syncControls", "Blender backend is not available in this build"))?;
    let raw = backend.inspect_controls(lid.0, &path, &scene_name, &control_object).map_err(|e| bad("blender.syncControls", e))?;
    let catalog: Value = serde_json::from_str(&raw).map_err(|e| bad("blender.syncControls", format!("invalid controls JSON: {e}")))?;
    let mut items: Vec<Value> = Vec::new();
    if include_shape_keys && let Some(arr) = catalog.get("shape_keys").and_then(Value::as_array) {
        items.extend(arr.iter().cloned());
    }
    if include_custom_props && let Some(arr) = catalog.get("custom_props").and_then(Value::as_array) {
        items.extend(arr.iter().cloned());
    }
    let added = expose_controls_batch(s, cid, lid, &items, "Sync Blender Controls")?;
    if !items.is_empty() {
        s.toast(format!("Synced {} Blender controls ({added} new)", items.len()));
    } else {
        s.toast("No shape keys or custom properties found in the Blender scene");
    }
    Ok(json!({"layer": lid.0, "count": items.len(), "added": added}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "layer.newBlender",
            "Blender 3D Scene Layer",
            [],
            None,
            "{item?: id or name of a Blender scene footage item, path?: a .blend file to import, name?, time? (s), index? (1-based stack position), position? ([x, y] comp px)}; switches the comp to Blender 3D",
            has_comp,
            new_blender
        ),
        cmd!(
            "blender.openLive",
            "Open in Blender Live GUI",
            [],
            None,
            "{comp?, layer?}; launches a live-linked Blender GUI window for a Blender 3D scene layer",
            has_comp,
            blender_open_live
        ),
        cmd!(
            "blender.applyLiveTransform",
            "Apply Blender Live Transform",
            [],
            None,
            "{comp?, layer, position: [x,y,z], orientation: [x,y,z], scale: [x,y,z]}",
            has_comp,
            blender_apply_live_transform
        ),
        cmd!(
            "blender.syncCustomProps",
            "Sync Blender Custom Properties",
            [],
            None,
            "{comp?, layer?, controlObject?}; imports user custom properties from the .blend control object onto the timeline",
            has_comp,
            blender_sync_custom_props
        ),
        cmd!(
            "blender.inspectControls",
            "Inspect Blender Controls",
            [],
            None,
            "{comp?, layer?, controlObject?}; lists exposable shape keys, custom properties, modifiers, and objects from the .blend scene",
            has_comp,
            blender_inspect_controls
        ),
        cmd!(
            "blender.exposeControl",
            "Expose Blender Control",
            [],
            None,
            "{comp?, layer?, binding, name?, kind?: float|int|bool|vec3|color|enum|string, value?, min?, max?, softMin?, softMax?, options?, displayScale?, unit?: percent|angle|pixels, controls?: [...]}; exposes Blender controls on the layer timeline",
            has_comp,
            blender_expose_control
        ),
        cmd!(
            "blender.unexposeControl",
            "Remove Exposed Blender Control",
            [],
            None,
            "{comp?, layer?, binding}; removes an exposed control from blenderControls",
            has_comp,
            blender_unexpose_control
        ),
        cmd!(
            "blender.syncControls",
            "Sync Blender Controls",
            [],
            None,
            "{comp?, layer?, controlObject?, includeShapeKeys?, includeCustomProps?}; batch-exposes shape keys and custom properties onto the timeline",
            has_comp,
            blender_sync_controls
        ),
        cmd!(
            "layer.newModel",
            "3D Model Layer",
            [],
            None,
            "{item?: id or name of a 3D model footage item, path?: a .gltf, .glb, .obj, .stl or .fbx file to import, name?, time? (s), index? (1-based stack position), position? ([x, y] comp px)}; switches a Classic 3D comp to Advanced 3D",
            has_comp,
            new_model
        ),
        cmd!(
            "layer.new3dPrimitive",
            "3D Primitive",
            [],
            None,
            "{kind: cube|sphere|plane|torus|cone|cylinder, name?, width?, height?, depth?, radius?, tubeRadius?, segments?, rings?, position? [x,y,z], baseColor?, metallic?, roughness?, emissive?, castsShadows?, acceptsShadows?, acceptsLights?}; switches a Classic 3D comp to Advanced 3D",
            has_comp,
            new_primitive
        ),
        cmd!(
            "layer.newPrimitive",
            "New 3D Primitive",
            [],
            None,
            "{kind: cube|sphere|plane|torus|cone|cylinder, name?, width?, height?, depth?, radius?, tubeRadius?, segments?, rings?, position? [x,y,z], baseColor?, metallic?, roughness?, emissive?, castsShadows?, acceptsShadows?, acceptsLights?}; switches a Classic 3D comp to Advanced 3D",
            has_comp,
            new_primitive
        ),
        cmd!("comp.renderer", "Renderer", [], None, "{renderer?: advanced3d|classic3d (omit to read), value?}", has_comp, comp_renderer),
        cmd!("layer.environment", "Environment Layer", ["Layer"], None, "{layers?, on?}", has_layers, environment),
        cmd!(
            "material.set",
            "Material Options",
            [],
            None,
            "{layers?, time?, castsShadows?: off|on|only, acceptsShadows?: off|on|only, acceptsLights?, appearsInReflections? (model and primitive layers), baseColor?, metallic?, roughness?, emissive? (primitive layers; a model layer keeps its file's materials), lightTransmission?, ambient?, diffuse?, specularIntensity?, specularShininess?, metal? (footage, solid, text, shape and precomp layers)}; a parameter none of the layers has is an error",
            has_layers,
            material_set
        ),
        cmd!("material.revealSource", "Reveal Material Source in Project", ["Layer", "Material"], None, "{layer?}", has_layers, material_reveal),
        cmd!("material.reset", "Reset Material", ["Layer", "Material"], None, "{layers?}", has_model_or_layers, material_reset),
        cmd!(
            "material.duplicateAssign",
            "Duplicate and Assign Material",
            ["Layer", "Material"],
            None,
            "{layers? (first = source)}",
            has_layers,
            material_duplicate
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_blender_layer(s: &mut Session, cid: ItemId, path: &str) -> effectcraft_project::LayerId {
        let item_id = {
            let proj = std::sync::Arc::make_mut(&mut s.project);
            proj.add_item(
                "Scene.blend",
                effectcraft_color::Label::Aqua,
                None,
                ItemKind::Footage(effectcraft_project::Footage {
                    path: path.into(),
                    kind: FootageKind::Blender,
                    duration: Tick::from_seconds_f64(2.0),
                    ..Default::default()
                }),
            )
        };
        let bl_res = s.execute("layer.newBlender", json!({"comp": cid.0, "item": item_id.0})).unwrap();
        effectcraft_project::LayerId(bl_res["layer"].as_u64().unwrap())
    }

    #[test]
    fn sync_blender_options_backfills_missing_props_without_clobbering() {
        let mut s = Session::default();
        let comp_res = s.execute("comp.new", json!({"name": "C", "width": 320, "height": 180})).unwrap();
        let cid = ItemId(comp_res["comp"].as_u64().unwrap());
        let lid = add_blender_layer(&mut s, cid, "legacy.blend");
        let sid = s.project.comp(cid).unwrap().blender_settings_layer().unwrap().id;
        s.execute("prop.set", json!({"comp": cid.0, "layer": sid.0, "path": "blenderOptions/samples", "value": 42.0})).unwrap();

        // Simulate a legacy .ecproj missing transformMode / transformTarget / controlObject / clayMode.
        let proj = std::sync::Arc::make_mut(&mut s.project);
        let l = layer_mut(proj, cid, lid).unwrap();
        if let Some(Node::Group(g)) = l.props.children.iter_mut().find(|n| n.match_id() == "blenderOptions") {
            g.children.retain(|n| !matches!(n.match_id(), "transformMode" | "transformTarget" | "controlObject" | "clayMode"));
        }
        if let Some(Node::Group(g)) = layer_mut(proj, cid, sid).unwrap().props.children.iter_mut().find(|n| n.match_id() == "blenderOptions") {
            g.children.retain(|n| n.match_id() != "clayMode");
        }
        sync_blender_options(proj);
        let comp = s.project.comp(cid).unwrap();
        let sg = comp.blender_settings_layer().unwrap().props.sub("blenderOptions").unwrap();
        assert!(sg.prop("clayMode").is_some());
        assert_eq!(sg.prop("samples").unwrap().value, KV::Scalar(42.0));
        let lg = comp.layer(lid).unwrap().props.sub("blenderOptions").unwrap();
        assert!(lg.prop("transformMode").is_some());
        assert!(lg.prop("transformTarget").is_some());
        assert!(lg.prop("controlObject").is_some());
        assert!(lg.prop("samples").is_none());
        assert!(lg.prop("clayMode").is_none());
    }

    #[test]
    fn blender_expose_and_unexpose_controls_work_on_timeline() {
        let mut s = Session::default();
        let comp_res = s.execute("comp.new", json!({"name": "C", "width": 320, "height": 180})).unwrap();
        let cid = ItemId(comp_res["comp"].as_u64().unwrap());
        let lid = add_blender_layer(&mut s, cid, "ctrl.blend");

        let r = s
            .execute(
                "blender.exposeControl",
                json!({
                    "comp": cid.0,
                    "layer": lid.0,
                    "controls": [
                        {"binding": "shapekey:Shield:Open", "name": "盾牌开合", "kind": "float", "value": 0.25, "min": 0.0, "max": 1.0},
                        {"binding": "visible:Aura", "name": "光环显示", "kind": "bool", "value": true}
                    ]
                }),
            )
            .unwrap();
        assert_eq!(r["added"].as_u64(), Some(2));
        let l = s.project.comp(cid).unwrap().layer(lid).unwrap();
        let g = l.props.sub("blenderControls").unwrap();
        assert_eq!(g.prop("shapekey:Shield:Open").unwrap().name, "盾牌开合");
        assert_eq!(g.prop("visible:Aura").unwrap().value, KV::Bool(true));

        let rm = s.execute("blender.unexposeControl", json!({"comp": cid.0, "layer": lid.0, "binding": "visible:Aura"})).unwrap();
        assert_eq!(rm["removed"].as_u64(), Some(1));
        let l = s.project.comp(cid).unwrap().layer(lid).unwrap();
        assert!(l.props.sub("blenderControls").unwrap().prop("visible:Aura").is_none());
    }

    #[test]
    fn blender_layer_allows_expression_controls_and_backfills_effects() {
        let mut s = Session::default();
        let comp_res = s.execute("comp.new", json!({"name": "C", "width": 320, "height": 180})).unwrap();
        let cid = ItemId(comp_res["comp"].as_u64().unwrap());
        let lid = add_blender_layer(&mut s, cid, "fx.blend");

        let res = s.execute("effect.apply", json!({"comp": cid.0, "layers": [lid.0], "effect": "ec.control.slider"})).unwrap();
        assert!(res.is_object());
        let l = s.project.comp(cid).unwrap().layer(lid).unwrap();
        assert!(l.props.sub("effects").is_some());

        // Legacy .ecproj without an `effects` group gets one backfilled on open.
        let proj = std::sync::Arc::make_mut(&mut s.project);
        layer_mut(proj, cid, lid).unwrap().props.children.retain(|n| n.match_id() != "effects");
        sync_blender_options(proj);
        assert!(s.project.comp(cid).unwrap().layer(lid).unwrap().props.sub("effects").is_some());
    }

    #[test]
    fn blender_expose_control_supports_percent_unit_and_display_scale() {
        let mut s = Session::default();
        let comp_res = s.execute("comp.new", json!({"name": "C", "width": 320, "height": 180})).unwrap();
        let cid = ItemId(comp_res["comp"].as_u64().unwrap());
        let lid = add_blender_layer(&mut s, cid, "scale.blend");

        s.execute(
            "blender.exposeControl",
            json!({
                "comp": cid.0,
                "layer": lid.0,
                "controls": [
                    {"binding": "shapekey:Shield:Open", "name": "Open %", "kind": "float", "value": 0.25, "min": 0.0, "max": 1.0, "unit": "percent"},
                    {"binding": "prop:CTRL:Turn", "name": "Turn", "kind": "float", "value": 0.5, "displayScale": 10.0}
                ]
            }),
        )
        .unwrap();
        let comp = s.project.comp(cid).unwrap();
        let l = comp.layer(lid).unwrap();
        let g = l.props.sub("blenderControls").unwrap();
        let p_pct = g.prop("shapekey:Shield:Open").unwrap();
        assert_eq!(p_pct.value, KV::Scalar(25.0));
        assert_eq!(p_pct.value_scale, Some(100.0));
        assert!(matches!(p_pct.ui, effectcraft_project::ParamUi::Percent));

        let p_scaled = g.prop("prop:CTRL:Turn").unwrap();
        assert_eq!(p_scaled.value, KV::Scalar(5.0));
        assert_eq!(p_scaled.value_scale, Some(10.0));

        let ectx = effectcraft_render::EvalCtx::new(&s.project, cid, comp, effectcraft_time::Tick(0));
        let evaluated = effectcraft_render::three_d::blender::eval_custom_props(&ectx, l);
        assert_eq!(evaluated.get("shapekey:Shield:Open"), Some(&effectcraft_render::three_d::blender::BlenderCustomValue::Float(0.25)));
        assert_eq!(evaluated.get("prop:CTRL:Turn"), Some(&effectcraft_render::three_d::blender::BlenderCustomValue::Float(0.5)));
    }
}
