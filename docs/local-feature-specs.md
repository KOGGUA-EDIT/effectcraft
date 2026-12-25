# Local Feature Specs & Future Migration Guide (`local/full-v0.26`)

This document records every custom/fork feature ported onto EffectCraft `v0.26.0` (`origin/main` @ `43bdbfdff`) on branch `local/full-v0.26`.

When upstream moves the plug-in system into shared crates (`craft-libs`) or refactors the rendering/engine internals:
- **Low-coupling** features can be `git cherry-pick`ed directly onto the new base.
- **Medium-coupling** features need light hook-site adjustments in UI/ScriptUI glue.
- **High-coupling** features should be **re-wired against the new architecture using the ABI / serialization contracts and tests below**, rather than resolving large Git merge conflicts.

---

## Summary Table

| # | Feature | Commits on `local/full-v0.26` | Coupling Tier | Primary Touchpoints |
|---|---|---|---|---|
| 1 | Nested plug-in parameter groups (`twirl-down`) | `581f9aa78..b4bebf295` | **High** | `crates/effects/src/{lib,migrate,plugin}.rs`, `crates/plugin/src/tests.rs` |
| 2 | `Curve` parameter type & inline curve editor | `efb26b528`, `3df17e5f1` | **Medium** | `crates/effects/src/plugin.rs`, `crates/project/src/props.rs`, `crates/ui-egui/src/panels/effect_controls/rows.rs` |
| 3 | Viewer overlays (`ec_overlay`, `Arrow`, `linkedPoints`) | `0e2c3a627`, `18ca1ab6c`, `bd8fa1582` | **Medium–High** | `crates/effects/src/plugin.rs`, `crates/plugin/src/wasm.rs`, `crates/ui-egui/src/panels/effect_controls/viewer.rs` |
| 4 | Wasmtime (Cranelift + SIMD) & multi-core `ec_render_rows` | `9d12e446c`, `7adcb7931`, `b4b1df0f4` | **High** | `Cargo.toml`, `crates/plugin/Cargo.toml`, `crates/plugin/src/wasm.rs`, `crates/effects/src/plugin.rs` |
| 5 | Layer mask paths via `ec_set_masks` | `0ebd404d3`, `514fced61` | **High** | `crates/effects/src/plugin.rs`, `crates/plugin/src/wasm.rs`, `crates/plugin/src/tests.rs` |
| 6 | Single-mask parameter & `ec_set_mask` / `ec_mask_index` | `22f7504e0` | **High** | `crates/effects/src/plugin.rs`, `crates/plugin/src/wasm.rs`, `crates/plugin/src/tests.rs` |
| 7 | Native GPU ROI compositing, 2D culling & effect-stack ROI | `3ae3457d2` | **High** | `crates/render/src/{pipeline,layers,accel}.rs`, `crates/gpu/src/walk.rs`, `crates/effects/src/lib.rs` |
| 8 | ScriptUI `canvas` control & cached draw tessellation | `85feb46c6..c387f8b80` | **Medium** | `crates/engine/src/scriptui.rs`, `crates/script/src/scriptui.js`, `crates/ui-egui/src/panels/scriptui_view.rs` |
| 9 | ScriptUI mouse wheel & trackpad scroll/pinch events | `19b75b0e9`, `a86e18f4c` | **Medium** | `crates/engine/src/scriptui.rs`, `crates/script/src/scriptui.js`, `crates/ui-egui/src/panels/scriptui_view.rs` |
| 10 | ScriptUI external translation packs | `a5391daf1..e3d1f231f` | **Low** | `crates/ui-egui/src/i18n/scriptui.rs`, `crates/ui-egui/src/panels/scriptui_view.rs`, `crates/engine/src/scriptui.rs` |
| 11 | Bidirectional effect & plug-in parameter glossary | `f468f8953` | **Low** | `crates/ui-egui/src/i18n/effect_params.rs`, `crates/ui-egui/src/panels/effect_controls/{rows,viewer}.rs` |
| 12 | Constrain Proportions distinct link/unlink glyphs | `16d4f5412`, `592307f73` | **Low** | `crates/ui-egui/src/icons.rs`, `crates/ui-egui/src/panels/{essential,properties,timeline}.rs` |
| 13 | `search_field` trailing clear (`×`) button | `f35441cfa` | **Low** | `crates/ui-egui/src/widgets.rs` |
| 14 | Classic soft-dark UI theme & subtle gradients | `HEAD` | **Low** | `crates/ui-egui/src/{theme,framework,header}.rs`, `crates/ui-egui/src/panels/effect_controls/panel.rs` |

