# EffectCraft (M) 与上游主版本完整差异清单

> **核对基准**
> - 当前分支：`local/effectcraft-m`（`Cargo.toml` 版本 `0.27.1`，远端目标分支：`KOGGUA-EDIT/effectcraft` 的 `effectcraft-m`）
> - 上游共同祖先（merge-base）：`dfa38e928`（2026-12-23，`sonarcloud: analyse every main commit instead of superseding queued runs`）
> - 对比范围：`dfa38e928..HEAD`（本分支相对上游领先 22 个提交，141 个文件变更；相对本地 `origin/main` `9cf323e00` 落后 75 个提交）
> - 本文件所有条目均基于实际 `git diff` 与代码检索核实；未接线或未包含在当前分支的旧条目单独列在文末。

---

## 一、总览表（逐项对照）

| # | 差异项 | 提交 | 类别 | 耦合度 | 接线状态 |
|---|---|---|---|---|---|
| 1 | `search_field` 尾部清空按钮（`×`） | `2568d77bc` | UI 小组件 | 低 | 已完成 |
| 2 | 时间轴内联 Luma/Alpha 与 Invert 轨道遮罩切换 | `00a73389b` | 时间轴 / 命令 | 低–中 | 已完成 |
| 3 | 时间轴行内重命名与备注输入框高度修复 | `79c835f48` | 时间轴修复 | 低 | 已完成 |
| 4 | 自定义工作区排序、溢出菜单与 Edit Workspaces 对话框 | `d2db5c03e`, `def11f05f` | 工作区 / UI | 中 | 已完成 |
| 5 | Constrain Proportions 约束比例双形态图标 | `f2091f621` | 图标 / UI | 低 | 已完成 |
| 6 | ScriptUI 外部翻译包（`Scripts/translations`） | `2e3949150` | ScriptUI / i18n | 低 | 已完成 |
| 7 | ScriptUI 鼠标滚轮与触控板滚动/捏合事件 | `cfc8f8724` | ScriptUI | 中 | 已完成 |
| 8 | ScriptUI `canvas` 缓存与绘制前指针事件分发 | `6ff41acae` | ScriptUI | 中 | 已完成 |
| 9 | 插件 `Curve` 参数类型与行内曲线编辑器 | `696947928` | 插件 / UI | 中 | 已完成 |
| 10 | 插件合成视图覆盖层（`ec_overlay`、`Arrow`、`linkedPoints`） | `15ac89e93` | 插件 / 视图 | 中–高 | 已完成 |
| 11 | 插件图层蒙版路径传递（`ec_set_masks`） | `92735138b` | 插件 ABI | 高 | 已完成 |
| 12 | 插件引擎切换 Wasmtime（Cranelift + SIMD）与多核 `ec_render_rows` | `23b5d6185` | 插件运行时 | 高 | 已完成 |
| 13 | EffectCraft (M) 通道标识与专属应用图标 | `ed30caf74` | 品牌 / 标识 | 低 | 已完成 |
| 14 | 文本动画器 Range Selector 扩展曲线、参数、镜像与 3 个菜单预设 | `ed30caf74` | 文本动画 / 预设 | 中 | 已完成 |
| 15 | Time Remap 按项目时间显示样式显示/编辑 + 标尺热区修复 | `ed30caf74` | 时间轴 | 中 | 已完成 |
| 16 | 通用插件自定义画布 `custom_ui` 与 `helper-host` 协议/弹出窗 | `ed30caf74` | 插件 ABI / UI | 高 | 已完成 |
| 17 | 独立 Effect Manager 面板（`Window > Effect Manager`） | `ed30caf74`, `def11f05f` | 面板 / 菜单 / i18n | 中 | 已完成 |
| 18 | 外部 UI 语言包（`<settings>/Translations/<lang>.json`）与效果参数词典 | `ed30caf74` | i18n / 设置 / 效果控件 | 低–中 | 已接线 |
| 19 | 经典软暗色主题（`effectcraft.classic`）、面板渐变开关与分组聚焦外框 | `ed30caf74`, `6ae6d73aa`, `def11f05f`, `33e9c9162` | 主题 / Dock | 低–中 | 已完成 |
| 20 | 始终播放根合成音频（`audio.playRootCompAudio`）与偏移播放时钟 | `ed30caf74`, `6569e4c0f` | 音频 / 播放 | 中 | 已完成 |
| 21 | 时间轴每层 Auto Proxy 自动代理开关、确认框与黄色斜条进度 | `fc4055ed5` | 代理 / 渲染 / UI | 高 | 已完成 |
| 22 | 统一 Blender 3D 渲染器、双模式桥与严格渲染器隔离 | `5db7b470e`, `6a77865e4` | 3D 渲染 / 桥接 | 高 | 已完成（Linux/macOS/Windows） |
| 23 | 合成视图底栏支持普通垂直滚轮横向滚动 | `388d62fae` | 合成视图 UI | 低 | 已完成 |
| 24 | 默认列宽下 3D Scale 约束比例按钮保持在 pick whip 左侧 | `5729db43d` | 时间轴布局修复 | 低 | 已完成 |

