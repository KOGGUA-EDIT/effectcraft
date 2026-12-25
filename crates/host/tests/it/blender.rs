//! End-to-end verification of the unified Blender 3D renderer against a real Blender binary.
//!
//! Skips cleanly if `EFFECTCRAFT_BLENDER` is unset and `blender` is not on `PATH`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use effectcraft_engine::project::{ItemId, LayerId};
use effectcraft_engine::render::{Image, RenderOpts, Renderer};
use effectcraft_engine::time::{FrameRate, Tick};
use serde_json::json;

const SETUP_BLEND_PY: &str = r#"
import math, os, sys
import bpy

out_path = sys.argv[-1]
bpy.ops.wm.read_factory_settings(use_empty=True)

# Subtle studio world light so unlit sides aren't pure #000000.
world = bpy.data.worlds.new("StudioWorld")
bpy.context.scene.world = world
world.use_nodes = True
bg = world.node_tree.nodes.get("Background")
if bg:
    bg.inputs["Color"].default_value = (0.75, 0.82, 0.95, 1.0)
    bg.inputs["Strength"].default_value = 0.45

# Matte gray ground plane to catch shadows from both Blender geometry and EC 3D cards.
bpy.ops.mesh.primitive_plane_add(size=18.0, location=(0.0, 0.0, -1.25))
plane = bpy.context.active_object
plane.name = "Ground"
pmat = bpy.data.materials.new("GroundMat")
pmat.use_nodes = True
bsdf = pmat.node_tree.nodes.get("Principled BSDF")
bsdf.inputs["Base Color"].default_value = (0.72, 0.72, 0.74, 1.0)
bsdf.inputs["Roughness"].default_value = 0.85
plane.data.materials.append(pmat)

# Red torus centered at origin, standing upright facing the camera so an angled EC card cuts right through it.
bpy.ops.mesh.primitive_torus_add(
    major_radius=1.1,
    minor_radius=0.32,
    major_segments=64,
    minor_segments=32,
    location=(0.0, 0.0, 0.0),
    rotation=(math.pi / 2.0, 0.0, 0.0),
)
torus = bpy.context.active_object
torus.name = "HeroTorus"
bpy.ops.object.shade_smooth()
tmat = bpy.data.materials.new("TorusMat")
tmat.use_nodes = True
tbsdf = tmat.node_tree.nodes.get("Principled BSDF")
tbsdf.inputs["Base Color"].default_value = (0.85, 0.12, 0.08, 1.0)
tbsdf.inputs["Metallic"].default_value = 0.35
tbsdf.inputs["Roughness"].default_value = 0.25
torus.data.materials.append(tmat)

# Key sun light from upper-left-front so both the torus and angled EC card catch light and cast shadows onto the ground.
bpy.ops.object.light_add(type="SUN", location=(-4.0, -4.0, 6.0), rotation=(math.radians(45.0), math.radians(-10.0), math.radians(-28.0)))
sun = bpy.context.active_object
sun.data.energy = 3.5
sun.data.color = (1.0, 0.96, 0.9)

bpy.ops.wm.save_as_mainfile(filepath=out_path)
print("SAVED_BLEND:", out_path)
"#;

fn find_blender() -> Option<String> {
    if let Ok(p) = std::env::var("EFFECTCRAFT_BLENDER")
        && !p.is_empty()
    {
        return Some(p);
    }
    let ok = Command::new("blender").arg("--version").output().ok()?.status.success();
    ok.then(|| "blender".to_string())
}

fn create_test_blend(blender: &str, dir: &Path) -> PathBuf {
    let blend = dir.join("hero_torus.blend");
    let script = dir.join("setup.py");
    std::fs::write(&script, SETUP_BLEND_PY).unwrap();
    let status =
        Command::new(blender).args(["--background", "--factory-startup", "--python"]).arg(&script).arg("--").arg(&blend).status().expect("run blender setup");
    assert!(status.success(), "blender setup failed");
    assert!(blend.exists(), "missing generated blend file");
    blend
}