---

## Detailed Contracts & Verification

### 1. Nested Plug-in Parameter Groups (PR #3751)
- **Contract**:
  - `PluginParam.group` accepts `/`-separated paths (e.g. `"Look/Ray Color"`), bounded by `MAX_GROUP_LEN` and `MAX_GROUP_DEPTH`.
  - Match ids sanitize each segment; non-ASCII segments encode uniquely (`uXXXX`) so distinct scripts do not collide.
  - `stored_key` and `migrate::upgrade_instance` fall back to legacy bare parameter ids and move upgraded parameters (including layer `Source` companions) into their nested `PropGroup`.
- **Verify**: `cargo test -p effectcraft-plugin grouped_parameters` and `cargo test -p effectcraft-effects`

### 2. `Curve` Parameter Type & Inline Editor
- **Contract**:
  - `PluginParamKind::Curve { default, rgb }` (`needs_v2()` = false, usable in API 1 & WASM).
  - Serialized as `Value::Str`: single-channel `"x,y x,y ..."` or 4-channel JSON `{"rgb":"...","red":"...","green":"...","blue":"..."}`.
  - Flattened into `256` (`CURVE_LUT_SAMPLES`) `f64` samples (`1024` for `rgb: true`) in `flatten_params`, and raw string in `flatten_texts`.
- **Verify**: `cargo test -p effectcraft-effects curve_param_flattens`

### 3. Viewer Overlays (`ec_overlay`, `Arrow`, `linkedPoints`)
- **Contract**:
  - Manifest flag `"overlay": true` requires WASM export `ec_overlay(params_ptr, nparams, time, layer_w, layer_h, out_ptr, out_cap) -> i32`, returning UTF-8 JSON `Vec<OverlayOp>` (`Polyline`, `Circle`, `Label`, `Arrow`) bounded by `MAX_OVERLAY_JSON` (256 KiB), `MAX_OVERLAY_OPS` (512), `MAX_OVERLAY_POINTS` (2048), and `OVERLAY_FUEL` (5M).
  - Manifest `"linkedPoints": [{ "when": "...", "sources": [...], "targets": [...], "weight": 1.0 }]` shifts target point parameters in the same undo merge group when a source point is dragged in the Composition viewer.
- **Verify**: `cargo test -p effectcraft-plugin wasm_plugin_overlay`

### 4. Wasmtime (Cranelift + SIMD) & Multi-core `ec_render_rows`
- **Contract**:
  - Replaces `wasmi` interpreter with shared `wasmtime::Engine` (fuel metering, SIMD `v128`, deterministic NaN canonicalization).
  - Optional export `ec_render_rows(pixels_ptr, width, band_height, params_ptr, nparams, time, scale, y0, y1) -> i32` + manifest `"margin": u32` enables Rayon row-band parallel rendering; Point parameter Y coordinates are translated into band-local rows.
- **Verify**: `cargo test -p effectcraft-plugin wasm_simd_and_parallel_row_bands`

### 5. Layer Mask Paths (`ec_set_masks`)
- **Contract**:
  - Optional export `ec_set_masks(masks_ptr: i32, masks_len: i32)` receives `[mask_count, (closed_0_or_1, inverted_0_or_1, point_count, x0, y0, ...), ...]` in buffer pixels before `ec_render` / `ec_render2`.
  - Host skips mask path collection when `ec_set_masks` is not exported.
- **Verify**: `cargo test -p effectcraft-plugin wasm_plugin_receives_layer_mask_paths`

### 6. Single-Mask Parameter & `ec_set_mask` / `ec_mask_index`
- **Contract**:
  - `PluginParamKind::Mask` (`"type": "mask"`, 1-based index, `0` = None).
  - Optional `ec_mask_index(params_ptr: i32, nparams: i32) -> i32` overrides which 1-based mask index to send (`<= 0` = None).
  - Optional `ec_set_mask(mask_ptr: i32, mask_len: i32)` receives `[closed, inverted, point_count, x0, y0, ...]` (or `mask_len == 0` when None/out of range) before render.