---

## 二、逐项详细说明

### 1. `search_field` 尾部清空按钮（`2568d77bc`）
- **区别**：给通用搜索框组件 `search_field` 增加右侧 `×` 清空按钮，有文本时显示并可一键清空。
- **文件**：`crates/ui-egui/src/widgets.rs`（+84 / -5 行）。

### 2. 时间轴内联 Luma/Alpha 与 Invert 轨道遮罩切换（`00a73389b`）
- **区别**：在 Timeline 的 Track Matte 列内直接提供 Alpha/Luma 与 Invert 图标开关及表头提示图形，并扩展对应命令逻辑。
- **文件**：`crates/engine/src/cmd/layer_menu.rs`、`crates/engine/src/tests/menu_cmds.rs`、`crates/ui-egui/src/panels/timeline.rs`。

### 3. 时间轴行内重命名与备注输入框高度修复（`79c835f48`）
- **区别**：新增 `row_text_edit` 辅助函数，把行内重命名和备注输入框高度限制在 19 px 行高内，避免被 `DefaultStyle` 的 22 px 最小交互高度撑出导致下方行遮挡裁剪。
- **文件**：`crates/ui-egui/src/panels/timeline.rs`、`crates/ui-egui/tests/it/ui_timeline_names.rs`。

### 4. 自定义工作区排序、溢出菜单与 Edit Workspaces 对话框（`d2db5c03e`、`def11f05f`）
- **区别**：
  - 顶栏右侧工作区栏支持自定义顺序（`workspace_order`）、显示数量（`workspace_bar_count`）与溢出菜单。
  - 新增 `Edit Workspaces` 对话框（拖动/调整顺序、显隐与管理已保存工作区）。
  - `def11f05f` 进一步加固该对话框的稳定性。
- **文件**：`crates/engine/src/cmd/frontend.rs`、`crates/ui-egui/src/app/window.rs`、`crates/ui-egui/src/dock.rs`、`crates/ui-egui/src/header.rs`、`crates/ui-egui/src/menus/frontend.rs`、`crates/ui-egui/src/panels/edit_workspaces.rs`、`crates/ui-egui/src/panels/dialogs.rs`、`crates/ui-egui/src/state.rs`、`crates/ui-egui/src/workspace_state.rs`（及 `legacy.rs` / `tests.rs`）、`crates/ui-egui/tests/it/ui_workspace_focus.rs`。

### 5. Constrain Proportions 约束比例双形态图标（`f2091f621`）
- **区别**：区分「已链接」与「已断开」两种锁链图标，并同步应用到时间轴、属性面板和基本图形面板。
- **文件**：`crates/ui-egui/src/icons.rs`、`crates/ui-egui/src/panels/essential.rs`、`crates/ui-egui/src/panels/properties.rs`、`crates/ui-egui/src/panels/timeline.rs`。

