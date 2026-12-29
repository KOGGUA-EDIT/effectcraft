use effectcraft_project::{Renderer, build::Ids};

use super::{EngineError, Label, Layer, LayerId, LayerSource, Result, Session, Tick, Value, b_p, bad, build, comp_id, json, layers_p, resolve_layer, str_p};

pub(crate) fn renderer_to_enum(r: Option<Renderer>) -> u32 {
    match r {
        None => 0,
        Some(Renderer::Classic3D) => 1,
        Some(Renderer::Advanced3D) => 2,
        Some(Renderer::Blender3D) => 3,
    }
}

pub(crate) fn enum_to_renderer(idx: usize) -> Option<Renderer> {
    match idx {
        1 => Some(Renderer::Classic3D),
        2 => Some(Renderer::Advanced3D),
        3 => Some(Renderer::Blender3D),
        _ => None,
    }
}

/// Ensure a `group_folder` layer carries a `groupOptions` property group synced with
/// `layer.group_renderer` and `layer.group_layer_order_3d`.
pub(crate) fn ensure_group_options_props(layer: &mut Layer, next_id: &mut u64) {
    if !layer.group_folder {
        return;
    }
    if layer.props.sub("groupOptions").is_none() {
        let grp = build::group_options(&mut Ids(next_id));
        layer.props.children.insert(0, grp.into());
    }
    if let Some(g) = layer.props.sub_mut("groupOptions") {
        if let Some(pr) = g.get_mut("renderer") {
            pr.value = effectcraft_keyframe::Value::Enum(renderer_to_enum(layer.group_renderer));
        }
        if let Some(pr) = g.get_mut("layerOrder3d") {
            pr.value = effectcraft_keyframe::Value::Bool(layer.group_layer_order_3d);
        }
    }
}

/// Backfill `groupOptions` properties on all `group_folder` layers of a composition.
pub(crate) fn sync_comp_group_options(proj: &mut effectcraft_project::Project, cid: effectcraft_project::ItemId) {
    let mut next = proj.next_id;
    if let Some(comp) = proj.comp_mut(cid) {
        for l in &mut comp.layers {
            if l.group_folder {
                ensure_group_options_props(l, &mut next);
            }
        }
    }
    proj.next_id = next;
}

fn parse_optional_renderer(v: &Value, cmd: &str) -> Result<Option<Renderer>> {
    if v.is_null() {
        return Ok(None);
    }
    let Some(s) = v.as_str() else {
        return Err(bad(cmd, "renderer: inherit|classic3d|advanced3d|blender3d"));
    };
    match s.to_ascii_lowercase().replace([' ', '_', '-'], "").as_str() {
        "" | "inherit" | "comp" | "default" | "none" => Ok(None),
        "classic3d" | "classic" => Ok(Some(Renderer::Classic3D)),
        "advanced3d" | "advanced" => Ok(Some(Renderer::Advanced3D)),
        "blender3d" | "blender" => Ok(Some(Renderer::Blender3D)),
        _ => Err(bad(cmd, format!("renderer: inherit|classic3d|advanced3d|blender3d, not `{s}`"))),
    }
}

