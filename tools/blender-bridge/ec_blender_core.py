"""Shared Blender 5.x scene synchronization and rendering core for EffectCraft.

Used by both the resident headless worker (`ec_blender_worker.py`) and the
interactive Live Link add-on (`effectcraft_live_addon.py`).

All synced EffectCraft cameras, lights, and 3D layer cards live inside an
isolated `_EC_Bridge` collection so user objects and `.blend` files are never
mutated or overwritten.
"""

from __future__ import annotations

import os
import time
import bpy
import numpy as np
from mathutils import Matrix, Vector

BRIDGE_COLLECTION = "_EC_Bridge"
BRIDGE_CAMERA_NAME = "_EC_Bridge_Camera"

# State kept in memory across requests on the same Blender process.
_LOADED_BLEND_PATH = None
_LOADED_BLEND_MTIME = None
_TEX_CACHE: dict[int, tuple[int, bpy.types.Image]] = {}
_SECONDARY_CACHE: dict[int, tuple[str, float, bpy.types.Object]] = {}


def _mat4(rows) -> Matrix:
    return Matrix((rows[0], rows[1], rows[2], rows[3]))


def _ec_pos_to_bl(p, s: float) -> Vector:
    return Vector((p[0] * s, p[2] * s, -p[1] * s))


def _ec_matrix_to_bl(rows, s: float) -> Matrix:
    # Pure rotation (det = +1) plus uniform scale s: (x, y, z) -> (x*s, z*s, -y*s).
    r = ((1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (0.0, -1.0, 0.0))
    rt = ((1.0, 0.0, 0.0), (0.0, 0.0, -1.0), (0.0, 1.0, 0.0))
    out = [[0.0] * 4 for _ in range(4)]
    for i in range(3):
        for j in range(3):
            total = 0.0
            for k in range(3):
                for l in range(3):
                    total += r[i][k] * rows[k][l] * rt[l][j]
            out[i][j] = total
        out[i][3] = (r[i][0] * rows[0][3] + r[i][1] * rows[1][3] + r[i][2] * rows[2][3]) * s
    out[3][3] = 1.0
    return _mat4(out)


def _get_or_create_bridge_collection(scene: bpy.types.Scene) -> bpy.types.Collection:
    col = bpy.data.collections.get(BRIDGE_COLLECTION)
    if col is None:
        col = bpy.data.collections.new(BRIDGE_COLLECTION)
    if col.name not in scene.collection.children:
        scene.collection.children.link(col)
    return col


def _set_linear_colorspace(img: bpy.types.Image) -> None:
    cs = img.colorspace_settings
    for name in ("Linear Rec.709", "Linear", "Non-Color"):
        try:
            cs.name = name
            return
        except TypeError:
            continue


def _clear_unused_bridge_objects(col: bpy.types.Collection, keep_names: set[str]) -> None:
    for obj in list(col.objects):
        if obj.name not in keep_names:
            data = obj.data
            bpy.data.objects.remove(obj, do_unlink=True)
            if isinstance(data, bpy.types.Mesh) and data.users == 0:
                bpy.data.meshes.remove(data)
            elif isinstance(data, bpy.types.Light) and data.users == 0:
                bpy.data.lights.remove(data)


def _load_card_image(layer_id: int, content_hash: int, width: int, height: int, raw_path: str) -> bpy.types.Image:
    cached = _TEX_CACHE.get(layer_id)
    if cached is not None and cached[0] == content_hash and cached[1].name in bpy.data.images:
        return cached[1]
    if cached is not None and cached[1].name in bpy.data.images:
        old = cached[1]
        if old.users == 0:
            bpy.data.images.remove(old)

    arr = np.fromfile(raw_path, dtype=np.float32)
    expected = width * height * 4
    if arr.size != expected:
        raise ValueError(f"Card texture size mismatch for layer {layer_id}: got {arr.size}, expected {expected}")
    # EffectCraft rows are top-to-bottom; Blender Image.pixels are bottom-to-top.
    arr = arr.reshape((height, width, 4))[::-1, :, :].copy()
    name = f"_EC_Tex_{layer_id}_{content_hash & 0xFFFFFFFF:08x}"
    img = bpy.data.images.get(name)
    if img is None:
        img = bpy.data.images.new(name=name, width=width, height=height, alpha=True, float_buffer=True)
    else:
        img.scale(width, height)
    img.alpha_mode = "PREMUL"
    _set_linear_colorspace(img)
    img.pixels.foreach_set(arr.ravel())
    img.pack()
    _TEX_CACHE[layer_id] = (content_hash, img)
    return img


def _build_card_material(mat: bpy.types.Material, img: bpy.types.Image, card: dict) -> None:
    mat.use_nodes = True
    mat.use_backface_culling = False
    if hasattr(mat, "use_transparent_shadow"):
        mat.use_transparent_shadow = True
    if hasattr(mat, "use_backface_culling_shadow"):
        mat.use_backface_culling_shadow = False
    nt = mat.node_tree
    nt.nodes.clear()
    out = nt.nodes.new("ShaderNodeOutputMaterial")
    out.location = (500, 0)

    if card.get("holdout_only"):
        holdout = nt.nodes.new("ShaderNodeHoldout")
        holdout.location = (220, 0)
        nt.links.new(holdout.outputs["Holdout"], out.inputs["Surface"])
        return

    tex = nt.nodes.new("ShaderNodeTexImage")
    tex.location = (-360, 0)
    tex.image = img
    tex.extension = "CLIP"

    opacity = float(card.get("opacity", 1.0))
    alpha_socket = tex.outputs["Alpha"]
    if abs(opacity - 1.0) > 1e-4:
        mul = nt.nodes.new("ShaderNodeMath")
        mul.operation = "MULTIPLY"
        mul.inputs[1].default_value = opacity
        mul.location = (-120, -180)
        nt.links.new(tex.outputs["Alpha"], mul.inputs[0])
        alpha_socket = mul.outputs["Value"]

    transp = nt.nodes.new("ShaderNodeBsdfTransparent")
    transp.location = (60, -180)
    mix = nt.nodes.new("ShaderNodeMixShader")
    mix.location = (280, 0)

    if card.get("accepts_lights", True):
        bsdf = nt.nodes.new("ShaderNodeBsdfPrincipled")
        bsdf.location = (-40, 120)
        bsdf.inputs["Roughness"].default_value = 0.9
        if "Specular IOR Level" in bsdf.inputs:
            bsdf.inputs["Specular IOR Level"].default_value = 0.0
        nt.links.new(tex.outputs["Color"], bsdf.inputs["Base Color"])
        nt.links.new(bsdf.outputs["BSDF"], mix.inputs[2])
    else:
        emit = nt.nodes.new("ShaderNodeEmission")
        emit.location = (-40, 120)
        emit.inputs["Strength"].default_value = 1.0
        nt.links.new(tex.outputs["Color"], emit.inputs["Color"])
        nt.links.new(emit.outputs["Emission"], mix.inputs[2])

    nt.links.new(alpha_socket, mix.inputs["Fac"])
    nt.links.new(transp.outputs["BSDF"], mix.inputs[1])
    nt.links.new(mix.outputs["Shader"], out.inputs["Surface"])


def _sync_camera(scene: bpy.types.Scene, col: bpy.types.Collection, cam_spec: dict, inv_primary: Matrix) -> str:
    cam_obj = bpy.data.objects.get(BRIDGE_CAMERA_NAME)
    if cam_obj is None or cam_obj.type != "CAMERA":
        cam_data = bpy.data.cameras.new(BRIDGE_CAMERA_NAME)
        cam_obj = bpy.data.objects.new(BRIDGE_CAMERA_NAME, cam_data)
    if cam_obj.name not in col.objects:
        col.objects.link(cam_obj)
    cam_data = cam_obj.data
    cam_obj.matrix_world = inv_primary @ _mat4(cam_spec["matrix_world"])
    cam_data.sensor_fit = "HORIZONTAL"
    cam_data.sensor_width = float(cam_spec.get("sensor_width_mm", 36.0))
    cam_data.shift_x = float(cam_spec.get("shift_x", 0.0))
    cam_data.shift_y = float(cam_spec.get("shift_y", 0.0))
    # Keep near/far ratio reasonable: Blender 5.x EEVEE drops punctual lights/shadows at extreme ranges (e.g. 0.001..100000).
    cam_data.clip_start = 0.1
    cam_data.clip_end = 500.0
    if cam_spec.get("ortho"):
        cam_data.type = "ORTHO"
        cam_data.ortho_scale = float(cam_spec.get("ortho_scale", 10.0))
    else:
        cam_data.type = "PERSP"
        cam_data.lens = float(cam_spec.get("focal_length_mm", 50.0))
    dof = cam_spec.get("dof")
    if dof is not None:
        cam_data.dof.use_dof = True
        cam_data.dof.focus_distance = float(dof["focus_distance"])
        cam_data.dof.aperture_fstop = float(dof["fstop"])
    else:
        cam_data.dof.use_dof = False
    scene.camera = cam_obj
    return cam_obj.name


def _sync_lights(col: bpy.types.Collection, lights: list[dict], inv_primary: Matrix) -> set[str]:
    keep = set()
    for spec in lights:
        name = f"_EC_Bridge_{spec['name']}"
        keep.add(name)
        kind = spec["kind"]
        obj = bpy.data.objects.get(name)
        if obj is None or obj.type != "LIGHT" or obj.data.type != kind:
            if obj is not None:
                bpy.data.objects.remove(obj, do_unlink=True)
            ldata = bpy.data.lights.new(name=name, type=kind)
            obj = bpy.data.objects.new(name=name, object_data=ldata)
        if obj.name not in col.objects:
            col.objects.link(obj)
        obj.matrix_world = inv_primary @ _mat4(spec["matrix_world"])
        obj.data.color = tuple(spec["color"])
        obj.data.energy = float(spec["energy"])
        if hasattr(obj.data, "use_shadow"):
            obj.data.use_shadow = bool(spec.get("casts_shadows", True))
        if kind in ("POINT", "SPOT") and hasattr(obj.data, "shadow_soft_size"):
            obj.data.shadow_soft_size = max(0.02, float(spec.get("shadow_radius", 0.08)))
        elif kind == "SUN" and hasattr(obj.data, "angle"):
            obj.data.angle = max(0.01, min(1.0, float(spec.get("shadow_radius", 0.04))))
        if kind == "SPOT":
            obj.data.spot_size = float(spec.get("spot_size_rad", 1.57))
            obj.data.spot_blend = float(spec.get("spot_blend", 0.5))
    return keep


def _sync_cards(col: bpy.types.Collection, cards: list[dict], unit_scale: float, inv_primary: Matrix) -> set[str]:
    keep = set()
    for card in cards:
        lid = int(card["layer_id"])
        name = f"_EC_Bridge_Card_{lid}"
        keep.add(name)
        x0, y0, x1, y1 = card["bounds"]
        m_ec = _mat4(card["world_matrix_ec"])
        corners_ec = [
            Vector((x0, y0, 0.0)),
            Vector((x1, y0, 0.0)),
            Vector((x1, y1, 0.0)),
            Vector((x0, y1, 0.0)),
        ]
        verts = []
        for c in corners_ec:
            w = m_ec @ c
            bl = inv_primary @ _ec_pos_to_bl(w, unit_scale)
            verts.append((bl.x, bl.y, bl.z))
        # Winding facing Blender camera (-Y in rest pose).
        faces = [(0, 3, 2, 1)]
        uvs = [(0.0, 1.0), (0.0, 0.0), (1.0, 0.0), (1.0, 1.0)]

        obj = bpy.data.objects.get(name)
        if obj is None or obj.type != "MESH":
            mesh = bpy.data.meshes.new(name)
            obj = bpy.data.objects.new(name, mesh)
        if obj.name not in col.objects:
            col.objects.link(obj)
        mesh = obj.data
        mesh.clear_geometry()
        mesh.from_pydata(verts, [], faces)
        uv_layer = mesh.uv_layers.new(name="UVMap")
        for i, uv in enumerate(uvs):
            uv_layer.data[i].uv = uv
        mesh.update()
        obj.matrix_world = Matrix.Identity(4)
        obj.visible_shadow = bool(card.get("casts_shadows", False))

        img = _load_card_image(lid, int(card["content_hash"]), int(card["width"]), int(card["height"]), card["raw_path"])
        mat_name = f"_EC_Mat_{lid}"
        mat = bpy.data.materials.get(mat_name)
        if mat is None:
            mat = bpy.data.materials.new(mat_name)
        _build_card_material(mat, img, card)
        mesh.materials.clear()
        mesh.materials.append(mat)
    return keep


def _sync_secondary_blends(col: bpy.types.Collection, blend_layers: list[dict], unit_scale: float, inv_primary: Matrix) -> set[str]:
    keep = set()
    for spec in blend_layers[1:]:
        lid = int(spec["layer_id"])
        path = spec["blend_path"]
        if not path or not os.path.exists(path):
            continue
        mtime = os.path.getmtime(path)
        parent_name = f"_EC_Bridge_Blend_{lid}"
        keep.add(parent_name)
        parent = bpy.data.objects.get(parent_name)
        cached = _SECONDARY_CACHE.get(lid)
        if cached is None or cached[0] != path or cached[1] != mtime or parent is None:
            if parent is not None:
                for ch in list(parent.children):
                    bpy.data.objects.remove(ch, do_unlink=True)
                bpy.data.objects.remove(parent, do_unlink=True)
            parent = bpy.data.objects.new(parent_name, None)
            col.objects.link(parent)
            with bpy.data.libraries.load(path, link=False) as (data_from, data_to):
                col_filter = spec.get("collection") or ""
                if col_filter and col_filter in data_from.collections:
                    data_to.collections = [col_filter]
                else:
                    data_to.objects = data_from.objects
            loaded_objs = []
            for loaded_col in getattr(data_to, "collections", []) or []:
                if loaded_col is not None:
                    loaded_objs.extend(loaded_col.all_objects)
            for loaded_obj in getattr(data_to, "objects", []) or []:
                if loaded_obj is not None:
                    loaded_objs.append(loaded_obj)
            for lo in loaded_objs:
                if lo.type in ("CAMERA", "LIGHT") and not spec.get("collection"):
                    continue
                if lo.name not in col.objects:
                    col.objects.link(lo)
                if lo.parent is None:
                    lo.parent = parent
                keep.add(lo.name)
            _SECONDARY_CACHE[lid] = (path, mtime, parent)
        else:
            for ch in parent.children_recursive:
                keep.add(ch.name)
        parent.matrix_world = inv_primary @ _ec_matrix_to_bl(spec["world_matrix_ec"], unit_scale)
    return keep


def _maybe_load_primary_blend(blend_layers: list[dict], live_mode: bool) -> None:
    global _LOADED_BLEND_PATH, _LOADED_BLEND_MTIME
    if live_mode or not blend_layers:
        return
    path = blend_layers[0]["blend_path"]
    if not path or not os.path.exists(path):
        return
    mtime = os.path.getmtime(path)
    if _LOADED_BLEND_PATH != path or _LOADED_BLEND_MTIME != mtime:
        _TEX_CACHE.clear()
        _SECONDARY_CACHE.clear()
        bpy.ops.wm.open_mainfile(filepath=path)
        _LOADED_BLEND_PATH = path
        _LOADED_BLEND_MTIME = mtime


def handle_request(req: dict, live_mode: bool = False) -> dict:
    op = req.get("op")
    if op == "ping":
        return {"ok": True, "version": list(bpy.app.version), "live": live_mode}
    if op == "shutdown":
        return {"ok": True, "shutdown": True}
    if op != "render":
        return {"ok": False, "error": f"unknown op: {op}"}

    t0 = time.perf_counter()
    blend_layers = req.get("blend_layers") or []
    _maybe_load_primary_blend(blend_layers, live_mode)

    scene = bpy.context.scene
    if blend_layers and blend_layers[0].get("scene_name"):
        s_name = blend_layers[0]["scene_name"]
        if s_name in bpy.data.scenes:
            scene = bpy.data.scenes[s_name]

    col = _get_or_create_bridge_collection(scene)
    unit_scale = float(req.get("unit_scale", 0.01))
    if blend_layers:
        m_primary = _ec_matrix_to_bl(blend_layers[0]["world_matrix_ec"], unit_scale)
        inv_primary = m_primary.inverted_safe()
        fps = float(req.get("fps", 24.0))
        frame = int(round(float(blend_layers[0].get("time_sec", 0.0)) * fps)) + 1
        scene.frame_set(max(0, frame))
    else:
        inv_primary = Matrix.Identity(4)

    keep = set()
    keep.add(_sync_camera(scene, col, req["camera"], inv_primary))
    keep.update(_sync_lights(col, req.get("lights") or [], inv_primary))
    keep.update(_sync_cards(col, req.get("ec_cards") or [], unit_scale, inv_primary))
    keep.update(_sync_secondary_blends(col, blend_layers, unit_scale, inv_primary))
    _clear_unused_bridge_objects(col, keep)

    # Configure render settings (preserve user scene settings cleanly in live mode).
    old_engine = scene.render.engine
    old_rx, old_ry = scene.render.resolution_x, scene.render.resolution_y
    old_pct = scene.render.resolution_percentage
    old_transp = scene.render.film_transparent
    old_fmt = scene.render.image_settings.file_format
    old_cm = scene.render.image_settings.color_mode
    old_cd = scene.render.image_settings.color_depth
    old_codec = getattr(scene.render.image_settings, "exr_codec", "ZIP")
    old_fp = scene.render.filepath

    engine = "CYCLES" if req.get("engine") == "Cycles" else "BLENDER_EEVEE"
    samples = max(1, int(req.get("samples", 16)))
    out_path = req["out_path"]
    try:
        scene.render.engine = engine
    except TypeError:
        scene.render.engine = "BLENDER_EEVEE"
    scene.render.resolution_x = int(req["width"])
    scene.render.resolution_y = int(req["height"])
    scene.render.resolution_percentage = 100
    scene.render.film_transparent = True
    if scene.render.engine == "BLENDER_EEVEE" and hasattr(scene, "eevee"):
        eevee = scene.eevee
        eevee.taa_render_samples = samples
        if hasattr(eevee, "use_shadows"):
            eevee.use_shadows = True
        if req.get("ambient_occlusion", True):
            if hasattr(eevee, "use_raytracing"):
                eevee.use_raytracing = True
            if hasattr(eevee, "use_fast_gi"):
                eevee.use_fast_gi = True
            if hasattr(eevee, "fast_gi_method"):
                eevee.fast_gi_method = "AMBIENT_OCCLUSION_ONLY"
            if hasattr(eevee, "fast_gi_distance"):
                eevee.fast_gi_distance = max(0.05, float(req.get("ao_distance", 1.5)))
            if hasattr(eevee, "fast_gi_ray_count"):
                eevee.fast_gi_ray_count = 2
            if hasattr(eevee, "fast_gi_step_count"):
                eevee.fast_gi_step_count = 8
            if hasattr(eevee, "fast_gi_resolution"):
                eevee.fast_gi_resolution = "2" if req.get("draft") else "1"
    elif scene.render.engine == "CYCLES" and hasattr(scene, "cycles"):
        scene.cycles.samples = samples
    scene.render.image_settings.file_format = "OPEN_EXR"
    scene.render.image_settings.color_mode = "RGBA"
    scene.render.image_settings.color_depth = "16"
    if hasattr(scene.render.image_settings, "exr_codec"):
        scene.render.image_settings.exr_codec = "NONE"
    scene.render.filepath = out_path

    try:
        bpy.ops.render.render(write_still=True, scene=scene.name)
    finally:
        if live_mode:
            scene.render.engine = old_engine
            scene.render.resolution_x, scene.render.resolution_y = old_rx, old_ry
            scene.render.resolution_percentage = old_pct
            scene.render.film_transparent = old_transp
            scene.render.image_settings.file_format = old_fmt
            scene.render.image_settings.color_mode = old_cm
            scene.render.image_settings.color_depth = old_cd
            if hasattr(scene.render.image_settings, "exr_codec"):
                scene.render.image_settings.exr_codec = old_codec
            scene.render.filepath = old_fp

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return {"ok": True, "out_path": out_path, "ms": round(elapsed_ms, 2), "live": live_mode}