### 6. ScriptUI 外部翻译包（`2e3949150`）
- **区别**：支持从 `Scripts/translations` 读取显示期翻译包，仅替换 ScriptUI 窗口显示文本（标题与控件文案），保留下拉菜单分隔符身份与底层脚本值。
- **文件**：`crates/engine/src/scriptui.rs`、`crates/ui-egui/src/i18n.rs`、`crates/ui-egui/src/i18n/scriptui.rs`、`crates/ui-egui/src/panels/scriptui_view.rs`、`docs/plugins.md`。

### 7. ScriptUI 鼠标滚轮与触控板滚动/捏合事件（`cfc8f8724`）
- **区别**：监听滚动/捏合事件的 ScriptUI 控件可接收 `scriptui.mouse`（含 `deltaX`、`deltaY`、`deltaMode`、`ctrlKey`），并阻止外层 Dock 滚动区抢占事件。
- **文件**：`crates/engine/src/cmd/scripts.rs`、`crates/engine/src/scriptui.rs`、`crates/script/src/scriptui.js`、`crates/script/src/tests/ui_mouse.rs`、`crates/ui-egui/src/panels/scriptui_view.rs`。

### 8. ScriptUI `canvas` 缓存与绘制前指针事件分发（`6ff41acae`）
- **区别**：`canvas` 控件在重绘前保留绘制列表（`restore_kept_draws`）直至显式 `repaint()` 或尺寸变化，缓存三角化图形，并在绘制前分发指针事件。
- **文件**：`crates/engine/src/scriptui.rs`、`crates/script/src/scriptui.js`、`crates/script/src/tests/ui_more.rs`、`crates/ui-egui/src/panels/scriptui_view.rs`、`crates/ui-egui/tests/it/ui_scriptui.rs`、`docs/plugins.md`。

### 9. 插件 `Curve` 参数类型与行内曲线编辑器（`696947928`）
- **区别**：
  - 新增 `PluginParamKind::Curve { default, rgb }` 与 `ParamUi::Curve`。
  - 以 `Value::Str` 存储（单通道 `"x,y x,y ..."` 或 4 通道 JSON `rgb/red/green/blue`），在 `flatten_curve_value` 中展开为 LUT 采样。
  - Effect Controls 行内支持折叠/展开交互曲线编辑器及 `Reset` 操作（复用内置 Curves 交互）。
- **文件**：`crates/effects/src/plugin.rs`、`crates/plugin/src/lib.rs`、`crates/project/src/props.rs`、`crates/ui-egui/src/panels/effect_controls/rows.rs`。

### 10. 插件合成视图覆盖层（`15ac89e93`）
- **区别**：
  - 新增 `OverlayOp`（最多 `MAX_OVERLAY_OPS = 512`、`MAX_OVERLAY_POINTS = 2048`）及 `sanitize_overlay_ops`，WASM 端通过 `ec_overlay` 导出输出 JSON 覆盖图元。
  - 合成视图中支持渲染插件覆盖层及 `linkedPoints` 联动点拖动。
- **文件**：`crates/effects/src/plugin.rs`、`crates/plugin/src/wasm.rs`、`crates/plugin/src/tests.rs`、`crates/ui-egui/src/panels/effect_controls/viewer.rs`、`crates/helper-host/tests/it/main.rs`、`crates/host/tests/it/plugins.rs`、`crates/render/src/tests/time.rs`。

### 11. 插件图层蒙版路径传递（`92735138b`）
- **区别**：新增 `flatten_mask_paths`（上限 `MAX_MASKS = 256`、`MAX_VERTICES = 65_536`）及 WASM 可选导出 `ec_set_masks`，渲染前向插件传入图层蒙版几何路径。未导出时跳过收集。
- **文件**：`crates/effects/src/plugin.rs`、`crates/plugin/src/wasm.rs`、`crates/plugin/src/tests.rs`、`docs/plugins.md`。

### 12. 插件引擎切换 Wasmtime（Cranelift + SIMD）与多核 `ec_render_rows`（`23b5d6185`）
- **区别**：
  - Workspace 依赖由 `wasmi = "2"`（解释器）切换为 `wasmtime = "48"`（Cranelift JIT，含 `std` / `runtime` / `cranelift` / `wat` / `anyhow`、deterministic NaN、fuel 计量、内存限制与 SIMD）。
  - `crates/plugin` 的 `wasm` feature 额外引入可选 `rayon`，支持 `ec_render_rows` 分带并行渲染。