/// Group selected (or specified) layers under a new collapsible `group_folder` Null layer.
pub(super) fn group_layers(s: &mut Session, p: &Value) -> Result<Value> {
    let (cid, raw_ids) = layers_p(s, p)?;
    if raw_ids.is_empty() {
        return Err(bad("layer.group", "select one or more layers to group"));
    }
    let custom_name = str_p(p, "name").map(str::to_string);
    let auto_parent = b_p(p, "parent").unwrap_or(true);
    let group_renderer = match p.get("renderer") {
        Some(v) => parse_optional_renderer(v, "layer.group")?,
        None => None,
    };
    let group_layer_order_3d = b_p(p, "layerOrder3d").unwrap_or(false);
    let time = s.time();
    let expr = s.expr.clone();
    let footage = s.footage.clone();

    let folder_id = s.edit("Group Layers", None, |proj, st| {
        let mut comp_snapshot = proj.comp(cid).ok_or(EngineError::NoComp)?.clone();
        // Keep comp stacking order and collect any nested descendants of selected folders so the
        // subtree moves contiguously. Pinned-top layers (e.g. Blender Settings) cannot be grouped.
        let mut direct_ids: Vec<LayerId> = Vec::new();
        for l in &comp_snapshot.layers {
            if raw_ids.contains(&l.id) && !l.is_pinned_top() && !direct_ids.contains(&l.id) {
                direct_ids.push(l.id);
            }
        }
        if direct_ids.is_empty() {
            return Err(bad("layer.group", "select one or more non-pinned layers to group"));
        }

        // Reject if any direct target is already an ancestor of another direct target's outer group?
        // Actually if both a parent folder and its child are selected, keeping the top-level ones as
        // direct children is cleaner; filter out layers whose ancestor is already in direct_ids.
        let direct_filtered: Vec<LayerId> = direct_ids
            .iter()
            .copied()
            .filter(|id| {
                let mut cur = comp_snapshot.layer(*id).and_then(|l| l.group_id);
                let mut depth = 0usize;
                while let Some(gid) = cur {
                    if direct_ids.contains(&gid) {
                        return false;
                    }
                    if depth >= 8 {
                        break;
                    }
                    depth += 1;
                    cur = comp_snapshot.layer(gid).and_then(|g| g.group_id);
                }
                true
            })
            .collect();

        let mut move_set: Vec<LayerId> = Vec::new();
        for l in &comp_snapshot.layers {
            if direct_filtered.contains(&l.id) {
                if !move_set.contains(&l.id) {
                    move_set.push(l.id);
                }
                if l.group_folder {
                    for desc in comp_snapshot.group_descendants(l.id) {
                        if !move_set.contains(&desc) {
                            move_set.push(desc);
                        }
                    }
                }
            }
        }

        let first_idx = comp_snapshot
            .layers
            .iter()
            .position(|l| move_set.contains(&l.id))
            .ok_or_else(|| bad("layer.group", "no layer"))?
            .max(comp_snapshot.pinned_top_count());

        let first_layer = comp_snapshot.layer(direct_filtered[0]).ok_or_else(|| bad("layer.group", "no layer"))?;
        let shared_outer_group = {
            let g0 = first_layer.group_id;
            if direct_filtered.iter().all(|id| comp_snapshot.layer(*id).and_then(|l| l.group_id) == g0) { g0 } else { None }
        };
        let label = if first_layer.label != Label::None { first_layer.label } else { Label::Blue };
        let mut min_in = Tick::MAX;
        let mut max_out = Tick::MIN;
        for id in &move_set {
            if let Some(l) = comp_snapshot.layer(*id) {
                if l.in_point < min_in {
                    min_in = l.in_point;
                }
                if l.out_point > max_out {
                    max_out = l.out_point;
                }
            }
        }
        if min_in > max_out {
            min_in = Tick::ZERO;
            max_out = comp_snapshot.duration;
        }

        let base_name = match custom_name {
            Some(n) if !n.trim().is_empty() => comp_snapshot.unique_layer_name(n.trim()),
            _ => {
                let mut n = 1usize;
                loop {
                    let cand = format!("Group {n}");
                    if comp_snapshot.layers.iter().all(|l| l.name != cand) {
                        break cand;
                    }
                    n += 1;
                }
            }
        };

        let mut folder = build::layer(proj, &comp_snapshot, &base_name, LayerSource::Null, (comp_snapshot.width, comp_snapshot.height), None);
        folder.group_folder = true;
        folder.group_id = shared_outer_group;
        folder.group_renderer = group_renderer;
        folder.group_layer_order_3d = group_layer_order_3d;
        folder.label = label;
        folder.in_point = min_in;
        folder.out_point = max_out;
        folder.switches.video = true;
        ensure_group_options_props(&mut folder, &mut proj.next_id);
        let fid = folder.id;

        // Partition layers into before/after first_idx (excluding move_set), then insert folder + moved subtree.
        // Keep original `parent` values until `parent_fixes_for_comp` is computed so child transforms are
        // compensated into the new folder Null's coordinate space with zero visual jump.
        let mut auto_parent_ids: Vec<LayerId> = Vec::new();
        let mut moved_layers: Vec<Layer> = Vec::with_capacity(move_set.len());
        let mut before: Vec<Layer> = Vec::new();
        let mut after: Vec<Layer> = Vec::new();
        for (idx, mut l) in comp_snapshot.layers.iter().cloned().enumerate() {
            if move_set.contains(&l.id) {
                if direct_filtered.contains(&l.id) {
                    l.group_id = Some(fid);
                    if auto_parent && l.parent.is_none() {
                        auto_parent_ids.push(l.id);
                    }
                }
                moved_layers.push(l);
            } else if idx < first_idx {
                before.push(l);
            } else {
                after.push(l);
            }
        }

        let mut rebuilt = Vec::with_capacity(before.len() + 1 + moved_layers.len() + after.len());
        rebuilt.extend(before);
        rebuilt.push(folder);
        rebuilt.extend(moved_layers);
        rebuilt.extend(after);

        comp_snapshot.layers = rebuilt.into();
        if !auto_parent_ids.is_empty() {
            let ectx = effectcraft_render::EvalCtx {
                project: proj,
                comp_id: cid,
                comp: &comp_snapshot,
                time,
                expr: expr.as_deref(),
                footage: Some(footage.as_ref()),
                property_overrides: &[],
                media_overrides: &[],
                reads: None,
            };
            let fixes = super::parent::parent_fixes_for_comp(&ectx, &auto_parent_ids, Some(fid));
            for l in comp_snapshot.layers.iter_mut() {
                if auto_parent_ids.contains(&l.id) {
                    l.parent = Some(fid);
                    if let Some(f) = fixes.iter().find(|f| f.layer == l.id) {
                        f.apply(l);
                    }
                }
            }
        }
        let comp = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
        *comp = comp_snapshot;
        crate::cmd::model3d::sync_comp_blender_settings_layer(proj, cid);
        st.selected_layers = vec![fid];
        Ok(fid)
    })?;

    Ok(json!({"layer": folder_id.0}))
}