fn create_asymmetric_card_png(dir: &Path) -> PathBuf {
    let path = dir.join("ec_card.png");
    let (w, h) = (256u32, 256u32);
    let mut img = image::RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let border = x < 12 || x >= w - 12 || y < 12 || y >= h - 12;
            let px = if border {
                [0, 0, 0, 0]
            } else if x < w / 2 && y < h / 2 {
                // Top-left: cyan
                [0, 220, 255, 255]
            } else if x >= w / 2 && y < h / 2 {
                // Top-right: yellow
                [255, 225, 0, 255]
            } else if x < w / 2 && y >= h / 2 {
                // Bottom-left: green
                [20, 220, 90, 255]
            } else {
                // Bottom-right: magenta with transparent center cutout
                let dx = x as i32 - (3 * w as i32 / 4);
                let dy = y as i32 - (3 * h as i32 / 4);
                if dx * dx + dy * dy < 24 * 24 { [0, 0, 0, 0] } else { [245, 50, 220, 255] }
            };
            img.put_pixel(x, y, image::Rgba(px));
        }
    }
    img.save(&path).unwrap();
    path
}

fn render_comp(s: &effectcraft_engine::Session, cid: ItemId, t: Tick) -> Image {
    let mut r = Renderer::new(&s.project, s.footage.as_ref(), RenderOpts::default());
    r.expr = s.expr.as_deref();
    r.comp_frame(cid, t)
}

fn save_png(img: &Image, path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut out = image::RgbaImage::new(img.width, img.height);
    for y in 0..img.height {
        for x in 0..img.width {
            let p = img.data[(y * img.width + x) as usize];
            let a = p[3].clamp(0.0, 1.0);
            let straight = if a > 1e-6 { [p[0] / a, p[1] / a, p[2] / a] } else { [0.0; 3] };
            let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            out.put_pixel(x, y, image::Rgba([to_u8(straight[0]), to_u8(straight[1]), to_u8(straight[2]), to_u8(a)]));
        }
    }
    out.save(path).unwrap();
}

fn mean_abs_diff(a: &Image, b: &Image) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let sum: f64 = a.data.iter().zip(b.data.iter()).map(|(p, q)| (0..4).map(|c| (p[c] - q[c]).abs() as f64).sum::<f64>() / 4.0).sum();
    sum / a.data.len() as f64
}

fn opaque_ratio(img: &Image) -> f64 {
    let n = img.data.iter().filter(|p| p[3] > 0.1).count();
    n as f64 / img.data.len() as f64
}