- **文件**：`Cargo.toml`、`crates/host/Cargo.toml`、`crates/plugin/Cargo.toml`、`crates/plugin/src/{lib,wasm,tests}.rs`、`crates/effects/src/plugin.rs` 及对应测试。

### 13. EffectCraft (M) 通道标识与专属应用图标（`ed30caf74`）
- **区别**：
  - 窗口 / Wayland `APP_ID` 从 `ai.storyteller.effectcraft` 改为 `ai.storyteller.effectcraft.m`，便于与官方版并存识别。
  - 新增 `assets/app-icon/effectcraft-m-{128,256,1024}.png`，并在 `apps/effectcraft/src/main.rs`（非 macOS 256px）与 `crates/ui-egui/src/framework.rs`（128px）引用。
- **文件**：`crates/ui-egui/src/channel.rs`、`apps/effectcraft/src/main.rs`、`crates/ui-egui/src/framework.rs`、`assets/app-icon/effectcraft-m-*.png`。

### 14. 文本动画器 Range Selector 扩展曲线、参数、镜像与预设（`ed30caf74`）
- **区别**：
  - `RANGE_SHAPES` 由 6 种扩展为 13 种：`Square`, `Ramp Up`, `Ramp Down`, `Triangle`, `Round`, `Smooth`, `Bounce`, `Elastic`, `Back`, `Expo`, `Sine`, `Sharp`, `Wave`。
  - 新增 `CurveParams`（`curveFreq`、`curveStrength`、`curveDecay`）、`shape_value_with`、`profile_value`、`profile_value_with` 及隐藏镜像开关 `reverseShape`。
  - 新增 `upgrade_text_animators` 自动为旧工程补齐新增属性。
  - 新增 3 个菜单预设入口：`Bounce Drop`（含 `Bounce Drop` 与 `Bounce Reveal` 两个 animator）、`Elastic Pop`、`Wave Ripple`（写入 `menus.rs`、`text_animators.json` 及 `i18n.rs`）。
- **文件**：`crates/text/src/selectors.rs`、`crates/project/src/build.rs`、`crates/project/src/layer.rs`、`crates/render/src/text.rs`（及 `tests.rs`）、`crates/engine/presets/text_animators.json`、`crates/engine/src/menus.rs`、`crates/automation/src/tests.rs`、`crates/engine/src/tests/text.rs`。

### 15. Time Remap 按项目时间显示样式显示/编辑 + 标尺热区修复（`ed30caf74`）
- **区别**：
  - 新增 `widgets::hot_time_at`、`is_time_remap`、`format_time_remap`、`parse_time_remap`，让 Time Remap 按项目 Time Display Style（时间码 / 帧 / 英尺+帧）显示与编辑，支持 `45f` 后缀及 `*2`/`/2` 算术，底层仍存源秒。
  - 上移时间轴标尺拖动命中顶边 `scrub_top = (g.top + 17.0).min(ruler.min.y + 12.0)`，修复刻度标签上方点击/拖动死区。
- **文件**：`crates/ui-egui/src/widgets.rs`、`crates/ui-egui/src/panels/timeline.rs`、`crates/ui-egui/tests/it/ui_time_remap.rs`。

### 16. 通用插件自定义画布 `custom_ui` 与 `helper-host` 协议/弹出窗（`ed30caf74`）
- **区别**：
  - 新增 `PluginParamKind::CustomUi`、`ParamUi::CustomUi { height, expanded }`、`UiDrawOp`（上限 `MAX_UI_DRAW_OPS = 2048`、`MAX_UI_POINTS = 4096`、`MAX_UI_MESH_VERTS = 8192`、`MAX_UI_MESH_INDICES = 24576`、`MAX_UI_GRADIENT_STOPS = 32`）及 `UiEvent` / `UiEventResponse` / `UiParamUpdate`。
  - `helper-host` 协议增加 `UiDraw` / `UiPixels` / `UiEvent` 及零依赖 `b64_encode` / `b64_decode`，并在 `EffectPlugin` 上新增 `ui_draw` / `ui_pixels` / `ui_event` 默认方法。
  - Effect Controls 新增 `custom_ui.rs` 渲染交互画布、折叠切换以及独立弹出窗口（`draw_popouts`）。