- **Verify**: `cargo test -p effectcraft-plugin single_mask`

### 7. Native GPU ROI Compositing, 2D Culling & Local Effect-Stack ROI
- **Contract**:
  - Clips off-screen 2D layers and crops local effect-stack intermediate buffers to the visible ROI when effects allow (`skips_cover_for`).
- **Verify**: `cargo test -p effectcraft-render roi`

### 8–9. ScriptUI `canvas` & Mouse Wheel / Trackpad Events
- **Contract**:
  - `canvas` control retains its draw list until `canvas.repaint()` or resize, caches tessellated shapes, and dispatches pointer events before painting.
  - Wheel/pinch events over listening controls emit `scriptui.mouse` (`deltaX`, `deltaY`, `deltaMode`, `ctrlKey`) and suppress outer dock `ScrollArea` scrolling.
- **Verify**: `cargo test -p effectcraft-script` and `cargo test -p effectcraft-ui-egui --test it ui_scriptui`

### 10–13. i18n & UI Polish
- **Contract**: Self-contained UI/i18n modules (`i18n/scriptui.rs`, `i18n/effect_params.rs`, `icons.rs`, `widgets.rs`).
- **Verify**: `cargo test -p effectcraft-ui-egui --lib`

### 14. Classic Soft-Dark UI Theme & Subtle Gradients
- **Contract**:
  - `theme::craft_theme_def(&Tokens)` builds and caches a `craft-design-theme` v1 `ThemeDef` from `Tokens` (soft dark surfaces `#121212`–`#232323`, rounded panel/button radii `6.0`/`4.0`) and passes it via `RootEnv::library_theme` in `framework.rs`, replacing the default `artcraft.json` industrial grey dock chrome.
  - `theme::gradient_rect` and `Tokens::grad_top` add subtle top-down gradients to the main header bar (`header.rs`) and effect control headers (`effect_controls/panel.rs`).
- **Verify**: `cargo test -p effectcraft-ui-egui --lib theme`

### 15. General-Purpose Plug-in Custom UI Canvas (`custom_ui`)
- **Contract**:
  - `ParamUi::CustomUi { height, expanded }` (`crates/project/src/props.rs`) and `PluginParamKind::CustomUi` (`crates/effects/src/plugin.rs`) expose an interactive Effect Controls canvas for both WASM (ABI 1/2) and native Rust plug-ins.
  - Supports RGBA8 pixel buffers (`ec_ui_pixels`), vector/gradient/GPU triangle-mesh primitives (`ec_ui_draw`, `UiDrawOp`), live frame histogram delivery (`ec_ui_set_histogram`), and pointer/wheel event callbacks returning parameter updates (`ec_ui_event`, `UiEvent` / `UiEventResponse`).
  - Rendered and cached in `crates/ui-egui/src/panels/effect_controls/custom_ui.rs`.
- **Verify**: `cargo test -p effectcraft-effects --lib plugin`, `cargo test -p effectcraft-plugin --features wasm`, `cargo check -p effectcraft-ui-egui -p effectcraft`

### 16. External UI Language Packs & Chinese UI Fixes
- **Contract**:
  - `crates/ui-egui/src/i18n/external.rs` loads `<settings>/Translations/<lang>.json` (supporting sectioned `ui` / `menus` / `effects` / `effectCategories` / `effectParams` or flat JSON, interned per file hash, with `{}` placeholder verification) and feeds translated characters to font fallback.
  - `i18n.exportTemplate` (and Settings ▸ General ▸ `Export Language Pack Template…`) exports a complete editable JSON template pre-filled with existing translations.
- **Verify**: `cargo test -p effectcraft-ui-egui --lib i18n`

### 17. Tier A Native Timeline Layer Groups (`Group Layers` / `Ungroup Layers`)
- **Contract**:
  - `Layer` carries `group_folder`, `group_collapsed`, `group_id` (`crates/project/src/layer.rs`), with depth/collapse/descendant helpers on `Comp` (`crates/project/src/comp.rs`).
  - `layer.group`, `layer.ungroup`, `layer.toggleGroupCollapse` (`crates/engine/src/cmd/layer/groups.rs`) create collapsible Null group folders with automatic parenting, transform compensation via `parent_fixes_for_comp` / `parent_fixes` (zero visual jump on group and ungroup), and switch cascading (`video`, `audio`, `solo`, `locked`).
  - `crates/ui-egui/src/panels/timeline.rs` hides collapsed descendants, indents grouped layers with label-colored guide bars aligned under the parent folder's left group-collapse chevron, and places the folder's own Transform/Effects twirl to its right.
