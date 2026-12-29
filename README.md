<p align="center">
  <img src="assets/app-icon/effectcraft-m-256.png" width="112" height="112" alt="EffectCraft (M) icon">
</p>

<h1 align="center">EffectCraft (M)</h1>

<p align="center">
  <b>个人定制分支：<code>KOGGUA-EDIT/effectcraft</code> · <code>effectcraft-m</code></b><br>
  基于上游 <a href="https://github.com/storytold/effectcraft"><code>storytold/effectcraft</code></a>（共同祖先 <code>dfa38e928</code>）二次开发，非 ArtCraft 官方发布版。
</p>

<p align="center">
  <a href="#功能新增简介">功能新增简介</a> ·
  <a href="#详细功能说明">详细功能说明</a> ·
  <a href="docs/local-feature-specs.md">逐项提交与文件对照清单</a> ·
  <a href="#effectcraft">官方原版 README（英文）</a>
</p>

> [!NOTE]
> 本分支使用独立应用标识 `ai.storyteller.effectcraft.m` 与专属图标，可与官方版 EffectCraft 并存安装与运行。
> 当前相对上游共同祖先 `dfa38e928`（`v0.27.0-nightly.20261224`）共包含 **26 个新增提交**（236 个文件变更）。

## 与官方版区别 · 功能新增简介

相比官方 `storytold/effectcraft` 主分支，**EffectCraft (M)** 主要围绕 **Blender 3D 联动、图层组织与效果蒙版、插件运行时与生态、渲染性能、以及中文与日常工作流** 做了系统增强：

| 领域 | 新增能力概览 |
|---|---|
| **3D 与 Blender 联动** | 新增统一 `Blender 3D` 渲染器（无头常驻 + 跨平台 Live Link 双向热编辑）、置顶 `Blender Settings` 全局设置层（白模/AO/引擎采样）、时间轴控件与自定义属性暴露、`Area` 面光源、非 2D 边框 3D 图层的三轴 Gizmo |
| **图层组织与时间轴** | 完整落地**图层组文件夹**（嵌套折叠、开关继承、组级效果、组级 3D 渲染器覆写与 `layerOrder3d`）、**每层 Auto Proxy 自动代理**、**效果蒙版引用**（Compositing Options ▸ Mask Reference）与**效果不透明度**、图层样式复制/粘贴、90° 树状缩进参考线、内联轨道遮罩切换、Time Remap 按项目时间样式编辑 |
| **插件运行时与生态** | WASM 引擎切换 **Wasmtime (Cranelift + SIMD) + 多核分带渲染**；新增 `Curve` 参数、视图覆盖层、图层蒙版路径传入、通用 `custom_ui` 画布与弹出窗；新增**插件声明式缓存池与磁盘持久化**、**独立外部编辑器会话**（`open_editor`）、Helper 实时进度条、安全进程组退出回收与嵌套参数分组迁移 |
| **渲染性能** | 新增 **CPU / GPU 原生 2D 效果 ROI 裁剪与不可见图层剔除**，并优化帧缓存键求值哈希，修改后半段关键帧不再误伤前半段已缓存帧 |
| **文本 / 音频 / ScriptUI** | 文本动画器 Range Selector 从 6 种扩展到 **13 种曲线** + 镜像开关 + 3 个新预设；支持**始终播放根合成音频**（偏移播放时钟）；ScriptUI 支持外部翻译包、滚轮/触控板捏合事件与 `canvas` 绘制缓存 |
| **UI / 主题 / 多语言** | 新增可停靠 **Effect Manager** 面板（自动归类 / 3 级自定义目录）、自定义工作区排序与编辑对话框、经典软暗色主题与面板微渐变、搜索框一键清空、约束比例双形态锁链图标、底栏垂直滚轮横滑；接入**外部 UI / 插件参数语言包**与**内置简体中文效果参数词典** |
| **独立通道与三端发布** | 独立 `ai.storyteller.effectcraft.m` 通道标识、专属 PNG/SVG 图标，以及 **Linux x86_64 / Windows x86_64 / macOS arm64** 三端自动构建发布工作流 |

---

## 与官方版区别 · 详细功能说明

### 一、3D 渲染与 Blender 深度集成

- **统一 Blender 3D 渲染器与严格隔离**：合成设置、偏好设置与视图底栏升级为 `Classic 3D` / `Advanced 3D` / `Blender 3D` 三选一；仅在 `Blender 3D` 合成下调用外部 Blender，普通 Classic / Advanced 3D 合成绝不拉起 Blender。
- **双模式跨平台桥接**：不内嵌 Blender 本体，自动探测本机 Blender 4.x / 5.x（可通过 `EFFECTCRAFT_BLENDER` 覆盖）；
  - **常驻无头 Worker**：通过 stdin/stdout 协议让 `.blend` 场景常驻内存，使用 `/dev/shm`（不可用时回退临时目录）交换线性 RGBA f32 贴图与 16-bit half-float OpenEXR 渲染结果。
  - **Live Link 实时联动**：Linux / macOS 使用 Unix Domain Socket，Windows 使用带随机 `auth_token` 的 `127.0.0.1` loopback TCP 自动发现，均可通过 `EFFECTCRAFT_BLENDER_SOCKET` 覆盖。