- **文件**：`crates/effects/src/plugin.rs`、`crates/project/src/props.rs`、`crates/helper-host/src/{protocol,client,serve}.rs`、`crates/plugin/src/{lib,wasm}.rs`、`crates/ui-egui/src/panels/effect_controls/{custom_ui,rows,editors}.rs`、`crates/ui-egui/src/panels/effect_controls.rs`、`crates/ui-egui/src/app/frame.rs`。

### 17. 独立 Effect Manager 面板（`ed30caf74`、`def11f05f`）
- **区别**：
  - 新增可停靠面板 `PanelKind::EffectManager` 与菜单项 `Window > Effect Manager`。
  - 支持 `Auto Categories`（按厂商/套件前缀自动将第三方插件归入一级文件夹）和 `Custom`（最多 3 级自定义文件夹树）两种模式，支持搜索、排序、重命名、隐藏及 `<settings>/effect_manager.json` 配置导入导出。
  - `def11f05f` 补齐了菜单与面板简中/繁中/日文翻译。
- **文件**：`crates/ui-egui/src/panels/effect_manager.rs`、`crates/ui-egui/src/panels.rs`、`crates/ui-egui/src/dock.rs`、`crates/engine/src/menus.rs`、`crates/ui-egui/src/i18n.rs`、`crates/ui-egui/src/i18n/ui.rs`。

### 18. 外部 UI 语言包与效果参数词典（`ed30caf74`）
- **区别**：
  - `crates/ui-egui/src/i18n/external.rs` 支持加载 `<settings>/Translations/<lang>.json` 覆盖 UI、菜单、效果名与分类译文（已接入 `app/frame.rs` 的 `sync_current` 以及 `i18n/effects.rs`）。
  - `crates/ui-egui/src/i18n/effect_params.rs`（1250 行）提供中英文效果/插件参数词典与 `<settings>/Plug-ins/translations/<lang>.json`（含内容哈希热重载与 `_name` 覆写），已接入 `app/frame.rs`、`i18n/effects.rs`、`timeline.rs` 及 Effect Controls 面板 `rows.rs`（参数名、分组名、勾选框、下拉选项与图层来源选项），且字符集已并入 `catalog_characters`。
  - `Settings ▸ General ▸ Language` 下已展示 3 类语言包路径说明，并提供 `Export Template…`（`i18n.exportTemplate`）、`Open Folder`（`i18n.openTranslationsFolder`）和 `Reload Packs`（`i18n.reloadPacks`）命令与按钮。
- **文件**：`crates/ui-egui/src/i18n.rs`、`crates/ui-egui/src/i18n/{external,effect_params,effects,scriptui,ui}.rs`、`crates/ui-egui/src/app/frame.rs`、`crates/ui-egui/src/menus/{commands,invoke,frontend}.rs`、`crates/ui-egui/src/panels/{settings,timeline,effect_controls/rows}.rs`。

### 19. 经典软暗色主题、面板渐变与全分组聚焦外框（`ed30caf74`、`6ae6d73aa`、`def11f05f`、`33e9c9162`）
- **区别**：
  - `theme::craft_theme_def(&Tokens)` 构建并经 `RootEnv::library_theme` 传入 `effectcraft.classic` 风格暗色 `ThemeDef`，替换默认的 `artcraft.json` Dock 边框与底色。
  - 新增偏好设置 `appearance.panelGradients`（默认 `true`）及 `theme::gradient_rect` / `Tokens::grad_top`，为菜单栏、顶栏、Effect Controls 标题与每个 Dock 面板标题栏绘制顶部高光微渐变。
  - Dock 面板聚焦框改为包围整个标题条与内容区（`strip.union(rect)`）。