#[test]
fn unified_blender3d_fusion_nesting_and_adjustment_layer() {
    let Some(blender) = find_blender() else {
        eprintln!("skipping blender fusion test: blender not found");
        return;
    };
    let dir = tempfile::TempDir::new().unwrap();
    let blend = create_test_blend(&blender, dir.path());
    let card_png = create_asymmetric_card_png(dir.path());
    let scratch = PathBuf::from(
        std::env::var("EFFECTCRAFT_BLENDER_VERIFY_DIR")
            .unwrap_or_else(|_| "/home/koggua/.gemini/antigravity/brain/1cfd89cb-635a-43da-aa1a-7b629fa323c4/scratch".into()),
    );

    let mut s = effectcraft_host::headless_session();
    let comp_res =
        s.execute("comp.new", json!({"name": "Fusion", "width": 640, "height": 360, "frameRate": 24, "duration": 2.0, "renderer": "blender3d"})).unwrap();
    let cid = ItemId(comp_res["comp"].as_u64().unwrap());

    // 1) Add the .blend scene layer.
    let bl_res = s.execute("layer.newBlender", json!({"comp": cid.0, "path": blend.to_string_lossy()})).unwrap();
    let bl_lid = LayerId(bl_res["layer"].as_u64().unwrap());
    // Set modest samples for fast EEVEE preview.
    let _ = s.execute("prop.set", json!({"comp": cid.0, "layer": bl_lid.0, "path": "blenderOptions/samples", "value": 8}));

    // 2) Import asymmetric EC card PNG as a 3D layer cutting right through the torus at origin.
    let imp = s.execute("file.import", json!({"paths": [card_png.to_string_lossy()]})).unwrap();
    let card_item = imp["items"][0].as_u64().unwrap();
    let card_res = s.execute("layer.addItem", json!({"comp": cid.0, "item": card_item})).unwrap();
    let card_lid = LayerId(card_res["layer"].as_u64().unwrap());
    s.execute("layer.setSwitch", json!({"comp": cid.0, "layers": [card_lid.0], "switch": "threeD", "value": true})).unwrap();
    s.execute("prop.set", json!({"comp": cid.0, "layer": card_lid.0, "path": "transform/rotationY", "value": 52.0})).unwrap();
    s.execute("prop.set", json!({"comp": cid.0, "layer": card_lid.0, "path": "transform/scale", "value": [105.0, 105.0, 105.0]})).unwrap();
    // Enable shadow casting so the EC card casts a real shadow onto the Blender ground plane.
    s.execute("prop.set", json!({"comp": cid.0, "layer": card_lid.0, "path": "materialOptions/castsShadows", "value": 1})).unwrap();

    // 3) Elevated 3D camera pulled back so ground, shadows and torus/card intersection are fully framed.
    let cam_res = s.execute("layer.newCamera", json!({"comp": cid.0, "name": "Cam"})).unwrap();
    let cam_lid = LayerId(cam_res["layer"].as_u64().unwrap());
    s.execute("prop.set", json!({"comp": cid.0, "layer": cam_lid.0, "path": "transform/position", "value": [460.0, -140.0, -900.0]})).unwrap();
    s.execute("prop.set", json!({"comp": cid.0, "layer": cam_lid.0, "path": "transform/poi", "value": [320.0, 210.0, 0.0]})).unwrap();

    // Cold render (spawns resident Blender worker and loads .blend).
    let t0 = Instant::now();
    let base = render_comp(&s, cid, Tick::ZERO);
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(opaque_ratio(&base) > 0.2, "base fusion frame should have substantial visible content, got {}", opaque_ratio(&base));
    save_png(&base, &scratch.join("blender_fusion_base.png"));

    // Move camera slightly -> warm resident render!
    s.execute("prop.set", json!({"comp": cid.0, "layer": cam_lid.0, "path": "transform/position", "value": [120.0, -90.0, -860.0]})).unwrap();
    let t1 = Instant::now();
    let moved = render_comp(&s, cid, Tick::ZERO);
    let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let cam_diff = mean_abs_diff(&base, &moved);
    eprintln!("BLENDER_FUSION_TIMING cold_ms={cold_ms:.1} warm_ms={warm_ms:.1} cam_diff={cam_diff:.4}");
    assert!(cam_diff > 0.02, "moving EC camera must change unified Blender frame (diff={cam_diff})");
    save_png(&moved, &scratch.join("blender_fusion_moved_cam.png"));

    // Restore camera for adjustment layer test.
    s.execute("prop.set", json!({"comp": cid.0, "layer": cam_lid.0, "path": "transform/position", "value": [460.0, -140.0, -900.0]})).unwrap();
    let adj_res = s.execute("layer.newAdjustment", json!({"comp": cid.0, "name": "Grade"})).unwrap();
    let adj_lid = LayerId(adj_res["layer"].as_u64().unwrap());
    let fx_res = s.execute("effect.apply", json!({"comp": cid.0, "layers": [adj_lid.0], "effect": "ec.color.tint"})).unwrap();
    let _ = fx_res;
    s.execute("prop.set", json!({"comp": cid.0, "layer": adj_lid.0, "path": "effects/#1/black", "value": [0.02, 0.04, 0.25, 1.0]})).unwrap();
    s.execute("prop.set", json!({"comp": cid.0, "layer": adj_lid.0, "path": "effects/#1/white", "value": [0.25, 0.95, 1.0, 1.0]})).unwrap();
    let adj = render_comp(&s, cid, Tick::ZERO);
    let adj_diff = mean_abs_diff(&base, &adj);
    eprintln!("BLENDER_ADJ_DIFF diff={adj_diff:.4}");
    assert!(adj_diff > 0.05, "adjustment layer must transform unified Blender 3D frame (diff={adj_diff})");
    save_png(&adj, &scratch.join("blender_fusion_adj.png"));

    // 4) True 3D nesting via Collapse Transformations on a precomp holding the .blend layer.
    let inner_res = s.execute("comp.new", json!({"name": "InnerBlend", "width": 640, "height": 360, "frameRate": 24, "duration": 2.0})).unwrap();
    let inner_cid = ItemId(inner_res["comp"].as_u64().unwrap());
    s.execute("layer.newBlender", json!({"comp": inner_cid.0, "path": blend.to_string_lossy()})).unwrap();

    let outer_res =
        s.execute("comp.new", json!({"name": "OuterNest", "width": 640, "height": 360, "frameRate": 24, "duration": 2.0, "renderer": "blender3d"})).unwrap();
    let outer_cid = ItemId(outer_res["comp"].as_u64().unwrap());
    let pre_res = s.execute("layer.addItem", json!({"comp": outer_cid.0, "item": inner_cid.0})).unwrap();
    let pre_lid = LayerId(pre_res["layer"].as_u64().unwrap());
    s.execute("layer.setSwitch", json!({"comp": outer_cid.0, "layers": [pre_lid.0], "switch": "collapse", "value": true})).unwrap();
    s.execute("layer.setSwitch", json!({"comp": outer_cid.0, "layers": [pre_lid.0], "switch": "threeD", "value": true})).unwrap();
    s.execute("prop.set", json!({"comp": outer_cid.0, "layer": pre_lid.0, "path": "transform/position", "value": [460.0, 180.0, 0.0]})).unwrap();
    s.execute("prop.set", json!({"comp": outer_cid.0, "layer": pre_lid.0, "path": "transform/rotationY", "value": 38.0})).unwrap();
    // Add an EC card in the outer comp sharing the collapsed nested 3D space.
    let ocard_res = s.execute("layer.addItem", json!({"comp": outer_cid.0, "item": card_item})).unwrap();
    let ocard_lid = LayerId(ocard_res["layer"].as_u64().unwrap());
    s.execute("layer.setSwitch", json!({"comp": outer_cid.0, "layers": [ocard_lid.0], "switch": "threeD", "value": true})).unwrap();
    s.execute("prop.set", json!({"comp": outer_cid.0, "layer": ocard_lid.0, "path": "transform/position", "value": [240.0, 180.0, -40.0]})).unwrap();
    s.execute("prop.set", json!({"comp": outer_cid.0, "layer": ocard_lid.0, "path": "transform/rotationY", "value": -25.0})).unwrap();
    let ocam_res = s.execute("layer.newCamera", json!({"comp": outer_cid.0, "name": "OuterCam"})).unwrap();
    let ocam_lid = LayerId(ocam_res["layer"].as_u64().unwrap());
    s.execute("prop.set", json!({"comp": outer_cid.0, "layer": ocam_lid.0, "path": "transform/position", "value": [320.0, -30.0, -640.0]})).unwrap();
    s.execute("prop.set", json!({"comp": outer_cid.0, "layer": ocam_lid.0, "path": "transform/poi", "value": [320.0, 180.0, 0.0]})).unwrap();

    let nested = render_comp(&s, outer_cid, Tick::ZERO);
    let nest_diff = mean_abs_diff(&base, &nested);
    eprintln!("BLENDER_NEST_DIFF diff={nest_diff:.4}");
    assert!(opaque_ratio(&nested) > 0.2, "nested collapsed frame should be non-empty");
    assert!(nest_diff > 0.05, "nested collapsed transform must change frame");
    save_png(&nested, &scratch.join("blender_fusion_nested.png"));
    let _ = FrameRate::FPS_24;
}