/// Create an empty collapsible `group_folder` Null layer (works with no layers selected).
pub(super) fn new_group(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let custom_name = str_p(p, "name").map(str::to_string);
    let group_renderer = match p.get("renderer") {
        Some(v) => parse_optional_renderer(v, "layer.newGroup")?,
        None => None,
    };
    let group_layer_order_3d = b_p(p, "layerOrder3d").unwrap_or(false);

    let folder_id = s.edit("New Group Folder", None, |proj, st| {
        let comp_snapshot = proj.comp(cid).ok_or(EngineError::NoComp)?.clone();
        let base_name = match custom_name {
            Some(n) if !n.trim().is_empty() => comp_snapshot.unique_layer_name(n.trim()),
            _ => {
                let mut n = 1usize;
                loop {
                    let cand = format!("Group {n}");
                    if comp_snapshot.layers.iter().all(|l| l.name != cand) {
                        break cand;
                    }
                    n += 1;
                }
            }
        };
        let min_at = comp_snapshot.pinned_top_count();
        let (insert_at, outer_group) = comp_snapshot
            .layers
            .iter()
            .enumerate()
            .find(|(_, l)| !l.is_pinned_top() && st.selected_layers.contains(&l.id))
            .map_or((min_at, None), |(idx, l)| (idx.max(min_at), l.group_id));

        let mut folder = build::layer(proj, &comp_snapshot, &base_name, LayerSource::Null, (comp_snapshot.width, comp_snapshot.height), None);
        folder.group_folder = true;
        folder.group_id = outer_group;
        folder.group_renderer = group_renderer;
        folder.group_layer_order_3d = group_layer_order_3d;
        folder.label = Label::Blue;
        folder.in_point = Tick::ZERO;
        folder.out_point = comp_snapshot.duration;
        folder.switches.video = true;
        ensure_group_options_props(&mut folder, &mut proj.next_id);
        let fid = folder.id;

        let comp = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
        comp.layers.insert(insert_at.min(comp.layers.len()), folder);
        crate::cmd::model3d::sync_comp_blender_settings_layer(proj, cid);
        st.selected_layers = vec![fid];
        Ok(fid)
    })?;

    Ok(json!({"layer": folder_id.0}))
}