- **置顶 `Blender Settings` 全局设置层**：在使用 Blender 3D 渲染器的合成中自动维护一个置顶且不可删除/复制/排序的设置层，集中管理渲染引擎、采样数、`unitScale`、`syncEcLayers`、`syncEcLights`、环境光遮蔽（AO）与 `clayMode` 白模覆写。
- **一键 Live GUI 双向热编辑**：时间轴 `.blend` 图层提供橙色 Blender 开关（`blender.openLive`），一键打开并连接实时 Blender GUI；后台监听 `.blend` 修改与变换矩阵回传（`blender.applyLiveTransform`），自带防回声抑制。
- **时间轴控件与属性暴露**：新增 `blender.inspectControls`、`blender.exposeControl`、`blender.unexposeControl`、`blender.syncControls`、`blender.syncCustomProps`，可将 Blender 对象属性及自定义属性（float / int / bool / enum / vec3 / color / string，含百分比缩放）暴露到时间轴做关键帧动画，并自动临时静音冲突 F-Curve。
- **Area 面光源与 3D 三轴 Gizmo**：新增 `LightKind::Area`（Rectangle / Square / Disk / Ellipse、Size / SizeY / Spread），接入灯光对话框与 Blender 同步；在合成视图中为 `.blend` / Model / Primitive 等无 2D 边框的 3D 图层绘制中心移动点与局部 XYZ 三轴箭头。

### 二、图层组织、合成选项与时间轴增强

- **图层组文件夹（Layer Groups）**：完整接入 `layer.newGroup`、`layer.group`、`layer.ungroup`、`layer.toggleGroupCollapse`、`layer.groupSettings` 及 `layer.arrange` 的 `intoGroup` / `setGroup`；支持嵌套折叠、视频/音频/Solo/锁定/Shy 开关继承、组级视频效果仅作用于子层，以及**组级 3D 渲染器覆写**与**按图层顺序 3D 合成**（`layerOrder3d`）。
- **每层 Auto Proxy 自动代理**：新增 `layer.autoProxy` / `layer.clearProxy` 与确认对话框，单层离线渲染为 100% 分辨率 ProRes 4444 RGBA 透明代理，时间条显示 45° 黄色斜条（渲染中滚动、完成后静态），3D 代理层自动绕过实时 3D 组。
- **效果蒙版引用与效果不透明度**：新增 `Compositing Options ▸ Mask Reference`（`effect.addMaskReference` / `effect.removeMaskReference`）与 `effectOpacity`，被引用的蒙版停止裁剪整层而仅限制该效果作用范围，打通项目模型、CPU/GPU 渲染、时间轴/效果控件 UI 及 AEP 导入导出。
- **图层样式复制/粘贴**：新增 `layer.style.copy` / `layer.style.paste` 并整合进 `edit.copy` / `edit.paste`，粘贴时保留目标合成的 Global Light。
- **树状缩进参考线**：在时间轴图层组/展开属性与效果控件绘制 90° L 形树状引导线，可在设置中通过 `appearance.treeGuideBrightness` 调整亮度或隐藏。
- **时间轴高频操作修复**：Track Matte 列内联 Alpha/Luma 与 Invert 图标开关；Time Remap 按项目时间显示样式显示并支持 `45f` / `*2` / `/2` 编辑，修复标尺顶边拖动死区；限制行内重命名/备注框高度在 19 px 行内；修复默认列宽下 3D Scale 约束比例按钮压到 pick whip 的布局问题。

### 三、插件运行时、ABI 扩展与外部 Helper 生态

- **Wasmtime JIT + SIMD + 多核并行**：WASM 插件运行时由 `wasmi` 解释器升级为 `wasmtime 48`（Cranelift JIT、SIMD、fuel 计量与内存限额），通过 `rayon` 支持 `ec_render_rows` 分带并行渲染。
- **插件参数与视图交互扩展**：
  - 新增 `PluginParamKind::Curve` 参数类型与行内曲线编辑器（支持单通道及 RGB 四通道 LUT 展开）。
  - 新增合成视图覆盖层（`ec_overlay`）及 `linkedPoints` 联动点拖动。
  - 新增图层蒙版路径传递（`ec_set_masks`）。
  - 新增通用自定义画布 `custom_ui`（`UiDrawOp` / `UiEvent`）与独立弹出窗口（`draw_popouts`）。
- **插件声明式缓存池与磁盘持久化**：插件可在 manifest 中声明缓存模式、有界 `temporal_radius` 及命名中间缓存池（深度图、遮罩、光流等），接入统一内存 `Accountant` 淘汰与可选 `DiskCache` 持久化；WASM 侧暴露 `ec_cache_*` 导入。
- **外部插件独立编辑器会话**：新增 `open_editor` 协议（详见 [`docs/external-helpers.md`](docs/external-helpers.md)），每个外部插件编辑器窗口拥有独立 IPC 通道与共享帧交换文件（`SessionExchange`），不阻塞主渲染管线。
- **Helper 进度条与安全进程组回收**：效果控件面板显示外部 Helper 实时渲染进度条且拖拽时间轴不误取消活跃进度；新增进程组管理，GUI/CLI 退出时主动停止 Helper 并回收子进程，避免死锁或孤儿进程。
- **嵌套插件参数分组与迁移**：支持插件参数按路径嵌套分组，旧工程升级时自动迁移平铺参数。

### 四、渲染性能与缓存优化

- **CPU / GPU 原生 2D 效果 ROI 裁剪与图层剔除**：补齐 2D 效果 ROI 区域裁剪计算、缓存隔离与不可见图层剔除（保留模板遮罩语义），并附 CPU/GPU 一致性测试与 1080p ROI 加速基准。
- **求值级帧缓存键**：改进图层缓存键的求值哈希，修改时间轴后半段关键帧时可保留前半段已缓存帧命中。

### 五、文本动画、音频与 ScriptUI

- **文本动画器 Range Selector 扩展**：形状曲线从 6 种扩为 13 种（新增 `Bounce`、`Elastic`、`Back`、`Expo`、`Sine`、`Sharp`、`Wave`），新增 `curveFreq` / `curveStrength` / `curveDecay` 与 `reverseShape` 镜像开关；新增 `Bounce Drop`、`Elastic Pop`、`Wave Ripple` 菜单预设并支持旧工程自动补齐属性。
- **始终播放根合成音频**：新增偏好项 `audio.playRootCompAudio` 与时间轴喇叭快捷开关，在预合成内部预览/拖拽时按嵌套偏移时钟保持根合成音频可听。
- **ScriptUI 增强**：支持 `Scripts/translations` 显示期外部翻译包；支持鼠标滚轮与触控板滚动/捏合事件（不被外层 Dock 滚动区抢占）；支持 `canvas` 绘制缓存与绘制前指针事件分发。

