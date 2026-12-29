"""Shared Blender 4.x / 5.x scene synchronization and rendering core for EffectCraft.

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
BRIDGE_WORLD_NAME = "_EC_Bridge_World"
BRIDGE_TRANSFORM_ROOT = "_EC_Bridge_TransformRoot"

# State kept in memory across requests on the same Blender process.
_LOADED_BLEND_PATH = None
_LOADED_BLEND_MTIME = None
_TEX_CACHE: dict[int, tuple[int, bpy.types.Image]] = {}
_ENV_TEX_CACHE: tuple[int, bpy.types.Image] | None = None
_SECONDARY_CACHE: dict[int, tuple[str, float, bpy.types.Object]] = {}

# Live Link echo suppression and transform tracking state.
_IN_EC_REQUEST = False
_ACTIVE_TRANSFORM_TARGET_NAME: str | None = None
_LAST_EC_PUSHED_MATRIX: list[list[float]] | None = None
_USER_REST_MATRICES: dict[str, Matrix] = {}


def _mat4(rows) -> Matrix:
    return Matrix((rows[0], rows[1], rows[2], rows[3]))


def _mat4_to_rows(m: Matrix) -> list[list[float]]:
    return [[float(m[r][c]) for c in range(4)] for r in range(4)]


def matrix_max_diff(a: list[list[float]] | None, b: list[list[float]] | None) -> float:
    if a is None or b is None:
        return float("inf")
    return max(abs(a[r][c] - b[r][c]) for r in range(4) for c in range(4))


def _ec_pos_to_bl(p, s: float) -> Vector:
    return Vector((p[0] * s, p[2] * s, -p[1] * s))


def _origin_shift_bl(comp_w: float, comp_h: float, s: float) -> Matrix:
    return Matrix.Translation(-_ec_pos_to_bl([comp_w * 0.5, comp_h * 0.5, 0.0], s))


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


def _get_or_create_bridge_collection(scene: bpy.types.Scene, live_mode: bool = False) -> bpy.types.Collection:
    col = bpy.data.collections.get(BRIDGE_COLLECTION)
    if col is None:
        col = bpy.data.collections.new(BRIDGE_COLLECTION)
    if col.name not in scene.collection.children:
        scene.collection.children.link(col)
    if live_mode and hasattr(col, "hide_select"):
        col.hide_select = True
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


def _load_raw_image(name: str, width: int, height: int, raw_path: str) -> bpy.types.Image:
    arr = np.fromfile(raw_path, dtype=np.float32)
    expected = width * height * 4
    if arr.size != expected:
        raise ValueError(f"Raw texture size mismatch for {name}: got {arr.size}, expected {expected}")
    # EffectCraft rows are top-to-bottom; Blender Image.pixels are bottom-to-top.
    arr = arr.reshape((height, width, 4))[::-1, :, :].copy()
    img = bpy.data.images.get(name)
    if img is None:
        img = bpy.data.images.new(name=name, width=width, height=height, alpha=True, float_buffer=True)
    else:
        img.scale(width, height)
    img.alpha_mode = "PREMUL"
    _set_linear_colorspace(img)
    img.pixels.foreach_set(arr.ravel())
    img.pack()
    return img


def _load_card_image(layer_id: int, content_hash: int, width: int, height: int, raw_path: str) -> bpy.types.Image:
    cached = _TEX_CACHE.get(layer_id)
    if cached is not None and cached[0] == content_hash and cached[1].name in bpy.data.images:
        return cached[1]
    if cached is not None and cached[1].name in bpy.data.images:
        old = cached[1]
        if old.users == 0:
            bpy.data.images.remove(old)

    name = f"_EC_Tex_{layer_id}_{content_hash & 0xFFFFFFFF:08x}"
    img = _load_raw_image(name, width, height, raw_path)
    _TEX_CACHE[layer_id] = (content_hash, img)
    return img


def _load_env_image(content_hash: int, width: int, height: int, raw_path: str) -> bpy.types.Image:
    global _ENV_TEX_CACHE
    if _ENV_TEX_CACHE is not None and _ENV_TEX_CACHE[0] == content_hash and _ENV_TEX_CACHE[1].name in bpy.data.images:
        return _ENV_TEX_CACHE[1]
    if _ENV_TEX_CACHE is not None and _ENV_TEX_CACHE[1].name in bpy.data.images:
        old = _ENV_TEX_CACHE[1]
        if old.users == 0:
            bpy.data.images.remove(old)

    name = f"_EC_Env_{content_hash & 0xFFFFFFFF:08x}"
    img = _load_raw_image(name, width, height, raw_path)
    _ENV_TEX_CACHE = (content_hash, img)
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
    out.location = (620, 0)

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

    # Invisible shadow flag (`Casts Shadows = Only`): transparent to camera/diffuse/glossy rays
    # and opaque (modulated by alpha * opacity) to shadow rays in both EEVEE 5.x and Cycles.
    if card.get("shadow_only"):
        diffuse = nt.nodes.new("ShaderNodeBsdfDiffuse")
        diffuse.location = (-40, 120)
        diffuse.inputs["Color"].default_value = (0.0, 0.0, 0.0, 1.0)
        shadow_branch = nt.nodes.new("ShaderNodeMixShader")
        shadow_branch.location = (180, 120)
        nt.links.new(alpha_socket, shadow_branch.inputs["Fac"])
        nt.links.new(transp.outputs["BSDF"], shadow_branch.inputs[1])
        nt.links.new(diffuse.outputs["BSDF"], shadow_branch.inputs[2])

        lp = nt.nodes.new("ShaderNodeLightPath")
        lp.location = (180, 320)
        gate = nt.nodes.new("ShaderNodeMixShader")
        gate.location = (400, 0)
        nt.links.new(lp.outputs["Is Shadow Ray"], gate.inputs["Fac"])
        nt.links.new(transp.outputs["BSDF"], gate.inputs[1])
        nt.links.new(shadow_branch.outputs["Shader"], gate.inputs[2])
        nt.links.new(gate.outputs["Shader"], out.inputs["Surface"])
        return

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


def _sync_camera(
    scene: bpy.types.Scene,
    col: bpy.types.Collection,
    cam_spec: dict,
    inv_primary: Matrix,
    live_mode: bool = False,
    set_active: bool = True,
) -> str:
    cam_obj = bpy.data.objects.get(BRIDGE_CAMERA_NAME)
    if cam_obj is None or cam_obj.type != "CAMERA":
        cam_data = bpy.data.cameras.new(BRIDGE_CAMERA_NAME)
        cam_obj = bpy.data.objects.new(BRIDGE_CAMERA_NAME, cam_data)
    if cam_obj.name not in col.objects:
        col.objects.link(cam_obj)
    if live_mode and hasattr(cam_obj, "hide_select"):
        cam_obj.hide_select = True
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
    if set_active:
        scene.camera = cam_obj
    return cam_obj.name


def _sync_lights(col: bpy.types.Collection, lights: list[dict], inv_primary: Matrix, live_mode: bool = False) -> set[str]:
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
        if live_mode and hasattr(obj, "hide_select"):
            obj.hide_select = True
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
        elif kind == "AREA":
            shape = str(spec.get("area_shape", "RECTANGLE")).upper()
            if shape not in ("RECTANGLE", "SQUARE", "DISK", "ELLIPSE"):
                shape = "RECTANGLE"
            obj.data.shape = shape
            obj.data.size = max(0.01, float(spec.get("area_size", 2.0)))
            if shape in ("RECTANGLE", "ELLIPSE") and hasattr(obj.data, "size_y"):
                obj.data.size_y = max(0.01, float(spec.get("area_size_y", 2.0)))
            if hasattr(obj.data, "spread"):
                obj.data.spread = max(0.0175, min(3.14159265, float(spec.get("area_spread_rad", 3.14159265))))
    return keep


def _sync_world(scene: bpy.types.Scene, world_spec: dict | None) -> bpy.types.World | None:
    if not world_spec:
        return None
    has_ambient = bool(world_spec.get("has_ambient", False))
    has_env = bool(world_spec.get("has_env", False))
    if not has_ambient and not has_env:
        return None

    old_world = scene.world
    world = bpy.data.worlds.get(BRIDGE_WORLD_NAME)
    if world is None:
        world = bpy.data.worlds.new(BRIDGE_WORLD_NAME)
    world.use_nodes = True
    nt = world.node_tree
    nt.nodes.clear()

    out = nt.nodes.new("ShaderNodeOutputWorld")
    out.location = (560, 0)
    bg = nt.nodes.new("ShaderNodeBackground")
    bg.location = (320, 0)
    bg.inputs["Strength"].default_value = 1.0
    nt.links.new(bg.outputs["Background"], out.inputs["Surface"])

    amb = world_spec.get("ambient_color") or [0.0, 0.0, 0.0]
    env_col = world_spec.get("env_color") or [0.0, 0.0, 0.0]
    env_raw_path = world_spec.get("env_raw_path")

    if has_env and env_raw_path and os.path.exists(env_raw_path):
        img = _load_env_image(
            int(world_spec.get("env_content_hash", 0)),
            int(world_spec.get("env_width", 1)),
            int(world_spec.get("env_height", 1)),
            env_raw_path,
        )
        tc = nt.nodes.new("ShaderNodeTexCoord")
        tc.location = (-720, 0)
        mp = nt.nodes.new("ShaderNodeMapping")
        mp.location = (-520, 0)
        mp.inputs["Rotation"].default_value = (0.0, 0.0, float(world_spec.get("env_rotation_rad", 0.0)))
        tex = nt.nodes.new("ShaderNodeTexEnvironment")
        tex.location = (-300, 0)
        tex.image = img
        mul = nt.nodes.new("ShaderNodeVectorMath")
        mul.operation = "MULTIPLY"
        mul.location = (-40, 0)
        mul.inputs[1].default_value = (float(env_col[0]), float(env_col[1]), float(env_col[2]))
        nt.links.new(tc.outputs["Generated"], mp.inputs["Vector"])
        nt.links.new(mp.outputs["Vector"], tex.inputs["Vector"])
        nt.links.new(tex.outputs["Color"], mul.inputs[0])
        socket = mul.outputs["Vector"]
        if has_ambient:
            add = nt.nodes.new("ShaderNodeVectorMath")
            add.operation = "ADD"
            add.location = (140, 0)
            add.inputs[1].default_value = (float(amb[0]), float(amb[1]), float(amb[2]))
            nt.links.new(socket, add.inputs[0])
            socket = add.outputs["Vector"]
        nt.links.new(socket, bg.inputs["Color"])
    else:
        r = (float(env_col[0]) if has_env else 0.0) + (float(amb[0]) if has_ambient else 0.0)
        g = (float(env_col[1]) if has_env else 0.0) + (float(amb[1]) if has_ambient else 0.0)
        b = (float(env_col[2]) if has_env else 0.0) + (float(amb[2]) if has_ambient else 0.0)
        bg.inputs["Color"].default_value = (r, g, b, 1.0)

    scene.world = world
    return old_world


def _sync_cards(col: bpy.types.Collection, cards: list[dict], unit_scale: float, inv_primary: Matrix, live_mode: bool = False) -> set[str]:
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
        if live_mode and hasattr(obj, "hide_select"):
            obj.hide_select = True
        mesh = obj.data
        mesh.clear_geometry()
        mesh.from_pydata(verts, [], faces)
        uv_layer = mesh.uv_layers.new(name="UVMap")
        for i, uv in enumerate(uvs):
            uv_layer.data[i].uv = uv
        mesh.update()
        obj.matrix_world = Matrix.Identity(4)

        shadow_only = bool(card.get("shadow_only", False))
        obj.visible_shadow = bool(card.get("casts_shadows", False))
        if hasattr(obj, "visible_camera"):
            obj.visible_camera = not shadow_only
        for attr in ("visible_diffuse", "visible_glossy", "visible_transmission"):
            if hasattr(obj, attr):
                setattr(obj, attr, not shadow_only)
        if hasattr(obj, "is_shadow_catcher"):
            obj.is_shadow_catcher = bool(card.get("shadow_catcher", False))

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


def _user_root_objects(scene: bpy.types.Scene, collection_filter: str = "") -> list[bpy.types.Object]:
    bridge_col = bpy.data.collections.get(BRIDGE_COLLECTION)
    bridge_names = set(bridge_col.all_objects.keys()) if bridge_col is not None else set()
    pool = None
    if collection_filter:
        c = bpy.data.collections.get(collection_filter)
        if c is not None:
            pool = list(c.all_objects)
    if pool is None:
        pool = list(scene.objects)
    roots = []
    for obj in pool:
        if obj.name in bridge_names or obj.name.startswith("_EC_Bridge_"):
            continue
        if obj.parent is not None:
            continue
        if obj.type in ("CAMERA", "LIGHT"):
            continue
        roots.append(obj)
    return roots


def _resolve_transform_target(scene: bpy.types.Scene, spec: dict, create_root_if_needed: bool = True) -> bpy.types.Object | None:
    target_name = (spec.get("transform_target") or "").strip()
    if target_name:
        obj = bpy.data.objects.get(target_name)
        if obj is not None:
            return obj
    existing_root = bpy.data.objects.get(BRIDGE_TRANSFORM_ROOT)
    if existing_root is not None and len(existing_root.children) > 0:
        return existing_root
    col_filter = (spec.get("collection") or "").strip()
    roots = _user_root_objects(scene, col_filter)
    if len(roots) == 1:
        return roots[0]
    if not roots or not create_root_if_needed:
        return None
    col = _get_or_create_bridge_collection(scene, live_mode=False)
    root = bpy.data.objects.get(BRIDGE_TRANSFORM_ROOT)
    if root is None:
        root = bpy.data.objects.new(BRIDGE_TRANSFORM_ROOT, None)
        root.matrix_world = Matrix.Identity(4)
        col.objects.link(root)
    elif root.name not in col.objects:
        col.objects.link(root)
    for obj in roots:
        if obj.name not in _USER_REST_MATRICES:
            _USER_REST_MATRICES[obj.name] = obj.matrix_world.copy()
        if obj.parent != root:
            obj.parent = root
            obj.matrix_parent_inverse = Matrix.Identity(4)
            obj.matrix_local = _USER_REST_MATRICES[obj.name].copy()
    return root


def _user_id_prop_keys(obj: bpy.types.Object) -> list[str]:
    keys = []
    for k in obj.keys():
        if k.startswith("_") or k in ("cycles", "glTF2"):
            continue
        keys.append(k)
    return keys


def _resolve_control_object(scene: bpy.types.Scene, spec: dict) -> bpy.types.Object | None:
    ctrl_name = (spec.get("control_object") or "").strip()
    if ctrl_name:
        obj = bpy.data.objects.get(ctrl_name)
        if obj is not None:
            return obj
    target = _resolve_transform_target(scene, spec, create_root_if_needed=False)
    if target is not None and _user_id_prop_keys(target):
        return target
    bridge_col = bpy.data.collections.get(BRIDGE_COLLECTION)
    bridge_names = set(bridge_col.all_objects.keys()) if bridge_col is not None else set()
    for obj in scene.objects:
        if obj.name in bridge_names or obj.name.startswith("_EC_Bridge_"):
            continue
        if obj.type in ("EMPTY", "ARMATURE") and _user_id_prop_keys(obj):
            return obj
    return target


def _coerce_control_value(val):
    if isinstance(val, dict) and "kind" in val:
        kind = val["kind"]
        raw = val.get("value")
        if kind == "bool":
            return bool(raw)
        if kind == "int":
            return int(round(float(raw))) if isinstance(raw, (int, float)) else int(raw)
        if kind == "float":
            return float(raw)
        if kind in ("vec3", "color") and isinstance(raw, list):
            return [float(x) for x in raw]
        return str(raw)
    return val


_ALLOWED_RNA_COLLECTIONS = frozenset({
    "objects",
    "meshes",
    "materials",
    "lights",
    "cameras",
    "collections",
    "worlds",
    "scenes",
    "shape_keys",
    "node_groups",
})


def _split_rna_segments(data_path: str) -> list[tuple[str, str]]:
    """Parse a dot/bracket RNA path like `modifiers[\"Subsurf\"].levels` safely without eval."""
    segs: list[tuple[str, str]] = []
    i = 0
    n = len(data_path)
    while i < n:
        if data_path[i] == ".":
            i += 1
            continue
        if data_path[i] == "[":
            end = data_path.find("]", i + 1)
            if end == -1:
                return []
            raw = data_path[i + 1 : end].strip()
            if (raw.startswith('"') and raw.endswith('"')) or (raw.startswith("'") and raw.endswith("'")):
                segs.append(("key", raw[1:-1]))
            else:
                segs.append(("index", raw))
            i = end + 1
        else:
            start = i
            while i < n and data_path[i] not in ".[":
                i += 1
            name = data_path[start:i].strip()
            if name:
                segs.append(("attr", name))
    return segs


def _assign_id_prop(owner, key: str, coerced) -> bool:
    cur = owner[key]
    if isinstance(cur, bool):
        owner[key] = bool(coerced)
    elif isinstance(cur, int) and not isinstance(cur, bool):
        owner[key] = int(round(float(coerced))) if isinstance(coerced, (int, float)) else int(coerced)
    elif isinstance(cur, float):
        owner[key] = float(coerced)
    elif hasattr(cur, "__len__") and not isinstance(cur, str) and isinstance(coerced, list):
        m = min(len(cur), len(coerced))
        for idx in range(m):
            cur[idx] = float(coerced[idx])
    else:
        owner[key] = coerced
    return True


_TRANSFORM_DATA_PATHS = frozenset({
    "location",
    "rotation_euler",
    "rotation_quaternion",
    "rotation_axis_angle",
    "scale",
    "delta_location",
    "delta_rotation_euler",
    "delta_rotation_quaternion",
    "delta_scale",
})


def _iter_action_fcurves(action):
    """Yield F-Curves from either Blender 4.x flat Actions or Blender 5.x layered Actions."""
    if action is None:
        return
    if hasattr(action, "fcurves"):
        for fc in action.fcurves:
            yield fc
    if hasattr(action, "layers"):
        for layer in action.layers:
            for strip in getattr(layer, "strips", ()):
                for cb in getattr(strip, "channelbags", ()):
                    for fc in getattr(cb, "fcurves", ()):
                        yield fc


def _mute_anim_paths(id_block, data_paths: set[str] | frozenset[str]) -> list[tuple[object, bool]]:
    """Temporarily mute Action F-Curves, NLA strip F-Curves, and drivers on `id_block`."""
    if id_block is None or not data_paths:
        return []
    ad = getattr(id_block, "animation_data", None)
    if ad is None:
        return []
    saved: list[tuple[object, bool]] = []
    seen: set[int] = set()

    def _mute_curve(curve):
        if getattr(curve, "data_path", None) not in data_paths:
            return
        try:
            ptr = curve.as_pointer()
        except Exception:
            ptr = id(curve)
        if ptr in seen:
            return
        seen.add(ptr)
        old = bool(getattr(curve, "mute", False))
        saved.append((curve, old))
        if not old:
            curve.mute = True

    if getattr(ad, "action", None) is not None:
        for fc in _iter_action_fcurves(ad.action):
            _mute_curve(fc)
    for track in getattr(ad, "nla_tracks", ()):
        for strip in getattr(track, "strips", ()):
            act = getattr(strip, "action", None)
            if act is not None:
                for fc in _iter_action_fcurves(act):
                    _mute_curve(fc)
    for drv in getattr(ad, "drivers", ()):
        _mute_curve(drv)
    return saved


def _restore_muted_fcurves(saved: list[tuple[object, bool]]) -> None:
    """Restore previously muted F-Curves/drivers saved by `_mute_anim_paths`."""
    for curve, old_mute in saved:
        try:
            curve.mute = old_mute
        except (ReferenceError, AttributeError):
            pass


def _apply_rna_path(col_name: str, id_name: str, data_path: str, coerced, muted_out: list | None = None) -> bool:
    if col_name not in _ALLOWED_RNA_COLLECTIONS:
        return False
    col = getattr(bpy.data, col_name, None)
    if col is None:
        return False
    root = col.get(id_name)
    if root is None:
        return False
    segs = _split_rna_segments(data_path)
    if not segs:
        return False
    cur = root
    for kind, tok in segs[:-1]:
        try:
            if kind == "attr":
                cur = getattr(cur, tok)
            elif kind == "key":
                cur = cur[tok]
            else:
                cur = cur[int(tok)]
        except (AttributeError, KeyError, IndexError, TypeError, ValueError):
            return False
    last_kind, last_tok = segs[-1]
    if muted_out is not None:
        muted_out.extend(_mute_anim_paths(root, {data_path}))
    try:
        if last_kind == "attr":
            existing = getattr(cur, last_tok)
            if isinstance(existing, bool):
                setattr(cur, last_tok, bool(coerced))
            elif isinstance(existing, int) and not isinstance(existing, bool):
                setattr(cur, last_tok, int(round(float(coerced))) if isinstance(coerced, (int, float)) else int(coerced))
            elif isinstance(existing, float):
                setattr(cur, last_tok, float(coerced))
            elif hasattr(existing, "__len__") and not isinstance(existing, str) and isinstance(coerced, list):
                m = min(len(existing), len(coerced))
                for idx in range(m):
                    existing[idx] = float(coerced[idx])
            else:
                setattr(cur, last_tok, coerced)
        elif last_kind == "key":
            _assign_id_prop(cur, last_tok, coerced)
        else:
            idx = int(last_tok)
            cur[idx] = float(coerced) if isinstance(coerced, (int, float)) else coerced
        if hasattr(root, "update_tag"):
            root.update_tag()
        return True
    except (AttributeError, KeyError, IndexError, TypeError, ValueError):
        return False


def _apply_custom_props(scene: bpy.types.Scene, spec: dict, muted_out: list | None = None) -> bool:
    props = spec.get("custom_props") or {}
    if not props:
        return False
    ctrl = _resolve_control_object(scene, spec)
    changed = False
    for key, val in props.items():
        coerced = _coerce_control_value(val)
        try:
            if key.startswith("shapekey:"):
                parts = key.split(":", 2)
                if len(parts) != 3:
                    continue
                _, obj_name, kb_name = parts
                obj = bpy.data.objects.get(obj_name)
                if obj is None or obj.data is None or not getattr(obj.data, "shape_keys", None):
                    continue
                sk = obj.data.shape_keys
                kb = sk.key_blocks.get(kb_name)
                if kb is None:
                    continue
                if muted_out is not None:
                    muted_out.extend(_mute_anim_paths(sk, {f'key_blocks["{kb_name}"].value'}))
                kb.value = float(coerced)
                sk.update_tag()
                obj.update_tag()
                changed = True
                continue
            if key.startswith("prop:"):
                parts = key.split(":", 2)
                if len(parts) != 3:
                    continue
                _, obj_name, prop_name = parts
                obj = bpy.data.objects.get(obj_name)
                if obj is None or prop_name not in obj:
                    continue
                if muted_out is not None:
                    muted_out.extend(_mute_anim_paths(obj, {f'["{prop_name}"]'}))
                _assign_id_prop(obj, prop_name, coerced)
                obj.update_tag()
                changed = True
                continue
            if key.startswith("visible:"):
                obj_name = key[len("visible:") :]
                obj = bpy.data.objects.get(obj_name)
                if obj is None:
                    continue
                if muted_out is not None:
                    muted_out.extend(_mute_anim_paths(obj, {"hide_viewport", "hide_render"}))
                vis = bool(coerced)
                obj.hide_viewport = not vis
                obj.hide_render = not vis
                obj.update_tag()
                changed = True
                continue
            if key.startswith("modifier:"):
                parts = key.split(":", 3)
                if len(parts) != 4:
                    continue
                _, obj_name, mod_name, prop_name = parts
                obj = bpy.data.objects.get(obj_name)
                if obj is None:
                    continue
                mod = obj.modifiers.get(mod_name)
                if mod is None:
                    continue
                if muted_out is not None:
                    muted_out.extend(
                        _mute_anim_paths(
                            obj,
                            {
                                f'modifiers["{mod_name}"].{prop_name}',
                                f'modifiers["{mod_name}"]["{prop_name}"]',
                            },
                        )
                    )
                if prop_name in mod:
                    _assign_id_prop(mod, prop_name, coerced)
                elif hasattr(mod, prop_name):
                    existing = getattr(mod, prop_name)
                    if isinstance(existing, bool):
                        setattr(mod, prop_name, bool(coerced))
                    elif isinstance(existing, int) and not isinstance(existing, bool):
                        setattr(mod, prop_name, int(round(float(coerced))) if isinstance(coerced, (int, float)) else int(coerced))
                    elif isinstance(existing, float):
                        setattr(mod, prop_name, float(coerced))
                    else:
                        setattr(mod, prop_name, coerced)
                else:
                    continue
                obj.update_tag()
                changed = True
                continue
            if key.startswith("rna:"):
                parts = key.split(":", 3)
                if len(parts) != 4:
                    continue
                _, col_name, id_name, data_path = parts
                if _apply_rna_path(col_name, id_name, data_path, coerced, muted_out=muted_out):
                    changed = True
                continue
            # Legacy bare control-object custom property key.
            if ctrl is None or key not in ctrl:
                continue
            if muted_out is not None:
                muted_out.extend(_mute_anim_paths(ctrl, {f'["{key}"]'}))
            _assign_id_prop(ctrl, key, coerced)
            ctrl.update_tag()
            changed = True
        except (TypeError, ValueError, AttributeError, KeyError):
            continue
    if changed and bpy.context.view_layer is not None:
        bpy.context.view_layer.update()
    return changed


def _describe_id_prop(owner, k: str) -> dict | None:
    try:
        raw = owner[k]
    except (KeyError, TypeError):
        return None
    if isinstance(raw, dict) or hasattr(raw, "keys"):
        return None
    meta = {}
    try:
        ui = owner.id_properties_ui(k)
        meta = ui.as_dict() if ui is not None else {}
    except (TypeError, KeyError, AttributeError):
        meta = {}
    subtype = str(meta.get("subtype") or "").upper()
    desc = {
        "name": k,
        "min": meta.get("min"),
        "max": meta.get("max"),
        "soft_min": meta.get("soft_min"),
        "soft_max": meta.get("soft_max"),
    }
    if isinstance(raw, bool):
        desc["kind"] = "bool"
        desc["value"] = raw
    elif isinstance(raw, int):
        desc["kind"] = "int"
        desc["value"] = raw
    elif isinstance(raw, float):
        desc["kind"] = "float"
        desc["value"] = raw
    elif isinstance(raw, str):
        desc["kind"] = "string"
        desc["value"] = raw
    elif hasattr(raw, "__len__"):
        try:
            items = list(raw)
            if any(isinstance(x, (bool, str, bytes, dict)) for x in items):
                return None
            seq = [float(x) for x in items]
        except (TypeError, ValueError):
            return None
        if len(seq) == 4 and "COLOR" in subtype:
            desc["kind"] = "color"
            desc["value"] = seq
        elif len(seq) == 3 and "COLOR" in subtype:
            desc["kind"] = "color"
            desc["value"] = [seq[0], seq[1], seq[2], 1.0]
        elif len(seq) == 3:
            desc["kind"] = "vec3"
            desc["value"] = seq
        else:
            return None
    else:
        return None
    return desc


def _inspect_controls_op(req: dict, live_mode: bool) -> dict:
    blend_layers = []
    if req.get("blend_path"):
        blend_layers = [{"blend_path": req["blend_path"]}]
    _maybe_load_primary_blend(blend_layers, live_mode)
    scene = bpy.context.scene
    s_name = req.get("scene_name") or ""
    if s_name and s_name in bpy.data.scenes:
        scene = bpy.data.scenes[s_name]
    ctrl = _resolve_control_object(scene, req)
    bridge_col = bpy.data.collections.get(BRIDGE_COLLECTION)
    bridge_names = set(bridge_col.all_objects.keys()) if bridge_col is not None else set()

    shape_keys: list[dict] = []
    custom_props: list[dict] = []
    modifiers: list[dict] = []
    objects: list[dict] = []

    for obj in scene.objects:
        if obj.name in bridge_names or obj.name.startswith("_EC_Bridge_"):
            continue
        objects.append({
            "name": obj.name,
            "type": obj.type,
            "visible": not obj.hide_render,
            "binding": f"visible:{obj.name}",
        })
        if obj.type == "MESH" and obj.data is not None and getattr(obj.data, "shape_keys", None):
            kbs = list(obj.data.shape_keys.key_blocks)
            for idx, kb in enumerate(kbs):
                if idx == 0 and kb.name == "Basis":
                    continue
                shape_keys.append({
                    "binding": f"shapekey:{obj.name}:{kb.name}",
                    "label": f"{obj.name} · {kb.name}",
                    "object": obj.name,
                    "name": kb.name,
                    "kind": "float",
                    "value": float(kb.value),
                    "min": float(kb.slider_min),
                    "max": float(kb.slider_max),
                    "soft_min": float(kb.slider_min),
                    "soft_max": float(kb.slider_max),
                })
        for k in _user_id_prop_keys(obj):
            try:
                desc = _describe_id_prop(obj, k)
            except Exception:
                continue
            if desc is None:
                continue
            desc["binding"] = f"prop:{obj.name}:{k}"
            desc["label"] = f"{obj.name} · {k}"
            desc["object"] = obj.name
            custom_props.append(desc)
        for mod in getattr(obj, "modifiers", []):
            modifiers.append({
                "binding": f"modifier:{obj.name}:{mod.name}:show_render",
                "label": f"{obj.name} · {mod.name} (Render)",
                "object": obj.name,
                "modifier": mod.name,
                "name": "show_render",
                "kind": "bool",
                "value": bool(mod.show_render),
            })
            if mod.type == "NODES":
                for mk in mod.keys():
                    if mk.startswith("_") or mk.endswith("_attribute_name") or mk.endswith("_use_attribute"):
                        continue
                    try:
                        raw = mod[mk]
                    except (KeyError, TypeError):
                        continue
                    if isinstance(raw, bool):
                        kind, val = "bool", raw
                    elif isinstance(raw, int):
                        kind, val = "int", raw
                    elif isinstance(raw, float):
                        kind, val = "float", raw
                    else:
                        continue
                    modifiers.append({
                        "binding": f"modifier:{obj.name}:{mod.name}:{mk}",
                        "label": f"{obj.name} · {mod.name} · {mk}",
                        "object": obj.name,
                        "modifier": mod.name,
                        "name": mk,
                        "kind": kind,
                        "value": val,
                    })

    return {
        "ok": True,
        "scene": scene.name,
        "control_object": ctrl.name if ctrl is not None else "",
        "shape_keys": shape_keys,
        "custom_props": custom_props,
        "modifiers": modifiers,
        "objects": objects,
    }


def _inspect_props_op(req: dict, live_mode: bool) -> dict:
    blend_layers = []
    if req.get("blend_path"):
        blend_layers = [{"blend_path": req["blend_path"]}]
    _maybe_load_primary_blend(blend_layers, live_mode)
    scene = bpy.context.scene
    s_name = req.get("scene_name") or ""
    if s_name and s_name in bpy.data.scenes:
        scene = bpy.data.scenes[s_name]
    ctrl = _resolve_control_object(scene, req)
    if ctrl is None:
        return {"ok": True, "object": "", "props": []}
    out = []
    for k in _user_id_prop_keys(ctrl):
        try:
            desc = _describe_id_prop(ctrl, k)
        except Exception:
            continue
        if desc is None:
            continue
        out.append(desc)
    return {"ok": True, "object": ctrl.name, "props": out}


def _apply_primary_transform(
    scene: bpy.types.Scene,
    primary: dict,
    comp_w: float,
    comp_h: float,
    unit_scale: float,
    muted_out: list | None = None,
) -> Matrix:
    global _ACTIVE_TRANSFORM_TARGET_NAME, _LAST_EC_PUSHED_MATRIX
    mode = primary.get("transform_mode") or "InverseCamera"
    if mode == "TransformObject":
        origin_shift = _origin_shift_bl(comp_w, comp_h, unit_scale)
        target = _resolve_transform_target(scene, primary, create_root_if_needed=True)
        if target is not None:
            if muted_out is not None:
                muted_out.extend(_mute_anim_paths(target, _TRANSFORM_DATA_PATHS))
            m_obj_bl = origin_shift @ _ec_matrix_to_bl(primary["world_matrix_ec"], unit_scale)
            target.matrix_world = m_obj_bl
            _ACTIVE_TRANSFORM_TARGET_NAME = target.name
            _LAST_EC_PUSHED_MATRIX = _mat4_to_rows(m_obj_bl)
        return origin_shift
    _ACTIVE_TRANSFORM_TARGET_NAME = None
    _LAST_EC_PUSHED_MATRIX = None
    m_primary = _ec_matrix_to_bl(primary["world_matrix_ec"], unit_scale)
    return m_primary.inverted_safe()


def get_tracked_transform() -> tuple[str | None, list[list[float]] | None]:
    if not _ACTIVE_TRANSFORM_TARGET_NAME:
        return (None, None)
    obj = bpy.data.objects.get(_ACTIVE_TRANSFORM_TARGET_NAME)
    if obj is None:
        return (None, None)
    return (obj.name, _mat4_to_rows(obj.matrix_world))


def _maybe_load_primary_blend(blend_layers: list[dict], live_mode: bool) -> None:
    global _LOADED_BLEND_PATH, _LOADED_BLEND_MTIME, _ENV_TEX_CACHE
    if live_mode:
        return
    if not blend_layers:
        if _LOADED_BLEND_PATH is not None:
            _TEX_CACHE.clear()
            _SECONDARY_CACHE.clear()
            _USER_REST_MATRICES.clear()
            _ENV_TEX_CACHE = None
            bpy.ops.wm.read_factory_settings(use_empty=True)
            _LOADED_BLEND_PATH = None
            _LOADED_BLEND_MTIME = None
        return
    path = blend_layers[0]["blend_path"]
    if not path or not os.path.exists(path):
        return
    mtime = os.path.getmtime(path)
    if _LOADED_BLEND_PATH != path or _LOADED_BLEND_MTIME != mtime:
        _TEX_CACHE.clear()
        _SECONDARY_CACHE.clear()
        _USER_REST_MATRICES.clear()
        _ENV_TEX_CACHE = None
        bpy.ops.wm.open_mainfile(filepath=path, load_ui=False)
        try:
            if bpy.context.mode != "OBJECT" and bpy.context.active_object is not None:
                bpy.ops.object.mode_set(mode="OBJECT")
        except Exception:
            pass
        _LOADED_BLEND_PATH = path
        _LOADED_BLEND_MTIME = mtime


def _get_or_create_clay_material(ao_distance: float) -> bpy.types.Material:
    name = "_EC_Clay_Mat"
    mat = bpy.data.materials.get(name)
    if mat is None:
        mat = bpy.data.materials.new(name)
    mat.use_nodes = True
    nt = mat.node_tree
    nt.nodes.clear()
    out = nt.nodes.new("ShaderNodeOutputMaterial")
    out.location = (640, 0)

    geom = nt.nodes.new("ShaderNodeNewGeometry")
    geom.location = (-520, 120)
    vt = nt.nodes.new("ShaderNodeVectorTransform")
    vt.vector_type = "NORMAL"
    vt.convert_from = "WORLD"
    vt.convert_to = "CAMERA"
    vt.location = (-320, 120)
    nt.links.new(geom.outputs["Normal"], vt.inputs["Vector"])

    dot = nt.nodes.new("ShaderNodeVectorMath")
    dot.operation = "DOT_PRODUCT"
    # Normalized studio key direction in camera space.
    dot.inputs[1].default_value = (0.35, 0.55, 0.75)
    dot.location = (-120, 120)
    nt.links.new(vt.outputs["Vector"], dot.inputs[0])

    mr = nt.nodes.new("ShaderNodeMapRange")
    mr.clamp = True
    mr.inputs["From Min"].default_value = -1.0
    mr.inputs["From Max"].default_value = 1.0
    mr.inputs["To Min"].default_value = 0.35
    mr.inputs["To Max"].default_value = 0.95
    mr.location = (60, 120)
    nt.links.new(dot.outputs["Value"], mr.inputs["Value"])

    ao = nt.nodes.new("ShaderNodeAmbientOcclusion")
    ao.samples = 4
    ao.inputs["Distance"].default_value = max(0.05, float(ao_distance))
    ao.location = (-120, -140)

    ao_mr = nt.nodes.new("ShaderNodeMapRange")
    ao_mr.clamp = True
    ao_mr.inputs["From Min"].default_value = 0.0
    ao_mr.inputs["From Max"].default_value = 1.0
    ao_mr.inputs["To Min"].default_value = 0.68
    ao_mr.inputs["To Max"].default_value = 1.0
    ao_mr.location = (60, -140)
    nt.links.new(ao.outputs["AO"], ao_mr.inputs["Value"])

    mul1 = nt.nodes.new("ShaderNodeMath")
    mul1.operation = "MULTIPLY"
    mul1.location = (240, 0)
    nt.links.new(mr.outputs["Result"], mul1.inputs[0])
    nt.links.new(ao_mr.outputs["Result"], mul1.inputs[1])

    mul2 = nt.nodes.new("ShaderNodeMath")
    mul2.operation = "MULTIPLY"
    mul2.inputs[1].default_value = 0.78
    mul2.location = (380, 0)
    nt.links.new(mul1.outputs["Value"], mul2.inputs[0])

    emit = nt.nodes.new("ShaderNodeEmission")
    emit.inputs["Strength"].default_value = 1.0
    emit.location = (500, 0)
    nt.links.new(mul2.outputs["Value"], emit.inputs["Color"])
    nt.links.new(emit.outputs["Emission"], out.inputs["Surface"])
    return mat


def _apply_clay_override(scene: bpy.types.Scene, ao_distance: float) -> list[tuple[bpy.types.Mesh, list]]:
    clay_mat = _get_or_create_clay_material(ao_distance)
    saved: list[tuple[bpy.types.Mesh, list]] = []
    seen_meshes: set[str] = set()
    for obj in scene.objects:
        if obj.type != "MESH" or obj.data is None:
            continue
        if obj.name.startswith("_EC_Bridge_Card_"):
            continue
        mesh = obj.data
        if mesh.name in seen_meshes:
            continue
        # Skip meshes whose sole material is already an EffectCraft card material.
        if mesh.materials and all(m is not None and m.name.startswith("_EC_Mat_") for m in mesh.materials):
            continue
        seen_meshes.add(mesh.name)
        orig = list(mesh.materials)
        saved.append((mesh, orig))
        mesh.materials.clear()
        mesh.materials.append(clay_mat)
    return saved


def _restore_clay_override(saved: list[tuple[bpy.types.Mesh, list]]) -> None:
    for mesh, orig in saved:
        try:
            mesh.materials.clear()
            for m in orig:
                mesh.materials.append(m)
        except Exception:
            pass


def _handle_request_inner(req: dict, live_mode: bool) -> dict:
    op = req.get("op")
    if op == "ping":
        return {"ok": True, "version": list(bpy.app.version), "live": live_mode}
    if op == "status":
        t_name, t_mat = get_tracked_transform()
        return {"ok": True, "version": list(bpy.app.version), "live": live_mode, "transform_target": t_name, "transform_matrix_bl": t_mat}
    if op == "shutdown":
        return {"ok": True, "shutdown": True}
    if op == "inspect_props":
        return _inspect_props_op(req, live_mode)
    if op == "inspect_controls":
        return _inspect_controls_op(req, live_mode)
    if op == "sync_transform":
        blend_layers = req.get("blend_layers") or []
        scene = bpy.context.scene
        if blend_layers and blend_layers[0].get("scene_name"):
            s_name = blend_layers[0]["scene_name"]
            if s_name in bpy.data.scenes:
                scene = bpy.data.scenes[s_name]
        col = _get_or_create_bridge_collection(scene, live_mode=live_mode)
        unit_scale = float(req.get("unit_scale", 0.01))
        comp_w = float(req.get("comp_width", 1920.0))
        comp_h = float(req.get("comp_height", 1080.0))
        old_cam = scene.camera
        try:
            if blend_layers:
                primary = blend_layers[0]
                fps = float(req.get("fps", 24.0))
                target_frame = max(0, int(round(float(primary.get("time_sec", 0.0)) * fps)) + 1)
                if scene.frame_current != target_frame:
                    scene.frame_set(target_frame)
                inv_primary = _apply_primary_transform(scene, primary, comp_w, comp_h, unit_scale)
                _apply_custom_props(scene, primary)
            else:
                inv_primary = Matrix.Identity(4)
            if req.get("camera"):
                _sync_camera(scene, col, req["camera"], inv_primary, live_mode=live_mode, set_active=not live_mode)
            if bpy.context.view_layer is not None:
                bpy.context.view_layer.update()
        finally:
            if live_mode:
                if scene.camera != old_cam:
                    scene.camera = old_cam
                if bpy.context.view_layer is not None:
                    bpy.context.view_layer.update()
        return {"ok": True, "synced": True, "live": live_mode}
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

    col = _get_or_create_bridge_collection(scene, live_mode=live_mode)
    unit_scale = float(req.get("unit_scale", 0.01))
    comp_w = float(req.get("comp_width", 1920.0))
    comp_h = float(req.get("comp_height", 1080.0))

    old_cam = scene.camera
    old_frame = scene.frame_current
    old_world = None
    world_swapped = False
    muted_anim: list[tuple[object, bool]] = []

    if blend_layers:
        primary = blend_layers[0]
        fps = float(req.get("fps", 24.0))
        frame = int(round(float(primary.get("time_sec", 0.0)) * fps)) + 1
        scene.frame_set(max(0, frame))
        inv_primary = _apply_primary_transform(scene, primary, comp_w, comp_h, unit_scale, muted_out=muted_anim)
        _apply_custom_props(scene, primary, muted_out=muted_anim)
        if bpy.context.view_layer is not None:
            bpy.context.view_layer.update()
    else:
        inv_primary = Matrix.Identity(4)

    keep = set()
    if bpy.data.objects.get(BRIDGE_TRANSFORM_ROOT) is not None:
        keep.add(BRIDGE_TRANSFORM_ROOT)
    clay_mode = bool(req.get("clay_mode", False))
    keep.add(_sync_camera(scene, col, req["camera"], inv_primary, live_mode=live_mode))
    if not clay_mode:
        keep.update(_sync_lights(col, req.get("lights") or [], inv_primary, live_mode=live_mode))
    keep.update(_sync_cards(col, req.get("ec_cards") or [], unit_scale, inv_primary, live_mode=live_mode))
    keep.update(_sync_secondary_blends(col, blend_layers, unit_scale, inv_primary))
    _clear_unused_bridge_objects(col, keep)

    if not clay_mode:
        swapped_world = _sync_world(scene, req.get("world"))
        if swapped_world is not None:
            old_world = swapped_world
            world_swapped = True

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

    old_shading = None
    old_render_aa = None
    if hasattr(scene, "display"):
        old_render_aa = getattr(scene.display, "render_aa", None)
        if hasattr(scene.display, "shading"):
            sh = scene.display.shading
            old_shading = (
                getattr(sh, "light", None),
                getattr(sh, "color_type", None),
                tuple(getattr(sh, "single_color", (0.8, 0.8, 0.8))),
                getattr(sh, "show_cavity", None),
                getattr(sh, "show_shadows", None),
            )

    samples = max(1, int(req.get("samples", 16)))
    out_path = req["out_path"]
    ec_cards = req.get("ec_cards") or []
    clay_saved: list[tuple[bpy.types.Mesh, list]] = []
    if clay_mode and not ec_cards:
        try:
            scene.render.engine = "BLENDER_WORKBENCH"
        except TypeError:
            scene.render.engine = "BLENDER_EEVEE"
        if hasattr(scene, "display"):
            if hasattr(scene.display, "render_aa"):
                try:
                    scene.display.render_aa = "FXAA"
                except (TypeError, ValueError):
                    pass
            if hasattr(scene.display, "shading"):
                sh = scene.display.shading
                for attr, val in (
                    ("light", "STUDIO"),
                    ("color_type", "SINGLE"),
                    ("single_color", (0.78, 0.78, 0.78)),
                    ("show_cavity", True),
                    ("show_shadows", False),
                ):
                    if hasattr(sh, attr):
                        try:
                            setattr(sh, attr, val)
                        except (TypeError, ValueError):
                            pass
    elif clay_mode and ec_cards:
        # Render Blender models with studio clay shader while keeping EC 3D cards on their
        # own self-emissive + alpha materials unaffected by clay mode.
        scene.render.engine = "BLENDER_EEVEE"
        clay_saved = _apply_clay_override(scene, float(req.get("ao_distance", 1.5)))
        if hasattr(scene, "eevee"):
            scene.eevee.taa_render_samples = min(samples, 4)
    else:
        engine = "CYCLES" if req.get("engine") == "Cycles" else "BLENDER_EEVEE"
        try:
            scene.render.engine = engine
        except TypeError:
            scene.render.engine = "BLENDER_EEVEE"
    scene.render.resolution_x = int(req["width"])
    scene.render.resolution_y = int(req["height"])
    scene.render.resolution_percentage = 100
    scene.render.film_transparent = True
    if not clay_mode and scene.render.engine == "BLENDER_EEVEE" and hasattr(scene, "eevee"):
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
    elif not clay_mode and scene.render.engine == "CYCLES" and hasattr(scene, "cycles"):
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
        if clay_saved:
            _restore_clay_override(clay_saved)
        _restore_muted_fcurves(muted_anim)
        if live_mode:
            scene.render.engine = old_engine
            if hasattr(scene, "display"):
                if old_render_aa is not None and hasattr(scene.display, "render_aa"):
                    try:
                        scene.display.render_aa = old_render_aa
                    except (TypeError, ValueError):
                        pass
                if old_shading is not None and hasattr(scene.display, "shading"):
                    sh = scene.display.shading
                    for attr, val in zip(("light", "color_type", "single_color", "show_cavity", "show_shadows"), old_shading):
                        if val is not None and hasattr(sh, attr):
                            try:
                                setattr(sh, attr, val)
                            except (TypeError, ValueError):
                                pass
            scene.render.resolution_x, scene.render.resolution_y = old_rx, old_ry
            scene.render.resolution_percentage = old_pct
            scene.render.film_transparent = old_transp
            scene.render.image_settings.file_format = old_fmt
            scene.render.image_settings.color_mode = old_cm
            scene.render.image_settings.color_depth = old_cd
            if hasattr(scene.render.image_settings, "exr_codec"):
                scene.render.image_settings.exr_codec = old_codec
            scene.render.filepath = old_fp
            scene.camera = old_cam
            scene.frame_set(old_frame)
            if world_swapped:
                scene.world = old_world
            if bpy.context.view_layer is not None:
                bpy.context.view_layer.update()

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return {"ok": True, "out_path": out_path, "ms": round(elapsed_ms, 2), "live": live_mode}


def handle_request(req: dict, live_mode: bool = False) -> dict:
    global _IN_EC_REQUEST
    _IN_EC_REQUEST = True
    try:
        return _handle_request_inner(req, live_mode)
    finally:
        _IN_EC_REQUEST = False