/// Dissolve a `group_folder` layer, restoring its direct members' outer `group_id` and `parent`.
pub(super) fn ungroup_layers(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let target_arg = p.get("layer");

    let (folder_id, reparent_ids, outer_parent) = {
        let comp = s.project.comp(cid).ok_or(EngineError::NoComp)?;
        let candidate_id = if let Some(v) = target_arg.filter(|v| !v.is_null()) {
            resolve_layer(comp, v).ok_or_else(|| bad("layer.ungroup", "layer not found"))?
        } else if let Some(&sel) = s.state.selected_layers.first() {
            sel
        } else {
            return Err(bad("layer.ungroup", "select a group folder or grouped layer"));
        };

        let folder_id = match comp.layer(candidate_id) {
            Some(l) if l.group_folder => l.id,
            Some(l) if l.group_id.is_some() => l.group_id.unwrap_or(candidate_id),
            _ => return Err(bad("layer.ungroup", "selected layer is not a group folder")),
        };
        let Some(folder) = comp.layer(folder_id) else {
            return Err(bad("layer.ungroup", "group folder not found"));
        };
        let reparent_ids: Vec<LayerId> = comp.layers.iter().filter(|l| l.parent == Some(folder_id)).map(|l| l.id).collect();
        (folder_id, reparent_ids, folder.parent)
    };
    let fixes = if reparent_ids.is_empty() { Vec::new() } else { super::parent::parent_fixes(s, cid, &reparent_ids, outer_parent) };

    let ungrouped_ids = s.edit("Ungroup Layers", None, |proj, st| {
        let comp = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
        let Some(folder) = comp.layer(folder_id).cloned() else {
            return Err(bad("layer.ungroup", "group folder not found"));
        };

        let mut restored = Vec::new();
        for l in comp.layers.iter_mut() {
            if l.group_id == Some(folder_id) {
                l.group_id = folder.group_id;
                restored.push(l.id);
            }
            if l.parent == Some(folder_id) {
                l.parent = folder.parent;
                if let Some(f) = fixes.iter().find(|f| f.layer == l.id) {
                    f.apply(l);
                }
            }
        }
        comp.layers.retain(|l| l.id != folder_id);
        crate::cmd::model3d::sync_comp_blender_settings_layer(proj, cid);
        st.selected_layers = restored.clone();
        Ok(restored.into_iter().map(|id| id.0).collect::<Vec<_>>())
    })?;

    Ok(json!({"layers": ungrouped_ids}))
}

/// Collapse or expand a `group_folder` layer in the Timeline.
pub(super) fn toggle_group_collapse(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let target_v = p.get("layer").filter(|v| !v.is_null());
    let explicit = b_p(p, "collapsed");

    let collapsed = s.edit("Toggle Group Collapse", None, |proj, st| {
        let comp = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
        let lid = if let Some(v) = target_v {
            resolve_layer(comp, v).ok_or_else(|| bad("layer.toggleGroupCollapse", "layer not found"))?
        } else if let Some(&sel) = st.selected_layers.first() {
            sel
        } else {
            return Err(bad("layer.toggleGroupCollapse", "missing `layer`"));
        };
        let Some(l) = comp.layers.iter_mut().find(|l| l.id == lid && l.group_folder) else {
            return Err(bad("layer.toggleGroupCollapse", "layer is not a group folder"));
        };
        let next = explicit.unwrap_or(!l.group_collapsed);
        l.group_collapsed = next;
        Ok(next)
    })?;

    Ok(json!({"collapsed": collapsed}))
}

fn renderer_label(r: Option<Renderer>) -> &'static str {
    match r {
        None => "inherit",
        Some(Renderer::Classic3D) => "classic3d",
        Some(Renderer::Advanced3D) => "advanced3d",
        Some(Renderer::Blender3D) => "blender3d",
    }
}