#[test]
fn classic_and_advanced_3d_never_invoke_blender() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use effectcraft_engine::project::Footage;
    use effectcraft_engine::render::FootageSource;
    use effectcraft_engine::render::three_d::blender::{BlenderBackend, BlenderSceneRequest};

    struct CountingBackend(Arc<AtomicUsize>);
    impl BlenderBackend for CountingBackend {
        fn render_scene(&self, _req: &BlenderSceneRequest) -> Option<Image> {
            self.0.fetch_add(1, Ordering::SeqCst);
            None
        }
    }

    struct CountingFootage(CountingBackend);
    impl FootageSource for CountingFootage {
        fn frame(&self, _item: ItemId, _footage: &Footage, _t: Tick) -> Option<Arc<Image>> {
            None
        }
        fn blender_backend(&self) -> Option<&dyn BlenderBackend> {
            Some(&self.0)
        }
    }

    let dir = tempfile::TempDir::new().unwrap();
    let fake_blend = dir.path().join("scene.blend");
    std::fs::write(&fake_blend, b"BLENDER-v500").unwrap();

    let mut s = effectcraft_host::headless_session();
    let comp_res = s.execute("comp.new", json!({"name": "Isolated", "width": 160, "height": 90, "frameRate": 24, "duration": 1.0})).unwrap();
    let cid = ItemId(comp_res["comp"].as_u64().unwrap());
    s.execute("layer.newBlender", json!({"comp": cid.0, "path": fake_blend.to_string_lossy()})).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let footage = CountingFootage(CountingBackend(Arc::clone(&calls)));

    for renderer_id in ["classic3d", "advanced3d"] {
        s.execute("comp.renderer", json!({"comp": cid.0, "renderer": renderer_id})).unwrap();
        let img = Renderer::new(&s.project, &footage, RenderOpts::default()).comp_frame(cid, Tick::ZERO);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{renderer_id} must not invoke Blender backend");
        assert_eq!(opaque_ratio(&img), 0.0, "{renderer_id} must not draw Blender scene layers");
    }
}