### 六、UI 界面、工作区、主题与多语言（i18n）

- **独立 Effect Manager 面板**：`Window > Effect Manager` 支持 `Auto Categories`（按厂商/套件前缀自动归类）和最多 3 级 `Custom` 自定义目录树，支持搜索、排序、隐藏与 `<settings>/effect_manager.json` 导入导出。
- **自定义工作区管理**：顶栏工作区栏支持自定义顺序、显示数量与溢出菜单，并新增 `Edit Workspaces` 对话框。
- **经典软暗色主题与视觉细节**：恢复 `effectcraft.classic` Dock 主题；新增 `appearance.panelGradients` 面板顶部微渐变开关与全分组聚焦外框；通用 `search_field` 增加一键清空按钮（`×`）；区分约束比例「已链接/已断开」双形态锁链图标；合成视图底栏支持普通垂直滚轮横向滚动。
- **外部语言包与内置简中效果参数词典**：支持 `<settings>/Translations/<lang>.json` 与 `<settings>/Plug-ins/translations/<lang>.json`（含内容哈希热重载），内置完整简体中文效果参数词典并全面接入 Effect Controls 与时间轴；在 `Settings ▸ General ▸ Language` 提供 `Export Template…`、`Open Folder`、`Reload Packs`。

### 七、品牌通道与三端自动发布

- **独立标识与图标**：`APP_ID` 为 `ai.storyteller.effectcraft.m`，提供专属 PNG / 透明底 / SVG 图标资产（`assets/app-icon/effectcraft-m*`）。
- **三端发布工作流**：新增 `.github/workflows/effectcraft-m-release.yml`，支持 tag（`effectcraft-m-v*`）或手动触发构建 **Linux (`x86_64`)**、**Windows (`x86_64`)**、**macOS (`arm64`)** 并自动发布 GitHub Prerelease。

> 完整的逐项提交哈希、文件清单与状态核对请见 [`docs/local-feature-specs.md`](docs/local-feature-specs.md)。

---

<p align="center">
  <a href="https://getartcraft.com/">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/brand/artcraft-logo-white.svg">
      <img alt="ArtCraft" src="docs/brand/artcraft-logo.svg" width="200">
    </picture>
  </a>
</p>


<p align="center">
  <img src="assets/app-icon/hicolor/256x256/apps/ai.storyteller.effectcraft.png" width="128" height="128" alt="EffectCraft icon: an engraved unicorn on a pink tile">
</p>

<h1 align="center">EffectCraft</h1>

<p align="center">
  English · <a href="README.ja.md">日本語</a>
</p>

<p align="center">
  <b>Motion graphics and visual effects; an open-source, professional motion graphics and visual effects studio, built in pure Rust.</b>
</p>

<p align="center">
  A free, open-source compositor: compositions, layers,
  keyframes, 308 effects, layer styles, expressions, 3D cameras and lights, and a render queue, native on macOS,
  Windows and Linux, and in the browser. Young, moving fast, and already usable.
</p>

<p align="center">
  <img alt="Status: young and moving fast" src="https://img.shields.io/badge/status-young%20and%20moving%20fast-e0368f?style=flat-square">
  <img alt="Written in Rust" src="https://img.shields.io/badge/rust-1.95%2B-b0206c?style=flat-square&logo=rust&logoColor=white">
  <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-555?style=flat-square">
  <br>
  <a href="https://sonarcloud.io/project/overview?id=storytold_effectcraft"><img alt="Scanned by SonarCloud" src="https://img.shields.io/badge/Scanned_by-SonarCloud-4b9fd5?style=flat-square&logo=sonarqubecloud&logoColor=white"></a>
  <a href="https://coderabbit.ai"><img alt="Reviewed by CodeRabbit" src="https://img.shields.io/coderabbit/prs/github/storytold/effectcraft?style=flat-square&label=Reviewed%20by%20CodeRabbit&logo=coderabbit"></a>
</p>

<p align="center">
  <a href="https://discord.gg/artcraft"><img alt="Join the ArtCraft community on Discord" src="https://img.shields.io/badge/Join%20us%20on%20Discord-5865F2?style=for-the-badge&logo=discord&logoColor=white" height="40"></a>
</p>

<p align="center">
  <a href="https://getartcraft.com/apps/effectcraft"><b>EffectCraft on getartcraft.com</b></a> ·
  <a href="https://getartcraft.com/">ArtCraft</a> ·
  <a href="https://getartcraft.com/apps">All Crafting Apps</a>
</p>

## Project status and recent highlights