/// Configure per-group 3D renderer override and layer-order 3D compositing on a `group_folder`.
pub(super) fn group_settings(s: &mut Session, p: &Value) -> Result<Value> {
    let cid = comp_id(s, p)?;
    let target_v = p.get("layer").filter(|v| !v.is_null());
    let has_renderer = p.get("renderer").is_some();
    let new_renderer = match p.get("renderer") {
        Some(v) => parse_optional_renderer(v, "layer.groupSettings")?,
        None => None,
    };
    let new_layer_order = b_p(p, "layerOrder3d");

    let (fid, eff_r, eff_lo) = s.edit("Group 3D Settings", None, |proj, st| {
        let (fid, r, lo) = {
            let mut next = proj.next_id;
            let comp = proj.comp_mut(cid).ok_or(EngineError::NoComp)?;
            let candidate_id = if let Some(v) = target_v {
                resolve_layer(comp, v).ok_or_else(|| bad("layer.groupSettings", "layer not found"))?
            } else if let Some(&sel) = st.selected_layers.first() {
                sel
            } else {
                return Err(bad("layer.groupSettings", "select a group folder or grouped layer"));
            };
            let folder_id = match comp.layer(candidate_id) {
                Some(l) if l.group_folder => l.id,
                Some(l) if l.group_id.is_some() => l.group_id.unwrap_or(candidate_id),
                _ => return Err(bad("layer.groupSettings", "selected layer is not a group folder")),
            };
            let Some(l) = comp.layers.iter_mut().find(|l| l.id == folder_id) else {
                return Err(bad("layer.groupSettings", "group folder not found"));
            };
            if has_renderer {
                l.group_renderer = new_renderer;
            }
            if let Some(lo) = new_layer_order {
                l.group_layer_order_3d = lo;
            }
            ensure_group_options_props(l, &mut next);
            let r = l.group_renderer;
            let lo = l.group_layer_order_3d;
            proj.next_id = next;
            (folder_id, r, lo)
        };
        crate::cmd::model3d::sync_comp_blender_settings_layer(proj, cid);
        Ok((fid, r, lo))
    })?;

    Ok(json!({
        "layer": fid.0,
        "renderer": renderer_label(eff_r),
        "layerOrder3d": eff_lo,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_collapse_cascade_switches_and_ungroup() {
        let mut s = Session::new();
        let cid = s.execute("comp.new", json!({"name": "Main"})).unwrap()["comp"].as_u64().unwrap();
        let a = s.execute("layer.newSolid", json!({"comp": cid, "name": "A", "color": "#ff0000"})).unwrap()["layer"].as_u64().unwrap();
        let b = s.execute("layer.newSolid", json!({"comp": cid, "name": "B", "color": "#00ff00"})).unwrap()["layer"].as_u64().unwrap();

        let grp = s.execute("layer.group", json!({"comp": cid, "layers": [a, b], "name": "FG"})).unwrap()["layer"].as_u64().unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        let folder = comp.layer(LayerId(grp)).unwrap();
        assert!(folder.group_folder);
        assert_eq!(comp.group_descendants(LayerId(grp)), vec![LayerId(b), LayerId(a)]);
        assert_eq!(comp.layer(LayerId(a)).unwrap().group_id, Some(LayerId(grp)));
        assert_eq!(comp.layer(LayerId(a)).unwrap().parent, Some(LayerId(grp)));
        assert_eq!(comp.group_depth(LayerId(a)), 1);

        s.execute("layer.toggleGroupCollapse", json!({"comp": cid, "layer": grp, "collapsed": true})).unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        assert!(comp.is_hidden_by_collapsed_group(LayerId(a)));
        assert!(!comp.is_hidden_by_collapsed_group(LayerId(grp)));

        s.execute("layer.ungroup", json!({"comp": cid, "layer": grp})).unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        assert!(comp.layer(LayerId(grp)).is_none());
        assert_eq!(comp.layer(LayerId(a)).unwrap().group_id, None);
        assert_eq!(comp.layer(LayerId(a)).unwrap().parent, None);
    }

    #[test]
    fn group_settings_pinned_blender_settings_and_auto_emissive() {
        let mut s = Session::default();
        let cid = s.execute("comp.new", json!({"name": "Main", "width": 320, "height": 180})).unwrap()["comp"].as_u64().unwrap();
        let a = s.execute("layer.newSolid", json!({"comp": cid, "name": "A", "color": "#ff0000"})).unwrap()["layer"].as_u64().unwrap();
        let b = s.execute("layer.newSolid", json!({"comp": cid, "name": "B", "color": "#00ff00"})).unwrap()["layer"].as_u64().unwrap();

        // In Classic 3D, turning 3D on leaves acceptsLights = true.
        s.execute("layer.setSwitch", json!({"comp": cid, "layers": [a], "switch": "threeD", "value": true})).unwrap();
        assert_eq!(
            s.project.comp(effectcraft_project::ItemId(cid)).unwrap().layer(LayerId(a)).unwrap().props.prop("materialOptions/acceptsLights").unwrap().value,
            effectcraft_keyframe::Value::Bool(true)
        );

        // Group B with Blender 3D + Layer Order -> creates pinned top Blender Settings layer.
        let grp = s.execute("layer.group", json!({"comp": cid, "layers": [b], "name": "BL", "renderer": "blender3d", "layerOrder3d": true})).unwrap()["layer"]
            .as_u64()
            .unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        assert_eq!(comp.effective_renderer_for(comp.layer(LayerId(b)).unwrap()), Renderer::Blender3D);
        assert!(comp.is_layer_order_3d_for(comp.layer(LayerId(b)).unwrap()));
        let settings = comp.blender_settings_layer().expect("pinned Blender Settings layer must be created");
        let sid = settings.id.0;
        assert_eq!(comp.layers[0].id.0, sid);
        assert!(settings.is_pinned_top());

        // Pinned top layer cannot be deleted or grouped or moved below other layers.
        assert!(s.execute("edit.clear", json!({"comp": cid, "layers": [sid]})).is_err());
        assert!(s.execute("layer.arrange", json!({"comp": cid, "layers": [sid], "to": "back"})).is_err());
        assert!(s.execute("layer.group", json!({"comp": cid, "layers": [sid]})).is_err());
        s.execute("layer.arrange", json!({"comp": cid, "layers": [a], "to": "front"})).unwrap();
        assert_eq!(s.project.comp(effectcraft_project::ItemId(cid)).unwrap().layers[0].id.0, sid);

        // In a Blender 3D group, enabling 3D on B automatically sets acceptsLights = false (self-emissive).
        s.execute("layer.setSwitch", json!({"comp": cid, "layers": [b], "switch": "threeD", "value": true})).unwrap();
        assert_eq!(
            s.project.comp(effectcraft_project::ItemId(cid)).unwrap().layer(LayerId(b)).unwrap().props.prop("materialOptions/acceptsLights").unwrap().value,
            effectcraft_keyframe::Value::Bool(false)
        );

        // Changing the group back to inherit removes the unused Blender Settings layer.
        s.execute("layer.groupSettings", json!({"comp": cid, "layer": grp, "renderer": "inherit", "layerOrder3d": false})).unwrap();
        assert!(s.project.comp(effectcraft_project::ItemId(cid)).unwrap().blender_settings_layer().is_none());
    }

    #[test]
    fn group_and_ungroup_preserve_world_position() {
        let mut s = Session::new();
        let cid = s.execute("comp.new", json!({"name": "Main", "width": 1920, "height": 1080})).unwrap()["comp"].as_u64().unwrap();
        let a = s.execute("layer.newSolid", json!({"comp": cid, "name": "A", "color": "#ff0000"})).unwrap()["layer"].as_u64().unwrap();

        let eval_center = |s: &Session, lid: u64| -> [f64; 2] {
            let comp_id = effectcraft_project::ItemId(cid);
            let comp = s.project.comp(comp_id).unwrap();
            let layer = comp.layer(LayerId(lid)).unwrap();
            let ectx = effectcraft_render::EvalCtx {
                project: &s.project,
                comp_id,
                comp,
                time: s.time(),
                expr: s.expr.as_deref(),
                footage: Some(s.footage.as_ref()),
                property_overrides: &[],
                media_overrides: &[],
                reads: None,
            };
            let anchor = layer.transform().map(|tr| ectx.v3(layer, tr, "anchor", [0.0; 3])).unwrap_or([0.0; 3]);
            let p = ectx.layer_to_comp(layer).0.apply(effectcraft_geom::vec2(anchor[0], anchor[1]));
            [p.x, p.y]
        };

        let before = eval_center(&s, a);
        assert!((before[0] - 960.0).abs() < 1e-3 && (before[1] - 540.0).abs() < 1e-3, "before={before:?}");

        let grp = s.execute("layer.group", json!({"comp": cid, "layers": [a], "name": "FG"})).unwrap()["layer"].as_u64().unwrap();
        let after_group = eval_center(&s, a);
        assert!((after_group[0] - 960.0).abs() < 1e-3 && (after_group[1] - 540.0).abs() < 1e-3, "after_group={after_group:?}");

        s.execute("prop.set", json!({"comp": cid, "layer": grp, "path": "transform/position", "value": [1060.0, 490.0, 0.0]})).unwrap();
        let moved = eval_center(&s, a);
        assert!((moved[0] - 1060.0).abs() < 1e-3 && (moved[1] - 490.0).abs() < 1e-3, "moved={moved:?}");

        s.execute("layer.ungroup", json!({"comp": cid, "layer": grp})).unwrap();
        let after_ungroup = eval_center(&s, a);
        assert!((after_ungroup[0] - 1060.0).abs() < 1e-3 && (after_ungroup[1] - 490.0).abs() < 1e-3, "after_ungroup={after_ungroup:?}");
    }

    #[test]
    fn new_group_without_selection_and_prop_set_sync() {
        let mut s = Session::default();
        let cid = s.execute("comp.new", json!({"name": "Empty", "width": 320, "height": 180})).unwrap()["comp"].as_u64().unwrap();
        assert!(s.state.selected_layers.is_empty());

        let grp = s.execute("layer.newGroup", json!({"comp": cid})).unwrap()["layer"].as_u64().unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        let folder = comp.layer(LayerId(grp)).unwrap();
        assert!(folder.group_folder);
        assert!(folder.props.prop("groupOptions/renderer").is_some());
        assert!(folder.props.prop("groupOptions/layerOrder3d").is_some());
        assert!(comp.blender_settings_layer().is_none());

        s.execute("prop.set", json!({"comp": cid, "layer": grp, "path": "groupOptions/renderer", "value": 3})).unwrap();
        s.execute("prop.set", json!({"comp": cid, "layer": grp, "path": "groupOptions/layerOrder3d", "value": true})).unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        let folder = comp.layer(LayerId(grp)).unwrap();
        assert_eq!(folder.group_renderer, Some(Renderer::Blender3D));
        assert!(folder.group_layer_order_3d);
        assert!(comp.blender_settings_layer().is_some());
        assert_eq!(comp.layers[0].source, LayerSource::BlenderSettings);

        s.execute("prop.set", json!({"comp": cid, "layer": grp, "path": "groupOptions/renderer", "value": 0})).unwrap();
        assert!(s.project.comp(effectcraft_project::ItemId(cid)).unwrap().blender_settings_layer().is_none());
    }

    #[test]
    fn arrange_into_group_and_out_preserves_world_position() {
        let mut s = Session::new();
        let cid = s.execute("comp.new", json!({"name": "Drag", "width": 640, "height": 360})).unwrap()["comp"].as_u64().unwrap();
        let grp = s.execute("layer.newGroup", json!({"comp": cid, "name": "Folder"})).unwrap()["layer"].as_u64().unwrap();
        let solid = s.execute("layer.newSolid", json!({"comp": cid, "name": "Box", "color": "#00ff00", "width": 100, "height": 100})).unwrap()["layer"]
            .as_u64()
            .unwrap();

        let eval_center = |s: &Session, lid: u64| -> [f64; 2] {
            let comp_id = effectcraft_project::ItemId(cid);
            let comp = s.project.comp(comp_id).unwrap();
            let layer = comp.layer(LayerId(lid)).unwrap();
            let ectx = effectcraft_render::EvalCtx {
                project: &s.project,
                comp_id,
                comp,
                time: s.time(),
                expr: s.expr.as_deref(),
                footage: Some(s.footage.as_ref()),
                property_overrides: &[],
                media_overrides: &[],
                reads: None,
            };
            let anchor = layer.transform().map(|tr| ectx.v3(layer, tr, "anchor", [0.0; 3])).unwrap_or([0.0; 3]);
            let p = ectx.layer_to_comp(layer).0.apply(effectcraft_geom::vec2(anchor[0], anchor[1]));
            [p.x, p.y]
        };

        let before = eval_center(&s, solid);
        s.execute("layer.arrange", json!({"comp": cid, "layers": [solid], "intoGroup": grp})).unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        assert_eq!(comp.layer(LayerId(solid)).unwrap().group_id, Some(LayerId(grp)));
        let after_in = eval_center(&s, solid);
        assert!((after_in[0] - before[0]).abs() < 1e-3 && (after_in[1] - before[1]).abs() < 1e-3, "after_in={after_in:?}, before={before:?}");

        s.execute("prop.set", json!({"comp": cid, "layer": grp, "path": "transform/position", "value": [370.0, 210.0, 0.0]})).unwrap();
        let moved = eval_center(&s, solid);
        s.execute("layer.arrange", json!({"comp": cid, "layers": [solid], "to": "back", "setGroup": null})).unwrap();
        let comp = s.project.comp(effectcraft_project::ItemId(cid)).unwrap();
        assert_eq!(comp.layer(LayerId(solid)).unwrap().group_id, None);
        let after_out = eval_center(&s, solid);
        assert!((after_out[0] - moved[0]).abs() < 1e-3 && (after_out[1] - moved[1]).abs() < 1e-3, "after_out={after_out:?}, moved={moved:?}");
    }
}