- **文件**：`crates/engine/src/settings/prefs/{dialog,sections}.rs`、`crates/engine/src/tests/settings.rs`、`crates/ui-egui/src/{theme,framework,header,dock_ui}.rs`、`crates/ui-egui/src/app/frame.rs`、`crates/ui-egui/src/panels/effect_controls/panel.rs`。

### 20. 始终播放根合成音频与偏移播放时钟（`ed30caf74`、`6569e4c0f`）
- **区别**：
  - 新增偏好设置 `audio.playRootCompAudio`（默认 `false`）以及时间轴工具栏喇叭快捷开关。
  - 在预合成内部预览或拖拽时，解析根合成音频目标并按嵌套偏移驱动播放时钟，使父级/兄弟图层音频保持可听。
- **文件**：`crates/engine/src/settings/prefs/{dialog,sections}.rs`、`crates/ui-egui/src/panels/timeline.rs`、`crates/ui-egui/src/audio.rs`、`crates/ui-egui/src/audio/live_tests.rs`、`crates/ui-egui/src/app/playback.rs`。

### 21. 时间轴每层 Auto Proxy 自动代理（`fc4055ed5`）
- **区别**：
  - `Layer` 新增 `proxy: Option<Box<LayerProxy>>` 与 `active_proxy()`；新增命令 `layer.autoProxy` 与 `layer.clearProxy`，`Session` 增加 `layer_proxy_job` 与轮询。
  - 在时间轴每层提供 `Auto Proxy` 开关按钮及确认对话框（`layer_proxy_confirm.rs`），把单层渲染为 100% 分辨率透明代理视频（ProRes 4444 RGBA）。
  - 图层时间条渲染 45° 黄色斜条：渲染中为 50% 不透明度滚动斜条，完成后为 100% 不透明度静态斜条。
  - 启用代理的 3D 层在合成管线中绕过实时 3D 组并调整 GPU ROI 判定与缓存依赖。
- **文件**：`crates/project/src/{layer,build,lib}.rs`、`crates/engine/src/{lib,render_queue}.rs`、`crates/engine/src/cmd/proxy.rs`、`crates/engine/src/analysis/frames_key.rs`、`crates/gpu/src/walk.rs`、`crates/render/src/{cache,layers,pipeline}.rs`、`crates/ui-egui/src/app/frame.rs`、`crates/ui-egui/src/panels/{layer_proxy_confirm,timeline,dialogs}.rs` 及对应测试。

### 22. 统一 Blender 3D 渲染器与双模式桥（`5db7b470e`、`6a77865e4`）
- **区别**：
  - 新增 `Renderer::Blender3D`、`FootageKind::Blender`、`LayerSource::Blender { item }`、`build::blender_options()`、`layer.newBlender` 及偏好项 `threeD.defaultRenderer = "blender"`。
  - 合成设置、偏好设置与合成视图底栏升级为三选一（`Classic 3D` / `Advanced 3D` / `Blender 3D`）。
  - **严格渲染器隔离**：仅在 `top_comp.renderer == Renderer::Blender3D` 时调用 Blender 后端；Classic 3D 与 Advanced 3D 合成即使存在 `.blend` 图层也不会启动 Blender。
  - **架构性质：外部桥接（非内嵌 Blender 本体）**：
    - Live Link 模式：在已打开的 Blender 4.x/5.x GUI 中加载 `tools/blender-bridge/effectcraft_live_addon.py`（不占用 9877 端口）：
      - Linux / macOS：Unix Domain Socket `/tmp/effectcraft-blender-live-<uid>.sock`（macOS 无 `/proc/self/status` 时通过 `UID` / `id -u` 获取 uid 并缓存）。
      - Windows：带随机 `auth_token` 校验的 `127.0.0.1` loopback TCP，通过 `%TEMP%\effectcraft-blender-live.json` 自动发现。
      - 任意平台均可通过 `EFFECTCRAFT_BLENDER_SOCKET` 覆盖（Unix socket 路径或 `tcp://127.0.0.1:<port>`）。
    - 常驻无头模式：按需解压并拉起本机 `blender --background --factory-startup --python ec_blender_worker.py`（优先 `EFFECTCRAFT_BLENDER`，否则自动探测 `PATH`、macOS `/Applications/Blender.app/Contents/MacOS/Blender`、Windows `%ProgramFiles%\Blender Foundation\Blender*\blender.exe`），通过 stdin/stdout `@ec-bl <json>` 协议保持 `.blend` 场景常驻内存。
    - 像素交换在 Linux 上优先使用 `/dev/shm`（macOS、Windows 或不可用时回退系统临时目录）：贴图写入 raw 预乘线性 RGBA f32，Blender 返回未压缩 16-bit half-float OpenEXR。