- **Verify**: `cargo test -p effectcraft-project`, `cargo test -p effectcraft-engine --lib layer`, `cargo test -p effectcraft-ui-egui --lib i18n`

### 18. Windows Integrated Titlebar & Menu Bar
- **Contract**:
  - On Windows (`apps/effectcraft/src/main.rs`), the main window starts borderless (`.with_decorations(false)`) with `app.integrated_titlebar = true`.
  - `crates/ui-egui/src/app/frame.rs` renders a 30px gradient menu/title bar and handles 5px edge / 10px corner `ViewportCommand::BeginResize`.
  - `crates/ui-egui/src/menus/bar.rs` renders the document title right of `Help` (with `StartDrag` and double-click `Maximized` toggle) plus custom Minimize, Maximize/Restore, and Close caption buttons on the right.
- **Verify**: `cargo check -p effectcraft-ui-egui -p effectcraft`

### 19. Standalone Effect Manager Panel (`effectManager`)
- **Contract**:
  - `PanelKind::EffectManager` (`crates/ui-egui/src/dock.rs`, `crates/ui-egui/src/panels/effect_manager.rs`, `Window ▸ Effect Manager`) provides a standalone dockable 3-level effect & preset organizer mirroring Effects & Presets' row styling and drag-and-drop/double-click apply behavior.
  - **Auto Categories** mode keeps built-in EffectCraft categories flat at Level 1 while automatically grouping third-party plug-in categories sharing a vendor/suite prefix (e.g. `BCC *`, `Sapphire *`, `Red Giant *`, or shared multi-category tokens) under a Level-1 vendor folder with customizable order, rename, hide, category overrides, and JSON layout import/export persisted at `<settings>/effect_manager.json`.
  - **Custom** mode provides a fully user-defined 3-level folder tree (max depth 3) with create/subfolder/rename/reorder/delete, drag-and-drop effect/preset additions, and searchable effect picker.
- **Verify**: `cargo test -p effectcraft-ui-egui --lib effect_manager`, `cargo test -p effectcraft-ui-egui --lib i18n`, `cargo check -p effectcraft-ui-egui -p effectcraft`

### 20. Unified Blender 3D Renderer & Live Link
- **Contract**:
  - `Renderer::Blender3D` (`crates/project/src/comp.rs`), `FootageKind::Blender`, `LayerSource::Blender { item }`, `build::blender_options()`, `layer.newBlender`, `threeD.defaultRenderer = "blender"`, and 3-way 3D renderer selector in Composition Settings, Preferences, and Composition Viewer (`Classic 3D` / `Advanced 3D` / `Blender 3D` / `Blender 联动`).
  - Strictly gated on `top_comp.renderer == Renderer::Blender3D` (`crates/render/src/three_d/blender.rs`): Classic 3D and Advanced 3D compositions never invoke Blender even if `.blend` layers exist.
  - Unified 3D space (EC right-handed `(x, y, z)` → Blender `(x*s, z*s, -y*s)` with default `unitScale = 0.01`), recursive `collapse3d` precomp nesting, EC 3D cards/text/lights/cameras rendered in one Blender pass (EEVEE / Cycles, shadows, AO, reflections), and GPU adjustment layers composited above.
  - Dual-mode native bridge (`crates/host/src/blender.rs`, `tools/blender-bridge/{ec_blender_core.py,ec_blender_worker.py,effectcraft_live_addon.py}`): Live Link via Unix Domain Socket `/tmp/effectcraft-blender-live-<uid>.sock` (never port 9877) falling back to a resident headless Blender worker exchanging `/dev/shm` raw f32 card textures and uncompressed 16-bit half-float OpenEXR frames under a single mutex.
- **Verify**: `cargo test -p effectcraft-project --lib`, `cargo test -p effectcraft-engine --lib default_renderer`, `cargo test -p effectcraft-ui-egui --lib comp_settings`, `cargo test -p effectcraft-host --test it blender -- --nocapture`