EffectCraft is in **alpha**. The native and browser builds support composition, animation and
export workflows. Compatibility and rendering fidelity are still being refined. See
[Where it stands](#where-it-stands) for the current limits.

[EffectCraft v0.26.0](https://github.com/storytold/effectcraft/releases/tag/v0.26.0) brings:

- Smoother playback of long-GOP footage by reusing the video decoder between frames.
- More reliable shutdown and export cleanup when previews are rendering.
- Better preservation of property links and frozen Object Mattes when projects are duplicated
  or imported.

See [Releases](https://github.com/storytold/effectcraft/releases) for downloads and full release
notes, and the [roadmap](ROADMAP.md) for work in development.

<p align="center">
  <img src="docs/images/effectcraft-hero.png" alt="EffectCraft's main window: the animated demo composition in the Composition panel, the Project panel, a Timeline with text, shape and solid layers, and the Properties panel showing the selected text layer's transform, font and paragraph settings" width="100%">
</p>

> [!NOTE]
> **ArtCraft is a community of artists from all walks of life.** Digital, generative, music,
> games &mdash; if you make things, you're one of us. **[Come say hi on Discord](https://discord.gg/artcraft).**

<p align="center">
  <a href="#what-effectcraft-is">What it is</a> ·
  <a href="#animate">Animate</a> ·
  <a href="#effects">Effects</a> ·
  <a href="#3d">3D</a> ·
  <a href="#export">Export</a> ·
  <a href="#built-for-agents">Agents</a> ·
  <a href="#get-started">Get started</a> ·
  <a href="#where-it-stands">Status</a> ·
  <a href="#how-its-made">How it's made</a> ·
  <a href="#downloads">Downloads</a> ·
  <a href="#the-crafting-apps">The Crafting Apps</a> ·
  <a href="#license-and-credits">License</a>
</p>

## What EffectCraft is

EffectCraft is for animated titles, motion graphics and compositing work: the kind of thing
motion designers and VFX artists need. You build a composition out of layers (solids, shapes,
text, footage, other compositions), animate their properties with keyframes, stack effects on
them and render the result.

The interface feels natural and responsive, with dedicated panels (Project, Composition, Timeline,
Layer, Footage, Effect Controls, Tools, Preview, Effects & Presets, Audio, Info, Paragraph,
Character, Align, Progress, Render Queue) and standard motion graphics shortcuts, going further in
a few places where it matters to us:

- **Lottie import and export built in**, so animations can go straight to the web and apps
  without a plugin.
- **A project file you can read.** Projects are versioned JSON (`.ecproj`), so they diff cleanly
  in version control.
- **Everything is scriptable.** Menu actions, timeline edits and property changes are exposed as
  commands. Engine commands are available through the CLI, JSON control channel and MCP;
  UI-only commands use the frontend dispatcher and can be invoked through the control channel
  or an attached MCP bridge.
- **No FFmpeg.** Video and audio decoding and encoding are pure Rust: FilmCraft's codecs and
  EffectCraft's own VP9, AV1, HEVC and Opus encoders.

## Animate

The panels, menus and shortcuts follow standard motion design conventions:
Project, Composition, Timeline, Effect Controls, Properties, Effects & Presets, Character,
Paragraph, Align, Info, Preview, Audio and the Render Queue, docked the way you expect. Drag
footage, comps and effects between them: onto the comp viewer, where they land under the pointer,
or into the Timeline, between layers and at the time you point to.

- **Layers of every kind:** solids, shapes, text, footage, nested compositions, nulls,
  adjustment layers, cameras and lights; parenting, track mattes, all 38 blend modes, motion blur.
- **Keyframes that behave the same:** linear, Bezier, hold, auto and continuous Bezier, roving
  keys, Easy Ease (F9), Keyframe Velocity and Interpolation dialogs, copy and paste at the current
  time, and a **Graph Editor** with value and speed graphs and draggable handles.
- **Time:** time remapping, time stretch, time-reverse, freeze frame, work area, markers, exact
  frame-accurate timing at every frame rate including 29.97 drop-frame.
- **Shapes and masks:** shape layers with trim paths, repeaters, round corners, offset, zig zag,
  twist, wiggle, merge paths and gradient strokes; masks drawn with the pen tool, with modes,
  feather, expansion and vertex editing in the viewer.
- **Text:** point and paragraph text with real shaping in any font installed on your machine, the
  Character and Paragraph panels, and text animators with range selectors.
- **Expressions:** JavaScript with the standard motion expressions model (`wiggle`, `loopOut`,
  `thisComp.layer("…")`, vector maths on arrays), an inline editor and the pick-whip.
- **Timeline like you know it:** twirl layers open to Transform, masks, effects and the rest; drag
  rows to reorder layers; rename with Enter or a double-click; the property shortcuts (A, P, S,
  R, T, M, F, E, L, U and their double presses AA, PP, SS, RR, TT, MM, FF, EE, LL, UU), Shift to
  add properties, Alt+Shift+A/P/S/R/T to key the current time, Ctrl+` to twirl selected layers.
- **Puppet tools:** Position, Advanced, Bend, Starch and Overlap pins on a mesh built from the
  layer, real-time pin recording, rotate/scale handles, pins driven by (or carrying) nulls for
  rigging, and follow-through for hair and cloth.

<p align="center">
  <img src="docs/images/effectcraft-graph-editor.png" alt="The Graph Editor showing an eased value curve for a text animator's Range Start, with the graph editor's button bar for hold, linear, auto Bezier and Easy Ease" width="100%">
</p>

## Effects

308 built-in effects across its categories, each with its parameter names, order and
defaults: blur and sharpen, channel, color correction (Curves, Levels, Hue/Saturation, a full
color-grading panel…), distort (Warp, Bulge, Turbulent Displace, Perspective Pin…), generate (Fractal Noise,
Gradient Ramp, Stroke, Write-on, Audio Spectrum…), keying, matte, noise and grain, perspective,
**simulation** (Particle Emitter 3D, Rainfall, Shatter, Card Dance, Caustics, Wave World…),
stylize (Glow, Glass Relief…), **time** (Echo, Posterize Time, Timewarp, Time Displacement…),
**audio** (Reverb, Parametric EQ, Delay, Stereo Mixer…), text, transitions, utility and expression
controls. All nine **Layer Styles** (Drop Shadow, Inner/Outer Glow, Bevel and Emboss, Satin,
overlays, Stroke) with Global Light. Preview plays audio in sync, with meters and waveforms.

## 3D

Classic 3D compositing: 3D layers with orientation and material options,
one- and two-node **cameras** with depth of field, **lights** (parallel, spot, point, ambient)
with soft ray-traced shadows, layers that intersect correctly, orbit, pan and dolly camera
tools, and Front, Top, Left and Custom views.

<p align="center">
  <img src="docs/images/effectcraft-3d.png" alt="The 3D Showcase demo in Custom View 1: intersecting cards lit by a spot light with soft shadows on a gridded floor, with the camera frustum and light drawn as wireframes" width="100%">
</p>

## Export

A dedicated Render Queue, with Render Settings and Output Modules: **H.264** MP4 and
**ProRes** MOV (Proxy to 4444 XQ with alpha) with audio, **HEVC** (Main / Main 10) and **AV1**
MP4, **WebM** (VP9 with inter frames and alpha, or AV1; Opus audio), PNG, JPEG, TIFF, Targa and 32-bit EXR sequences, animated GIF and WAV/AIFF. Field
rendering with 3:2 pulldown, effect/solo/guide/depth overrides, crop, region of interest and
resize, Render Settings and Output Module templates with defaults, post-render actions, storage
overflow and render logs. The same queue runs from the command line. Every encoder is pure
Rust (craft-libs' H.264, ProRes, HEVC, VP9, AV1 and AAC; EffectCraft's own Opus); there is no
FFmpeg inside.

**Lottie** goes both ways: File ▸ Export ▸ Lottie JSON… writes a composition (precomps, shape,
solid, image, text and null layers, eased and spatial keyframes, masks, track mattes, blend
modes, time remapping, optionally expressions) as `.json` or `.lottie`, and lists anything Lottie
cannot express; File ▸ Import ▸ Lottie… opens one as a new composition.

<p align="center">
  <img src="docs/images/effectcraft-render-queue.png" alt="The Render Queue panel with two compositions queued" width="100%">
</p>

## Built for agents

Engine commands are available through the CLI, JSON control channel and MCP. UI-only commands
need the running app's frontend dispatcher: complete menu access requires the app's control
channel or an attached MCP bridge. Headless MCP sessions expose supported engine commands,
but not UI-only commands or bridge-only `ui_*` tools.

- **MCP server:** `effectcraft-cli mcp` speaks the Model Context Protocol over stdio. It drives
  the open window while the ArtCraft Launcher's Settings › AI agents switch lets agents use
  EffectCraft, runs headless while it doesn't, and follows the closed-app choice while EffectCraft is closed ([docs/agents.md](docs/agents.md#agents-in-the-open-window)). Tools cover commands, the project and property
  tree, keyframes and rendered frames. This repository ships a ready [`.mcp.json`](.mcp.json).
- **OpenCode skill:** OpenCode finds the skill in this checkout. To install it for other projects, run
  `mkdir -p ~/.config/opencode/skills && cp -R .opencode/skills/effectcraft ~/.config/opencode/skills/`.
  [Configure the EffectCraft MCP server](.opencode/skills/effectcraft/references/workflow.md#connection) separately.
- **Command line:** one-shot calls with JSON output, for example
  `effectcraft-cli set Main '#1' transform/position '[100,360]' --time 0 main.ecproj --save`
  or `effectcraft-cli render --comp Main --out main.mp4`, or
  `effectcraft-cli exec file.exportLottie '{"comp":"Main","path":"main.json"}' main.ecproj`.
- **Control channel:** `effectcraft --control 9877` accepts JSON lines to run commands, inspect
  and click any widget by its automation id, and take screenshots. Each connection signs in with a
  per-launch token the app keeps in its settings folder; `effectcraft-cli --bridge 9877` reads it.

See [docs/agents.md](docs/agents.md) and [docs/control-protocol.md](docs/control-protocol.md).

## Get started

Installers for each version are on the [Releases](https://github.com/storytold/effectcraft/releases)
page: macOS apps for Apple silicon and Intel; Windows MSIs and portable zips for x64, x86 and ARM64; Linux
AppImage, Flatpak, deb, rpm and tar.gz for x86_64 and aarch64, plus a riscv64 tar.gz; FreeBSD pkg and tar.gz for x86_64 and aarch64; and the
web build. [Downloads](#downloads) lists every file. The Windows ARM64 build runs natively on
Windows on ARM, without x64 emulation. CI installs that MSI on Windows 11 ARM64 hardware, checks
both programs are ARM64 and runs the command-line tool there, but it doesn't open the app's window
or run the test suite natively on ARM64 yet, so please report anything that behaves differently.

On Gentoo, the community [::snakebyte overlay](https://github.com/switch87/snakebyte-overlay) packages
the Linux release as `media-video/effectcraft-bin` (not maintained by the EffectCraft team):

```sh
eselect repository add snakebyte git https://github.com/switch87/snakebyte-overlay.git
emaint sync -r snakebyte
echo 'media-video/effectcraft-bin ~amd64' >> /etc/portage/package.accept_keywords/effectcraft
emerge --ask media-video/effectcraft-bin
```

To build it yourself you need [Rust](https://rustup.rs/) 1.95 or newer.

```sh
git clone https://github.com/storytold/effectcraft
cd effectcraft
cargo run --release -p effectcraft          # the app (add `-- --demo` to open the demo project)
cargo run --release -p effectcraft-cli -- render --out intro.mp4    # render the demo headless
cargo xtask web --serve 8765                # the browser build on http://127.0.0.1:8765/ (docs/web.md)
```

New to it? [docs/photocraft-import.md](docs/photocraft-import.md) describes PhotoCraft composites and saved layer pixels.
[docs/footage.md](docs/footage.md) covers importing footage and image sequences and
Interpret Footage.

To work on it: `cargo test --workspace`, and the checks for the crates you changed (`cargo xtask ci --affected`; the full `cargo xtask ci` covers format, lints,
tests, layering, asset attribution and the WebAssembly build). See [CONTRIBUTING.md](CONTRIBUTING.md),
[docs/architecture.md](docs/architecture.md) and [docs/testing.md](docs/testing.md).

## Where it stands

EffectCraft is young: its first commit was on 1 October 2026. A comprehensive feature set
exists, including 308 effects, but breadth is not the same as full maturity across every edge
case. Today it's a good place to try things and to tell us what breaks. It isn't yet recommended
for production client work. In particular:

- **Native project format.** Projects are saved as `.ecproj`, readable versioned JSON. Proprietary
  project formats and After Effects SDK plug-ins are not supported.
- **Fidelity is still being refined.** Automated rendering tests currently focus on small
  compositions, so please report visual discrepancies or unexpected behaviour.
- **macOS is the most tested platform.** Linux and Windows users have hit basic interaction
  bugs, which we're fixing first.
- **The trained models are new.** Roto Brush can use MobileSAM (an optional 40 MB download in
  Settings ▸ Roto Brush) and face tracking can use Google's MediaPipe Face Landmarker (an optional
  3.8 MB download in Settings ▸ Face Tracking). Both are actively undergoing evaluation and tuning.

EffectCraft is in **alpha**: about 91% of the features tracked in
[docs/target-app-parity.md](docs/target-app-parity.md) exist, and we estimate it is about 45% of the
way to being ready for full professional production work. The [ROADMAP](ROADMAP.md) has the plan,
[docs/target-app-parity.md](docs/target-app-parity.md) the measurement and [docs/gaps.md](docs/gaps.md)
every known shortfall. The web build ([docs/web.md](docs/web.md)) runs the full app in the browser.
[Bug reports](https://github.com/storytold/effectcraft/issues) are the most useful thing you can
send us right now.

## How it's made

- **Engine first.** A stack of small crates with strict layering. The interface (egui) sits on
  top and nothing underneath depends on it.
- **Clean room.** We work from public documentation and observable behavior, never
  from proprietary files, icons, presets or code. No code is copied from GPL projects. The full rules
  are in [AGENTS.md](AGENTS.md).
- **Private by default.** No telemetry, and no network access unless you ask for it.
- **One family.** EffectCraft shares its time model and text engine design with FilmCraft, and
  gets its video and audio codecs from it.

## Downloads

**New to EffectCraft?** Download it from the [EffectCraft page on getartcraft.com](https://getartcraft.com/apps/effectcraft). That's the easiest way to install it.

**Want a specific build or format?** On GitHub, the [latest release](https://github.com/storytold/effectcraft/releases/latest) has every build listed below, and [all releases](https://github.com/storytold/effectcraft/releases) has earlier versions and their notes. `<ver>` in the file names is the version number, and `SHA256SUMS.txt` lists a checksum for every file.

**With [Homebrew](https://brew.sh)** on macOS or Linux, which keeps them current with `brew upgrade`:

```sh
brew install --cask effectcraft    # the app
brew install effectcraft-cli       # the command-line tool
```

### Windows

| Build | Installer | Portable |
|---|---|---|
| x64 (64-bit Intel/AMD) | `effectcraft-<ver>-windows-x64.msi` | `effectcraft-<ver>-windows-x64-portable.zip` |
| arm64 (Snapdragon and other ARM PCs) | `effectcraft-<ver>-windows-arm64.msi` | `effectcraft-<ver>-windows-arm64-portable.zip` |
| x86 (32-bit) | `effectcraft-<ver>-windows-x86.msi` | `effectcraft-<ver>-windows-x86-portable.zip` |

Installers and executables are code-signed. The installer asks who to install EffectCraft for and where. By default it installs for your
account only, into `%LOCALAPPDATA%\Programs\ArtCraft\EffectCraft`, without an administrator prompt;
"Everyone on this computer" installs into `C:\Program Files\ArtCraft\EffectCraft` (`Program Files (x86)` for the 32-bit build). Later versions
install into the same folder. To install silently
into a folder of your choice: `msiexec /i effectcraft-<ver>-windows-x64.msi /qn INSTALLFOLDER="D:\Apps\EffectCraft"`.
A silent install is per-user by default. `INSTALLFOLDER` chooses the folder, not who it is installed for;
add `ALLUSERS=1`, from an elevated terminal or deployment tool, for an all-users install.

### macOS

Choose `aarch64` for Apple silicon or `x86_64` for Intel wherever the filename uses `<arch>`. The `universal` download runs on either Mac.

| Build | File | Notes |
|---|---|---|
| App, Apple silicon or Intel | `effectcraft-<ver>-macos-<arch>.dmg` | Signed and notarized |
| Command-line tool, Apple silicon or Intel | `effectcraft-cli-<ver>-macos-<arch>.zip` | Signed and notarized |

### Linux

| Format | x86_64 | aarch64 (ARM64) | Notes |
|---|---|---|---|
| AppImage | `effectcraft-<ver>-linux-x86_64.AppImage` | `effectcraft-<ver>-linux-aarch64.AppImage` | Needs the [host libraries](#host-libraries-for-the-appimage-and-tarball) below. Supports updates with [AppImageUpdate](https://github.com/AppImageCommunity/AppImageUpdate) (`.zsync` files) |
| Flatpak | `effectcraft-<ver>-linux-x86_64.flatpak` | `effectcraft-<ver>-linux-aarch64.flatpak` | Sandboxed; `flatpak install --user <file>` |
| Debian/Ubuntu | `effectcraft-<ver>-linux-x86_64.deb` | `effectcraft-<ver>-linux-aarch64.deb` | |
| Fedora/RHEL/openSUSE | `effectcraft-<ver>-linux-x86_64.rpm` | `effectcraft-<ver>-linux-aarch64.rpm` | |
| Tarball | `effectcraft-<ver>-linux-x86_64.tar.gz` | `effectcraft-<ver>-linux-aarch64.tar.gz` | Requires the [host libraries](#host-libraries-for-the-appimage-and-tarball) below |

RISC-V 64-bit: `effectcraft-<ver>-linux-riscv64.tar.gz` (tarball only; needs glibc 2.39+, e.g. Ubuntu 24.04+ or Debian 13+).

#### Host libraries for the AppImage and tarball

The AppImage and tarball rely on your system for the following desktop libraries.
The x86_64 and aarch64 builds also need glibc 2.35 or newer.

- **All desktops** need `libgcc_s`, libxkbcommon, ALSA (libasound) and either Vulkan with a driver or EGL/OpenGL.
- **Wayland** needs libwayland-client.
- **X11 and XWayland** need libX11, libX11-xcb, libxkbcommon-x11, libXcursor, libXi and libXrandr.
- **File dialogs** use xdg-desktop-portal with a backend for your desktop.

For example, on Debian 12 or Ubuntu 22.04, install the libraries for both display backends
and Mesa Vulkan drivers with the following command. On Debian 13 and Ubuntu 24.04 or later,
replace `libasound2` with `libasound2t64`. If your desktop has no file chooser backend,
also install one such as `xdg-desktop-portal-gtk`.

```sh
sudo apt install libgcc-s1 libxkbcommon0 libasound2 libvulkan1 mesa-vulkan-drivers libwayland-client0 \
  libx11-6 libx11-xcb1 libxkbcommon-x11-0 libxcursor1 libxi6 libxrandr2 xdg-desktop-portal
```

**File drag-and-drop on Linux:** The current eframe/winit 0.30 native Wayland backend does not
deliver file-hover or file-drop events. On Hyprland and other native Wayland sessions, use
**File ▸ Import ▸ File…** (which accepts multiple files), or start EffectCraft via XWayland if
XWayland is installed and `DISPLAY` is set:

```sh
env -u WAYLAND_DISPLAY effectcraft
```

When the backend delivers events (X11/XWayland, Windows and macOS), dropping media anywhere
in the window imports it, and a drop-target hint appears while hovering. On native Wayland the
app cannot detect an attempt that generates no event; it shows a startup notice with the
File ▸ Import fallback instead.

### FreeBSD

FreeBSD 15.1 is the supported baseline for the current prebuilt downloads: they are built on
FreeBSD 15.1 and do not run on FreeBSD 14.x. Later releases are not each tested.

| Format | x86_64 | aarch64 (ARM64) |
|---|---|---|
| Package | `effectcraft-<ver>-freebsd-x86_64.pkg` | `effectcraft-<ver>-freebsd-aarch64.pkg` |
| Tarball | `effectcraft-<ver>-freebsd-x86_64.tar.gz` | `effectcraft-<ver>-freebsd-aarch64.tar.gz` |

### Web (WebAssembly)

| Build | File | Notes |
|---|---|---|
| Static site | `effectcraft-web-<ver>.zip` | Runs in a modern browser; host it on any static server |

## The Crafting Apps

EffectCraft is one of the **Crafting Apps**: free, open-source creative tools from the
[ArtCraft](https://getartcraft.com/) team, each written from scratch in Rust and each able to
stand on its own.

| | App | What it's for | Code | Learn more |
|:-:|---|---|---|---|
| <img src="https://raw.githubusercontent.com/storytold/photocraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.photocraft.png" alt="" width="32" height="32"> | **PhotoCraft** | Image editing: layers, masks, type and real PSD files | [GitHub](https://github.com/storytold/photocraft) | [Website](https://getartcraft.com/apps/photocraft) |
| <img src="https://raw.githubusercontent.com/storytold/vectorcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.vectorcraft.png" alt="" width="32" height="32"> | **VectorCraft** | Vector illustration | [GitHub](https://github.com/storytold/vectorcraft) | [Website](https://getartcraft.com/apps/vectorcraft) |
| <img src="https://raw.githubusercontent.com/storytold/filmcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.filmcraft.png" alt="" width="32" height="32"> | **FilmCraft** | Video editing, color and sound | [GitHub](https://github.com/storytold/filmcraft) | [Website](https://getartcraft.com/apps/filmcraft) |
| <img src="https://raw.githubusercontent.com/storytold/lightcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.lightcraft.png" alt="" width="32" height="32"> | **LightCraft** | Photo library and raw development | [GitHub](https://github.com/storytold/lightcraft) | [Website](https://getartcraft.com/apps/lightcraft) |
| <img src="https://raw.githubusercontent.com/storytold/pdfcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.pdfcraft.png" alt="" width="32" height="32"> | **PdfCraft** | Reading, organizing and protecting PDFs | [GitHub](https://github.com/storytold/pdfcraft) | [Website](https://getartcraft.com/apps/pdfcraft) |
| <img src="https://raw.githubusercontent.com/storytold/effectcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.effectcraft.png" alt="" width="32" height="32"> | **EffectCraft** | Motion graphics and visual effects | [GitHub](https://github.com/storytold/effectcraft) | [Website](https://getartcraft.com/apps/effectcraft) |
| <img src="https://raw.githubusercontent.com/storytold/designcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.designcraft.png" alt="" width="32" height="32"> | **DesignCraft** | Page layout and publishing | [GitHub](https://github.com/storytold/designcraft) | [Website](https://getartcraft.com/apps/designcraft) |
| <img src="https://raw.githubusercontent.com/storytold/figcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.figcraft.png" alt="" width="32" height="32"> | **FigCraft** | Interface design and prototyping | [GitHub](https://github.com/storytold/figcraft) | [Website](https://getartcraft.com/apps/figcraft) |
| <img src="https://raw.githubusercontent.com/storytold/wordcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.wordcraft.png" alt="" width="32" height="32"> | **WordCraft** | Word processing and documents | [GitHub](https://github.com/storytold/wordcraft) | [Website](https://getartcraft.com/apps/wordcraft) |
| <img src="https://raw.githubusercontent.com/storytold/soundcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.soundcraft.png" alt="" width="32" height="32"> | **SoundCraft** | Audio recording and editing | [GitHub](https://github.com/storytold/soundcraft) | [Website](https://getartcraft.com/apps/soundcraft) |
| <img src="https://raw.githubusercontent.com/storytold/deckcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.deckcraft.png" alt="" width="32" height="32"> | **DeckCraft** | Presentations and slide decks | [GitHub](https://github.com/storytold/deckcraft) | [Website](https://getartcraft.com/apps/deckcraft) |
| <img src="https://raw.githubusercontent.com/storytold/cadcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.cadcraft.png" alt="" width="32" height="32"> | **CADCraft** | Computer-aided design | [GitHub](https://github.com/storytold/cadcraft) | [Website](https://getartcraft.com/apps/cadcraft) |
| <img src="https://raw.githubusercontent.com/storytold/gridcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.gridcraft.png" alt="" width="32" height="32"> | **GridCraft** | Spreadsheets and data | [GitHub](https://github.com/storytold/gridcraft) | [Website](https://getartcraft.com/apps/gridcraft) |
| <img src="https://raw.githubusercontent.com/storytold/texturecraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.texturecraft.png" alt="" width="32" height="32"> | **TextureCraft** | 3D texture painting | [GitHub](https://github.com/storytold/texturecraft) | [Website](https://getartcraft.com/apps/texturecraft) |
| <img src="https://raw.githubusercontent.com/storytold/craft-anything/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.craft-anything.png" alt="" width="32" height="32"> | **Craft Anything** | See how any software works, then build your own | [GitHub](https://github.com/storytold/craft-anything) | [Website](https://getartcraft.com/apps/craft-anything) |
| <img src="https://raw.githubusercontent.com/tangency-labs/solidcraft/main/assets/icons/app/linux/exports/hicolor/64x64/apps/io.tangencylabs.solidcraft.png" alt="" width="32" height="32"> | **SolidCraft** | Parametric 3D CAD by Tangency Labs (community app) | [GitHub](https://github.com/tangency-labs/solidcraft) | |
| <img src="https://raw.githubusercontent.com/storytold/anicraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.anicraft.png" alt="" width="32" height="32"> | **AniCraft** | 2D vector animation | [GitHub: AniCraft](https://github.com/storytold/anicraft) | [Website](https://getartcraft.com/apps/anicraft) |
|  | **ArtCraft** | AI-assisted image and video creation | [GitHub: ArtCraft](https://github.com/storytold/artcraft) | [Website](https://getartcraft.com/) |
| <img src="https://raw.githubusercontent.com/storytold/craft-launcher/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.artcraft-launcher.png" alt="" width="32" height="32"> | **ArtCraft Launcher** | Discover and install Craft apps | [GitHub: ArtCraft Launcher](https://github.com/storytold/craft-launcher) | [Releases](https://github.com/storytold/craft-launcher/releases) |
| <img src="https://raw.githubusercontent.com/storytold/fontcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.fontcraft.png" alt="" width="32" height="32"> | **FontCraft** | Browse, compare and manage fonts | [GitHub: FontCraft](https://github.com/storytold/fontcraft) |  |
| <img src="https://raw.githubusercontent.com/storytold/loopcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.loopcraft.png" alt="" width="32" height="32"> | **LoopCraft** | Beats, patterns and songs | [GitHub: LoopCraft](https://github.com/storytold/loopcraft) |  |
| <img src="https://raw.githubusercontent.com/storytold/materialcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.materialcraft.png" alt="" width="32" height="32"> | **MaterialCraft** | Procedural materials | [GitHub: MaterialCraft](https://github.com/storytold/materialcraft) | [Website](https://getartcraft.com/apps/materialcraft) |
| <img src="https://raw.githubusercontent.com/storytold/stencilcraft/main/assets/app-icon/hicolor/64x64/apps/ai.storyteller.stencilcraft.png" alt="" width="32" height="32"> | **StencilCraft** | Stencil design and cutting preparation | [GitHub: StencilCraft](https://github.com/storytold/stencilcraft) |  |

And [**ArtCraft**](https://getartcraft.com/) itself, our AI image and video studio for artists who want real control.

<br>

<p align="center">
  <a href="https://discord.gg/artcraft"><img alt="Join the ArtCraft community on Discord" src="https://img.shields.io/badge/Join%20us%20on%20Discord-5865F2?style=for-the-badge&logo=discord&logoColor=white" height="40"></a>
</p>

<h3 align="center">Come make things with us</h3>

<p align="center">
  Our Discord is where artists of every kind hang out: people who paint, shoot, draw, cut film,
  set type, and people still figuring out what they like to make. Share what you're working on,
  ask for help, tell us what's broken, or tell us what you wish these tools could do.
  Whatever your medium and however long you've been at it, you're welcome here.
</p>

<p align="center">
  <a href="https://discord.gg/artcraft"><b>discord.gg/artcraft</b></a> ·
  <a href="https://getartcraft.com/">getartcraft.com</a> ·
  <a href="https://getartcraft.com/apps">The Crafting Apps</a> ·
  <a href="https://getartcraft.com/apps/effectcraft">EffectCraft</a>
</p>

## License and credits

EffectCraft is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
Copyright (c) 2026 ArtCraft Team and the EffectCraft contributors. Required notices are in [NOTICE](NOTICE).

Bundled fonts, icons, images and other assets keep their own open licenses; each one is listed
with its author, source and license in [ATTRIBUTION.md](ATTRIBUTION.md).

The ArtCraft name, wordmark and logos in [`docs/brand/`](docs/brand/) are trademarks of the
ArtCraft Team and are not covered by this license. They may be used only unmodified, and only as
part of this repository and EffectCraft, under [`docs/brand/LICENSE-brand.txt`](docs/brand/LICENSE-brand.txt).
Forks and modified versions must remove them.

<p align="center">
  <a href="https://getartcraft.com/"><img alt="ArtCraft" src="docs/brand/artcraft-mark.svg" width="28"></a><br>
  <sub>Made by the <a href="https://getartcraft.com/">ArtCraft</a> team and community.</sub>
</p>

## Star history

[![Star History Chart](https://api.star-history.com/svg?repos=storytold/effectcraft&type=Date&legend=top-left)](https://www.star-history.com/?repos=storytold%2Feffectcraft&type=date&legend=top-left)