- **文件**：48 个文件，核心为 `crates/host/src/blender.rs`、`crates/render/src/three_d/blender.rs`、`tools/blender-bridge/{ec_blender_core.py,ec_blender_worker.py,effectcraft_live_addon.py}`、`crates/host/tests/it/blender.rs`、`crates/media/src/probe.rs`、`crates/engine/src/cmd/model3d.rs`、`crates/ui-egui/src/panels/{comp_settings,viewer_tools,dialogs,flowchart,timeline}.rs` 等。

### 23. 合成视图底栏滚轮横向滚动（`388d62fae`）
- **区别**：在 `viewer_tools::bottom_bar` 设置 `style.always_scroll_the_only_direction = true`，使面板较窄时普通垂直鼠标滚轮即可横向滚动底栏控件。
- **文件**：`crates/ui-egui/src/panels/viewer_tools.rs`、`crates/ui-egui/tests/it/ui_viewer.rs`。

### 24. 3D Scale 约束比例按钮默认列布局修复（`5729db43d`）
- **区别**：`prop_value_x` 在矢量属性带约束比例/通道链接按钮时左移 `PROPERTY_VECTOR_LINK_W`，避免 3D Scale 按钮在默认列宽下压到或越过 Timeline pick whip。
- **文件**：`crates/ui-egui/src/panels/timeline.rs`、`crates/ui-egui/tests/it/ui_tail.rs`。

---

## 三、未接线遗留文件与旧文档差异核实

以下内容曾出现在旧版 `docs/local-feature-specs.md`（`local/full-v0.26`）中，但经核对**不在当前 `local/effectcraft-m` 分支生效**：

1. **图层组文件夹（`layer.group` / `layer.ungroup` / `layer.toggleGroupCollapse`）**：仅保留了独立源文件 `crates/engine/src/cmd/layer/groups.rs`，尚未在 `mod` 与命令表中注册，且 `Layer` 结构体上暂无 `group_folder` / `group_collapsed` / `group_id` 字段。
2. ~~**外部语言包导出命令 `i18n.exportTemplate`**~~：已接入 UI 命令与 `Settings ▸ General ▸ Language`（含 `Open Folder` / `Reload Packs`）。
3. ~~**效果参数翻译词典全面接入**~~：已接入 `app/frame.rs`、`i18n/effects.rs` 与 `effect_controls/rows.rs`。
4. **嵌套插件参数分组（`crates/effects/src/migrate.rs`）**：当前分支相对上游 0 行改动，未包含。
5. **单蒙版参数 `PluginParamKind::Mask` / `ec_set_mask` / `ec_mask_index`**：当前分支无相关符号，未包含。
6. **旧版独立 GPU ROI 裁剪补丁**：当前分支对 `crates/gpu/src/walk.rs` 与 `crates/render/src/pipeline.rs` 仅含 Auto Proxy 相关适配，不含旧版 GPU ROI 裁剪补丁。
7. **Windows 无边框集成标题栏启用**：`app.integrated_titlebar` 字段仍为上游状态（默认 `false`），`apps/effectcraft/src/main.rs` 未开启 `.with_decorations(false)`。

---

## 四、已知待整理小瑕疵（本次文档更新未改代码）

- `crates/ui-egui/src/i18n.rs` 中 `SIMPLIFIED_CHINESE` 与 `TRADITIONAL_CHINESE` 数组内，新增的 `Bounce Drop` / `Elastic Pop` / `Wave Ripple` 各自同时插入了简、繁两套条目（查找命中第一条，不影响构建，但后续整理时可去掉重复项）。
